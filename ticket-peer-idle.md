## Context
The watcher feedback loop is fixed in riftboard:4 and the peer went from ~990m CPU to ~4–5m.
This ticket is the follow-up polish. The remaining idle cost scales with the number of files on
the boards, and comment files only accumulate. Fix it now, while the boards are small.

Measured on hal on 2026-12-04 at ~21:15 SAST: namespace `riftboard`, container `peer`, command
`riftpipe connect --accept /data/boards --access restricted`, serving two boards (`riftpipe`,
`unseen`). The boards were mostly idle during measurement.

Baseline to beat (60 s on /proc/<pid>/stat): 0.17 s user + 0.13 s system, ~0.5% of one core.

| syscall (strace -c -f, 30 s) | calls | per second |
|---|---|---|
| statx | 11,290 | ~376 |
| epoll_wait | 1,296 | ~43 |
| read / write / openat / close | 391 / 159 / 140 / 167 | small |
| recvmmsg / sendmsg | 175 / 111 | small |
| socket / sendto / recvfrom | 44 / 39 / 61 | bursty, unexplained |
| rename | 16 | ~0.5 (= 3 files every 5 s) |

## Order of work
Do these in order and ship each one separately. Measure before and after each step, using the
"How to measure" section below.

### Step 1 (start here): stop the once-a-second stat of every file
**Evidence.** Here are statx paths over 10 s, with ids collapsed. Every count is a multiple
of 10, so each file gets stat'ed exactly once a second whether or not it changed:
```
1050 /data/boards/riftpipe/tickets/tk_X/comments/TS__pi-supervisor.md   (~105 files)
 770 /data/boards/unseen/tickets/tk_X/row.toml                          (~77 tickets)
 770 /data/boards/unseen/tickets/tk_X/card.md
 400 /data/boards/riftpipe/tickets/tk_X/row.toml                        (~40 tickets)
 400 /data/boards/riftpipe/tickets/tk_X/card.md
  40 /data/boards/riftpipe/events/H.jsonl
  20 /data/boards/riftpipe/events/H.00000{1..4}.jsonl  (each)
  10 /data/boards/unseen/tickets/tk_X/comments/...     (each)
```
That's ~376 files a second today, growing linearly. At 10× the tickets and comments it would
be ~3,800 statx/s plus the user-space comparison, for a board where nothing is happening.

**First, find the code.** Look for a periodic task that walks the board tree and compares
mtime/size or metadata:
- `grep -rn -E "interval|tick|sleep|Duration::from_(secs|millis)\(1" ` around the sync and
  watcher code;
- any `PollWatcher` (notify crate), `notify::Config::with_poll_interval`, `walkdir` or
  `read_dir` inside a loop, or a "reconcile" / "rescan" / "safety net" timer;
- it may have been added together with the watcher fix as a fallback.

Confirm it's the 1 Hz source: temporarily change its interval and check that the statx rate
changes with it.

**Change.**
1. Let inotify be the source of change events. Turn the full scan into a rare consistency check,
   and also run it:
   - at startup;
   - after an inotify `IN_Q_OVERFLOW`, a watch error or a lost watch (e.g. a deleted and
     re-created dir);
   - every 60–300 s as a safety net. Make the interval configurable and pick a sensible default.
2. If a frequent periodic scan really is needed, make it directory-based. Stat each directory
   and descend only into those whose mtime changed. On ext4, creating, deleting or renaming an
   entry bumps the parent dir's mtime; editing a file in place doesn't, which is fine because
   inotify covers edits.
3. Don't stat files that a recent inotify event already accounted for.

**Done when:**
- With the board idle, statx falls from ~376/s to about 0 between safety-net scans, with one
  burst of roughly the file count per safety-net interval.
- An edit, create, delete or rename of a ticket or comment still syncs within the current
  latency (one `SYNCED:` line).
- Forcing a queue overflow (or simulating it in a test) triggers a full rescan, and nothing is
  missed.
- A test: an idle board with ~1,000 fixture tickets for 30 s. The number of stat calls or file
  scans must not scale with the number of tickets. Count them through a scan counter or metric
  rather than strace.

