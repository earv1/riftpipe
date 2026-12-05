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

## Step 3 — explained: the socket churn is iroh's own traffic plus our rejoin loop (no code change)
**How measured.** There is no strace on macOS, so a `DYLD_INSERT_LIBRARIES` shim around
`socket`/`connect`/`sendto` logged every call of a debug `riftpipe boards run`, decoding the
query name of each :53 packet. Scenario 1: a restricted host alone for 150 s with an empty peer
book. Scenario 2: a host whose joiner synced and was then `kill -9`'d, so the host has a
2-entry peer book and no neighbours, observed for 120 s. riftpipe opens no HTTP client of its
own in the default `--discovery n0` mode (the board-record task only runs in `dht|both`), so
every socket below comes from the iroh endpoint. Each board in `boards run` has its own
endpoint, so hal pays all of this twice.

| Source | Cadence | New sockets each time | Ours? |
|---|---|---|---|
| iroh re-STUN (`socket.rs` `new_re_stun_timer`): the portmapper probe = netdev's default-interface UDP `connect` to 10.254.254.254:1, a UPnP SSDP socket (3 `sendto` to 239.255.255.250:1900), on Linux also PCP/NAT-PMP to the gateway (:5351) | every 20–26 s | 2 (macOS) to ~4 (Linux) | no |
| relay hostname A/AAAA lookups (`use1-1/usw1-1/euc1-1/aps1-1.relay.n0.iroh.link.`, FQDNs so no k8s search expansion; TTL ~300 s) | ~5 min per name | 1 UDP per query | no |
| full net_report (`FULL_REPORT_INTERVAL` 5 min, or after a link change): HTTPS latency probes, 3 TCP connects per relay per family, plus the captive-portal check on :80 | 5 min | ~20 TCP | no |
| pkarr republish of our address to `dns.iroh.link` (`DEFAULT_REPUBLISH_INTERVAL`) | 5 min | 1 TCP | no |
| **mesh rejoin** (`mesh::run` `rejoin_tick` → `Rejoin`, backoff 1→16 s, `REJOIN_MAX_MS`): while the board has **no neighbours**, re-dial the bootstrap + every id in `.riftpipe-peers` (cap 16). Each dial runs iroh's address lookup: a UDP DNS TXT query for `_iroh.<z32>.dns.iroh.link.` (TTL 30 s; NXDOMAIN isn't cached because n0's resolver sets no `negative_max_ttl`) and an HTTPS pkarr resolve to dns.iroh.link (49.13.207.244:443, a new TCP connection once the server has closed the idle one) | every 16 s, only while alone | ~1 TCP + up to 1 UDP per remembered peer | **yes** |

Scenario 2 per 15 s: about 9 sockets while re-joining (5 DNS, 2 TCP to :443, the 2 portmapper
sockets), against 2–3 in the same windows of scenario 1. The 14 DNS queries in 120 s were all
the two dead peers' `_iroh` names. Scenario 1 also showed one ~400-socket burst a minute
(macOS interface enumeration plus a full report after netwatch saw route-socket churn, likely
Tailscale). That burst didn't occur in scenario 2 on the same machine and doesn't apply to a
pod.