### Step 2: stop rewriting unchanged state files every 5 s
**Evidence.** Over 15 s there were 3 renames each of:
```
/data/config/boards-run.json.tmp              -> /data/config/boards-run.json
/data/boards/unseen/.riftpipe-auth.json.tmp   -> /data/boards/unseen/.riftpipe-auth.json
/data/boards/riftpipe/.riftpipe-auth.json.tmp -> /data/boards/riftpipe/.riftpipe-auth.json
```
That's 3 atomic writes every 5 s, ~52k a day, and almost certainly identical content.
- Two of the files live **inside the watched board dirs**, so each rewrite also fires the board
  watcher (close-write / moved-to). After step 1 that's harmless, but it's still wasted wakeups.
- It also means SSD wear and an mtime churn that confuses any tool watching the boards.

**First, find the code.** Grep for `riftpipe-auth.json`, `boards-run.json` and the `.tmp` +
rename helper, then look at what calls it every 5 s: probably a heartbeat, lease or presence
timer.

**Change.**
1. Write only when the serialized bytes differ from the last write. Keep a hash of the last
   written content in memory per file. If the 5 s write is a liveness timestamp, decide whether
   that timestamp needs to be on disk at all, or whether it can be in memory or sent over the
   network instead.
2. Make the watcher ignore riftpipe's own control files (`.riftpipe-*`, `*.tmp`), so self-writes
   can never trigger a sync or rescan. This is belt and braces with the fix to the original
   loop.
3. Optional: move `.riftpipe-auth.json` out of the synced board tree, if nothing needs it there.

**Done when:**
- With the board idle, `rename` shows 0 calls over 30 s.
- A real auth or run-state change still writes the file once.
- A test: an idle peer for 30 s writes no state files (check the files' mtimes, or a counter on
  the write helper).

### Step 3 (only after 1 and 2): explain the socket churn
**Evidence.** One 30 s sample had 44 `socket()` calls plus 39 sendto and 61 recvfrom, about one
new socket every 0.7 s. A later 15 s sample showed none, so it comes in bursts. Possible causes:
- a DNS lookup per heartbeat or peer check (port 53);
- a new connection per request instead of a reused one;
- relay or NAT probing (the peer uses UDP recvmmsg/sendmsg).

**Investigate.** On hal:
```
sudo strace -f -e trace=socket,connect,sendto,recvfrom -p $(pgrep -x riftpipe)
```
over a couple of minutes. Look at the `connect()` and `sendto()` addresses and ports (53 means
DNS), then match the timing to a timer in the code.

**Change, if it's what it looks like.** Cache resolved addresses, with a TTL, and reuse
connections: one HTTP client or connection pool instead of a client per call. If it's expected
relay or NAT keepalive traffic, write that down here and close this step.

## How to measure (before and after each step)
On hal, with the board idle and the same 30 s window each time:
```
P=$(pgrep -x riftpipe)
# CPU over 60 s, in clock ticks (100/s): utime stime
a=$(awk '{print $14,$15}' /proc/$P/stat); sleep 60; b=$(awk '{print $14,$15}' /proc/$P/stat); echo "$a -> $b"
# syscall mix
sudo strace -c -f -p $P            # Ctrl-C after 30 s (or: sudo timeout 30 strace -c -f -p $P)
# which files are stat'ed / renamed
sudo timeout 10 strace -f -e trace=statx,rename -p $P 2>&1 | grep -o '"[^"]*"' | sort | uniq -c | sort -rn | head
# from a workstation
kubectl -n riftboard top pod --containers
```
Targets once all three steps are done:
- `peer` at about 1m CPU when idle;
- statx ≈ 0 and rename = 0 between safety-net scans;
- epoll_wait in the low single digits per second.

## Don't regress
- The original bug: the watcher must still ignore read-only events (IN_OPEN / IN_ACCESS /
  IN_CLOSE_NOWRITE). Keep or add the test that an idle board triggers no rescans.
- Change latency: a real edit should still sync as fast as it does today.
- The pod's CPU limit is 1 core. After these changes, it's worth lowering it to ~200m, so that
  any future loop shows up as throttling instead of quietly using a whole core. That limit
  lives in the homeserver repo (`kubernetes/yaml/apps/src/...riftboard`), not in riftpipe.
  Mention it in the PR so the homeserver owner can change it.