**What hal is most likely seeing.** A native joiner binds a fresh endpoint key every session
(`JoinOpts::secret_key: None`), so each restart of a joining `boards run` (the Mac's launch
agent, or any 10 s session restart) leaves one more dead id in the host's `.riftpipe-peers`,
up to 16. Browsers keep their key (`load_or_create_secret_key`). With nobody connected, the
host re-dials all 16 every 16 s: ~16 DNS sockets per ~32 s (TXT TTL 30 s, NXDOMAIN uncached)
plus a TCP+TLS connect per rejoin, per board. On Linux, `sendto`/`recvfrom` also count the TLS
writes and reads on those connections (std's `send`/`recv`). That fits 44 `socket()` in one
30 s sample, and nothing in the 15 s sample taken while a device was connected (rejoin stops
at the first neighbour). Not caused by: per-request HTTP clients, or a DNS lookup per
heartbeat in riftpipe code (it has neither).

**To confirm on hal:**
```
P=$(pgrep -x riftpipe)
for d in /data/boards/*/; do echo "$d $(( ($(stat -c %s $d.riftpipe-peers 2>/dev/null || echo 33) - 33) / 32 )) remembered peers"; done
kubectl -n riftboard logs deploy/riftboard -c peer --since=2m | grep -c 're-joining'   # >0 = the rejoin loop is running
sudo timeout 60 strace -f -e trace=socket,connect,sendto -p $P 2>&1 | grep -oE 'sin_port=htons\([0-9]+\), sin_addr=inet_addr\("[^"]+"\)' | sort | uniq -c | sort -rn
```
Port 53 plus `49.13.207.244:443` at a 16 s rhythm means the rejoin loop. 1900/5351 plus
10.254.254.254 every 20–26 s is the portmapper.

**Possible changes, not made (each needs a product call):**
1. *Rejoin (ours, the big one).* Have a host back off to minutes after a few failed rounds,
   or not re-dial book peers at all, since joiners re-dial the host themselves (it's their
   bootstrap). Alternatively, give native joiners a persisted endpoint key, as browsers have,
   so the book holds a handful of real devices instead of 16 dead session ids. The trade-off
   is reconnect latency after a host restart while joiners stay up.
2. *Portmapper.* `Endpoint::builder(..).portmapper_config(PortmapperConfig::Disabled)` behind a
   setting for server installs: a pod network has no UPnP/PCP gateway, so the probe is pure
   cost there (2–4 sockets per board every 20–26 s). Home hosts behind a UPnP router would lose
   direct-path port mappings if it were disabled by default.
3. *Everything else* (relay DNS at TTL, the 5 min full report and pkarr republish) is iroh's
   expected relay/NAT upkeep: ~25 sockets per board per 5 min. Leave it.

## Step 3 follow-up — done: host backoff, peer-book pruning, joiner key, portmapper switch
Owner call (board card tk_0a5a8ce0): make changes 1 (both the host backoff and a persisted
joiner key, plus pruning) and 2 above.
1. **A lonely host backs off.** `mesh::rejoin_policy`: a session with no bootstrap (a CLI host:
   `connect --accept`, `boards run` on a hosted board) uses
   `Rejoin::with_max(REJOIN_LONELY_HOST_MAX_MS)`. With no neighbours it re-dials its book
   after 1 s, 2 s, 4 s, … doubling to 5 min. A neighbour resets it; so does a new or
   newly-first id in the book (`Rejoin::on_book_change`). Joiners keep 1 s → 16 s: the host
   is their bootstrap, and they are what makes a restarted host whole again. The browser
   driver is unchanged.
2. **The peer book ages out.** `.riftpipe-peers` now stores a last-seen time per id after the
   book (older readers and the browser's book ignore the trailing bytes). Ids from an older
   file have no time; the first prune stamps them "now", so nothing is dropped on upgrade.
   Ids not seen for `RIFTPIPE_PEER_MAX_AGE_DAYS` (default 7, `0` = never prune) are dropped
   when the book is loaded and before each re-dial. No entry is exempt: the board's
   founder/admins are device ids in the trust log, not endpoint ids in the book, and a pruned
   peer that comes back dials its host itself and is noted again.
3. **A native joiner keeps its endpoint key** in `<dir>/.riftpipe-endpoint` (mode 0600,
   sealed in a sealed dir; SECURITY.md), so its restarts add no new ids to the host's book.
4. **`RIFTPIPE_PORTMAPPER=off`** disables iroh's portmapper on every endpoint riftpipe binds.
   Default unchanged (on). The pod sets it (`deploy/riftboard.Dockerfile` comment; the chart
   lives in the hal repo).

**Measured** with the same `DYLD_INSERT_LIBRARIES` socket shim, release builds, 4 hosts side
by side for 20 min, each `connect --accept` with a book of 16 never-online ids:
A = before (`d83c4d6`), B = after, C = after + `RIFTPIPE_PORTMAPPER=off`, D = after with the
16 ids last seen 8 days ago. Sockets per minute, minutes 9–19.5 (B and C at the 5 min cap):

| host | total | DNS | HTTPS | portmapper | "re-joining" lines in 20 min |
|---|---|---|---|---|---|
| A before | 1021 | 1005 | 5.0 | 4.6 | 76 (every 16 s) |
| B after | 172 | 157 | 10.3 | 4.4 | 11 |
| C after, portmapper off | 203 | 189 | 13.0 | 0 | 11 |
| D after, stale book | 15 | 6.2 | 3.8 | 4.6 | 0 (all 16 pruned at start) |

(This Mac's resolver is Tailscale with an IPv4 and an IPv6 nameserver, so each `_iroh` TXT
lookup is several UDP sockets; the counts are higher than hal's, the ratios are what matter.)
HTTPS rises a little in B/C: with dials minutes apart, dns.iroh.link has closed the idle TLS
connection, so each round opens a new one.

**Not ours, left as is:** B still dials the dead ids about once a minute, between our 5 min
rounds. That is iroh-gossip 0.103's own maintenance pass (`proto/hyparview.rs`
`MAINTENANCE_INTERVAL` 5 s, `MAX_BACKOFF_PASSES` 12): a topic with no neighbours re-sends a
Join to its last ≤ 8 join contacts once a minute, forever. Riftpipe can't tune it (the
constants are private). Only pruning (D) removes those ids. A host whose book holds only
live-but-offline devices pays that once-a-minute round until the ids age out after 7 days.