## Step 2 — done: state files are written only on change; liveness is a lock
**What wrote every 5 s.** Two timers: the mesh loop's `.riftpipe-auth.json` heartbeat (`mesh::run`
rewrote the snapshot every `STATE_HEARTBEAT_SECS = 5` so the CLI could tell a live peer from a
crashed one's leftover by `updatedAt`), and `boards run`'s 5 s supervisor tick (it rewrote
`boards-run.json` with a fresh `ts`, which was also its single-instance guard). The content was
otherwise identical.

**Change.**
1. Both files are written only when the unstamped bytes differ from the last write
   (`mesh::sync_state`, `boards::cmd::write_run_status`). `updatedAt` / `ts` now mean "last
   change", not "last heartbeat".
2. Liveness comes from OS advisory locks (`flock`) held for the process or session's lifetime,
   so nothing goes on disk on a timer. The kernel releases a lock however the holder dies.
   - The mesh peer holds `<board dir>/.riftpipe-peer.lock` (`control::lock_peer`). The
     `requests`/`members`/`access`/`approve` warnings and the `boards reset-auth-mark` refusal
     check it (`control::peer_running`), not the file's age.
   - `boards run` holds `<config>/boards-run.lock`. It is the single-instance guard, and
     `boards status` reports "stale" when no one holds it.
3. The watcher drops every dot path below the board root before it reaches the loop
   (`tree::watch`, `hidden_under`). riftpipe's own `.riftpipe-*` files, their `.tmp` siblings
   and `.riftpipe-sync/` can't wake the loop or trigger a scan.
4. Optional item 3 (move `.riftpipe-auth.json` out of the tree): not done. The CLI
   (`requests <dir>`) and the runbook find it there; after 1–3 it costs nothing while idle.

**Measured locally** (macOS, `boards run` hosting one restricted board, mtimes sampled every 3 s
for 42 s): `boards-run.json` was written twice at startup (empty, then the board "running") and
never again. `.riftpipe-auth.json` was written once. `riftpipe access idle viewer` rewrote it
exactly once. After `kill -9`, `boards alive` returns 1, `members` warns that the writer isn't
running, and `boards status` prints "stale".
Tests: `mesh::tests::sync_state_writes_only_on_change`,
`boards::cmd::tests::write_run_status_writes_only_on_change`,
`tree::tests::watch_drops_dot_paths` (fails without the filter), `tree::tests::dot_paths_never_sync`
(now also covers the lock and state files), `control::tests::stale_warning_follows_the_peer_lock`,
`boards::cmd::tests::running_peer_follows_the_peer_lock`, and in `tests/boards_cli.rs`
`alive_follows_the_boards_run_lock` (idle 11 s: no rewrite; killed: not alive, status stale) and
`alive_follows_a_board_dirs_peer_lock`.

**Deploy: the homeserver probes must change in the same deploy.** `dist/riftboard.k8s.yaml` checks
the mtime of `.riftpipe-auth.json` (`stat -c %Y … -lt 60`) in the peer's livenessProbe, its
readinessProbe and the Uptime Kuma heartbeat sidecar. With this build that mtime stops moving
on an idle board, so the old check would restart the peer every minute. Replace it with:
```
riftpipe boards alive /data/boards/riftpipe        # prod: 0 iff the board's peer holds its lock
riftpipe boards alive /data/boards                 # staging (its board dir is /data/boards)
RIFTPIPE_CONFIG_DIR=/data/config riftpipe boards alive   # 0 iff `boards run` itself is running
```
`boards alive` is silent, makes no network calls and only opens the lock file (a slug instead of
a dir also reads the board list). It exits 0 when alive, 1 when not and 2 on bad usage. It works
from any container that mounts the same `/data` volume, because `flock` is kernel-side.
The sidecar runs the riftboard image (`riftboard.Dockerfile` installs `curl` "for the pod's
heartbeat sidecar"), so it already has `/usr/local/bin/riftpipe`. If the manifest points the
sidecar at another image, that image needs the binary.
Probe semantics: the per-board lock is held only while that board's mesh session runs, the same
window in which the old file existed. `boards run` restarts a failed session after 10 s. Keep
`periodSeconds × failureThreshold` ≥ ~30 s on the per-board probe, or use the `boards run` form
for liveness, which stays held across session restarts.
