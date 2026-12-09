# Plan: the CLI says when an edit hasn't synced yet (tk_7e33c614)

Board `riftpipe`, card `tk_7e33c614`. Branch `pi/sync-state` (from origin/main bc66420) in the worktree
`/Users/earv1/Documents/git/personal/riftpipe/riftpipe-pi-sync-state`. Every path below is relative to that
worktree root unless it says otherwise.

## Notes: how things work today (facts from the code, 2026-12-09)

**`riftpipe boards run` (launchd `dev.riftpipe.boards` on the laptop).** `boards_run` in `src/main.rs`:
- takes `<config>/boards-run.lock` (`control::hold_lock`, an OS `flock`) for its whole life. That lock is the
  single-instance guard and how `boards status` / `boards alive` know it's alive;
- every 5 s re-reads `boards.toml`, starts one OS thread per board (`board_thread`), and writes
  `<config>/boards-run.json` = `{pid, ts, boards: {<slug>: {state, since, error}}}` **only when it changed**
  (`boards::cmd::write_run_status`). `state` is `"running"` as soon as a board's session *starts* and
  `"retrying"` (with `error`) for the 10 s after a session ends or when a board can't be prepared. Nothing in it
  says whether a peer is connected. On SIGINT/SIGTERM it deletes `boards-run.json`.
- `boards status` (`cmd_status` in `src/boards/cmd.rs`) prints `boards run pid N, last change Ns ago`, `stale — …`
  when nobody holds the lock, then per board `<slug> running since Ns`. That's the "updated 2s ago" the owner saw.
  `boards alive [<dir|slug>]` is the silent exit-code probe (run lock, or a board dir's peer lock).

**Per board, the mesh session** (`sync::mesh::run`, used by both `connect_accept` (host) and `connect_dial`
(join), so by every `boards run` board and by `riftpipe connect`):
- holds `<board dir>/.riftpipe-peer.lock` for the session (`control::lock_peer`); `control::peer_running(dir)`
  probes it with a shared lock;
- writes `<board dir>/.riftpipe-auth.json` only when the peer has an identity (restricted / signed boards), only
  on change, and deletes it when the session ends. It has `canWrite`, but nothing about neighbors;
- knows its direct gossip neighbors (`receiver.neighbors()`) and prints `[mesh] status=<waiting|connected|
  reconnecting> peers=N` on each change (`report_status`). That stderr line, in `/tmp/riftpipe-boards.log`, is
  the only place the connection shows today. It also keeps a PeerBook (`<dir>/.riftpipe-peers`) with each peer's
  last-seen time, refreshed at most hourly (`PEER_SEEN_REFRESH_S`).
- No timer writes anything on an idle board (ticket-peer-idle.md step 2); the watcher drops every dot path, so
  riftpipe's own `.riftpipe-*` files never wake the loop or sync.

**Do edits made while offline sync later? Yes.**
- Peer running, no neighbor: the watcher event becomes a signed message on the out queue, and gossip broadcasts it
  to nobody. When a neighbor comes up, `neighbor_up_catchup` sends our whole tree (`full_state`) to neighbors plus a
  swarm `Hello`, and anti-entropy repairs the rest.
- Peer process down (service stopped, laptop asleep): the next session calls `peer.seed(dir)` before any
  `NeighborUp`, so the edits on disk go out in that same full-state catch-up. Covered by `tests/mesh.rs
  mesh_host_restart_resyncs_gap_edits_with_n0_discovery` (periodic), `e2e/cli-host-restart.mjs`, and the archive
  branch's `e2e/archive-sync.mjs` (kills the CLI peer, edits on disk, restarts, edits arrive).
- Edits are **held** (not sent, or sent and dropped) while the device is view-only, not approved on a restricted
  or viewer board, or lacks the current epoch key (`TreePeer::sign_local`, `view_only`). They go out with the full
  state once that clears.

**The CLI read path.** `projects/kanban/cli/riftboard.ts` `run()`: `resolveConfig` (config.ts) gives the boards dir;
`parseBoardList(boards.toml)` (boardList.ts) adds listed boards; `knownBoards()` / `dirOf(slug)` map a slug to its
dir. Writes go through `createBoard` (src/boardCore.ts) and print the card line or JSON on stdout. Nothing reads
any riftpipe state. A listed board's dir is the mesh dir (`~/boards/<slug>`). An unlisted board can sit inside one
tree synced by a single `riftpipe connect <link> ~/boards`, and then the mesh dir is the board dir's parent.

**Locks from Deno.** `Deno.FsFile.tryLock(false)` (Deno 2.9.7, stable) is a `flock`. It sees a lock held by
another process (checked against a Python `flock`) and also one held through another handle in the same Deno
process. Rust's `File::try_lock` on macOS and Linux is a `flock` too. So riftboard can probe `.riftpipe-peer.lock`
and `boards-run.lock` without shelling out to riftpipe.

**The laptop today.** `~/.cargo/bin/riftpipe` is from Dec 4 and predates the lock files: `~/boards/riftpipe` has no
`.riftpipe-peer.lock` and `~/.config/riftpipe` has no `boards-run.lock`, while `boards-run.json` exists (pid 874,
launchd `dev.riftpipe.boards`). `~/.local/bin/riftboard` is a compiled binary from Dec 5. `boards.toml` lists
`riftpipe`, `unseen` and `homeserver` as restricted joins at `~/boards/<slug>`. hal keeps boards at
`/data/boards/<slug>`, reached with `ssh hal kubectl -n riftboard exec deploy/riftboard -c peer --`.

**The archive branch** (`pi/archive`, not merged yet) also edits `riftboard.ts` (USAGE, the `boards` case's output
line, `loadRows`, `printShow`) and adds an `archive` write command. Expect small merge conflicts in the `boards` case
and USAGE (see "Merging" at the end).

## Design decisions (made here; workers don't revisit them)

1. **One new machine-local file per mesh session: `<dir>/.riftpipe-sync.json`** (`sync::status::SYNC_FILE`). It is
   written by `mesh::run`, and generic, with no kanban code (agent.md). JSON, camelCase:
   ```json
   {"version":1,"pid":874,"state":"connected","since":1796827000,"peers":1,
    "connectedSince":1796827000,"lastPeerAt":1796820000,"blocked":null}
   ```
   - `state`: `waiting` (no neighbor yet this session), `connected`, `reconnecting` (lost every neighbor after
     having one), `stopped` (the session ended). The first three are `core::reconnect::link_state`. `since` is
     when `state` last changed.
   - `peers`: direct gossip neighbors now. `connectedSince`: when `peers` went 0 → ≥ 1 (null while 0).
   - `lastPeerAt`: the last moment this dir had a neighbor. Set when the last neighbor leaves and when the session
     ends while connected. At session start it's taken from the previous file (a killed session's `connectedSince`
     counts if it still said `peers > 0`) or the PeerBook's newest seen time, whichever is newer. null = never.
   - `blocked`: why local edits don't reach anyone even with a neighbor: `"view-only"`, `"not-approved"` or
     `"no-key"` (new `TreePeer::write_block`), else null.
   - It's written at session start, whenever any field changes (neighbor up/down, approval, key), and once more on
     session end via `Drop` (`stopped`). Never on a timer. The file is **kept** after the session, so the CLI can
     still say when the board last synced. Whether its writer still runs is the peer lock, not the file.
2. **riftboard reads only files, never the network** (new `cli/syncState.ts`). It finds the peer dir: the board dir,
   or its parent if only the parent has `.riftpipe-peer.lock` / `.riftpipe-sync.json`. It probes the peer lock and
   `<riftpipe config>/boards-run.lock` with `tryLock(false)`, then reads `.riftpipe-sync.json` and this board's
   entry in `boards-run.json`. `describeSync` turns that into `{state, ok, peers, lastSync, why}`. `state` is one of
   `synced`, `offline`, `held`, `stopped`, `unknown`, checked in this order:
   1. `unknown`: `boards-run.json` exists but neither lock file does, so an old riftpipe wrote it.
   2. `stopped`: no peer holds the peer lock. The why names the cause: board not on riftpipe's list, `boards run`
      not running, `boards run` retrying it (with its error), or not started yet.
   3. `unknown`: the peer runs but wrote no sync file, so it's an old binary.
   4. `held`: `blocked` is set.
   5. `offline`: `peers == 0`.
   6. `synced` otherwise.
3. **After every successful write, riftboard prints exactly one line on stderr.** It's either
   `sync: connected to N peer(s); this edit goes out now` or `saved here; not synced yet: <why>`. The exit code is
   unchanged (the write succeeded). It goes on stderr so stdout (card line / `--json`) stays parseable, and it's
   printed with `--json` too. The write commands are `create edit move done reopen tag untag comment attach rename`,
   plus `subtask` with an action and `archive` once that lands. Read commands print nothing new. If reading the
   state throws, the line is `saved here; can't tell whether it synced: <error>`.
4. **`riftboard boards`** appends `  sync: <summary>` to each text line (`synced (1 peer)`,
   `no peer connected, last synced 5m ago`, `edits held: <why>`, `not running, last synced 2h ago` /
   `not running, never synced`, `unknown (update riftpipe)`). `--json` adds
   `"sync": {"state","ok","peers","lastSync": ISO|null,"why"}`.
5. **`riftpipe boards status`** appends ` — <link>` to each board line, from that board's `.riftpipe-sync.json`
   (`connected to 2 peers for 30s` / `no peer connected, last synced 300s ago` /
   `no peer connected, never synced`, plus `; local edits held (<blocked>)`). Nothing is added when there's no file.
6. Exact strings are fixed in the steps below. Tests and docs quote them, so copy them byte for byte.

## Rules for every worker (read first)

- **Build and test on hal, never on the laptop.** Every check runs, at low priority, in the slot `sync-state` (its
  first run builds from cold):
  ```sh
  HAL_SLOT=sync-state deploy/hal-check.sh -- 'nice -n 19 env CARGO_BUILD_JOBS=2 bash -c "<command>"'
  ```
  `<command>` runs at the repo root inside the dev container. None of the commands below contains a `"`. Runs on
  one slot queue on a lock by themselves, so two workers in parallel just wait for each other. Never run
  `deploy/fastloop.sh`, `deploy/ci/gate.sh`, an image build or a deploy.
- Check commands used below:
  - **rust:** `cargo test --lib <filter>` / `cargo test --test <file> <filter>`. Passing = exit 0 and `test result: ok`
    with the named tests listed as `ok`.
  - **cli:** `cd projects/kanban && deno install -q && deno test -q --allow-read --allow-write --allow-env cli/`.
    Passing = exit 0 and `ok | N passed | 0 failed`.
- A hook blocks shell commands containing the word for the default branch (m-a-i-n), including the file
  `src/<that>.rs`. Read and edit that file with the Read/Edit tools only, and never type the word in Bash. Use
  `origin/HEAD` for git refs.
- Commit each step on `pi/sync-state` with the message given. Never push. The supervisor merges.
- If a check fails for a reason this plan didn't foresee, stop and report it. Don't redesign.

## Order and parallelism

- Steps **1, 2, 5, 7, 8** touch nothing in common and can go to separate workers at once.
- Step **3** needs 1 and 2. Step **4** needs 1. Step **6** needs 5.
- Step **9** is the supervisor's, after everything is merged.

---

## Step 1: `sync::status`, the sync file and its tracker (Rust)

Files: new `src/sync/status.rs`; `src/sync/mod.rs`.

1. In `src/sync/mod.rs`: in the module doc list, after the `control   live admin commands …` line, add
   `//!   status    <dir>/.riftpipe-sync.json: a mesh session's neighbors, last peer, held edits`.
   After `pub mod pipe;` add `pub mod status;`. Keep the `pub mod` lines alphabetical: `status` goes between
   `pipe` and `strategy`.
2. Create `src/sync/status.rs` with exactly this content:

```rust
//! `<dir>/.riftpipe-sync.json` ([`SYNC_FILE`]): how a mesh session on `dir` is linked to its board's
//! swarm — direct neighbors now, since when, when it last had one, and whether its local edits can
//! reach anyone. Machine-local (a dot-file: never synced). `mesh::run` writes it at session start,
//! whenever a field changes, and once more when the session ends (`state = "stopped"`, from `Drop`);
//! never on a timer. It stays after the session, so a reader can still say when `dir` last synced.
//! Whether its writer still runs is `control::peer_running(dir)`, not this file: a killed peer
//! leaves its last snapshot behind.

use std::path::{Path, PathBuf};

use riftpipe_core::reconnect::link_state;
use serde::{Deserialize, Serialize};

pub const SYNC_FILE: &str = ".riftpipe-sync.json";
pub const SYNC_FILE_VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SyncStatus {
    pub version: u32,
    /// The writing process.
    pub pid: u32,
    /// "waiting" (no neighbor yet this session) | "connected" | "reconnecting" (lost every
    /// neighbor after having one) | "stopped" (the session ended).
    pub state: String,
    /// When `state` last changed (unix seconds).
    pub since: u64,
    /// Direct gossip neighbors now.
    pub peers: usize,
    /// When `peers` last went from 0 to ≥ 1 (unix seconds); `None` while `peers == 0`.
    pub connected_since: Option<u64>,
    /// The last moment this dir had a neighbor (unix seconds): when the last one left, or the
    /// session ended while connected. Carried over from the previous session. `None` = never.
    pub last_peer_at: Option<u64>,
    /// Why local edits don't reach anyone even with a neighbor (`TreePeer::write_block`):
    /// "view-only" | "not-approved" | "no-key"; `None` when they go out.
    pub blocked: Option<String>,
}

/// `dir`'s [`SYNC_FILE`], parsed; `None` when it's missing or unreadable.
pub fn read_sync_status(dir: &Path) -> Option<SyncStatus> {
    serde_json::from_str(&std::fs::read_to_string(dir.join(SYNC_FILE)).ok()?).ok()
}

/// A session's [`SyncStatus`], written to `dir` by [`SyncTracker::save`] only when it changed.
/// Dropping it ends the session: `state = "stopped"`, saved.
pub struct SyncTracker {
    dir: PathBuf,
    status: SyncStatus,
    ever: bool,
    last_written: Vec<u8>,
    warned: bool,
}

impl SyncTracker {
    /// A new session on `dir` at `now`. `last_peer_at` starts as the newest of: the previous
    /// session's file (its `last_peer_at`, or its `connected_since` if it still said `peers > 0`,
    /// i.e. it was killed while connected) and `book_last_seen` (the PeerBook's newest seen time,
    /// 0 = none). Nothing is written until [`save`](Self::save).
    pub fn start(dir: &Path, now: u64, book_last_seen: u64, blocked: Option<&str>) -> Self {
        let prev = read_sync_status(dir).and_then(|s| {
            let killed_while_connected = s.connected_since.filter(|_| s.peers > 0);
            s.last_peer_at.max(killed_while_connected)
        });
        let book = (book_last_seen > 0).then_some(book_last_seen);
        SyncTracker {
            dir: dir.to_path_buf(),
            status: SyncStatus {
                version: SYNC_FILE_VERSION,
                pid: std::process::id(),
                state: "waiting".to_string(),
                since: now,
                peers: 0,
                connected_since: None,
                last_peer_at: prev.max(book),
                blocked: blocked.map(str::to_string),
            },
            ever: false,
            last_written: Vec::new(),
            warned: false,
        }
    }

    pub fn status(&self) -> &SyncStatus {
        &self.status
    }

    /// The session now has `n` direct neighbors.
    pub fn on_neighbors(&mut self, n: usize, now: u64) {
        let was = self.status.peers;
        if n > 0 {
            self.ever = true;
        }
        if was == 0 && n > 0 {
            self.status.connected_since = Some(now);
        }
        if was > 0 && n == 0 {
            self.status.connected_since = None;
            self.status.last_peer_at = Some(now);
        }
        self.status.peers = n;
        self.set_state(link_state(n, self.ever, true).as_str(), now);
    }

    /// Why local edits are held now (`TreePeer::write_block`), or `None`.
    pub fn set_blocked(&mut self, blocked: Option<&str>) {
        self.status.blocked = blocked.map(str::to_string);
    }

    /// The session ended at `now`.
    pub fn end(&mut self, now: u64) {
        if self.status.peers > 0 {
            self.status.last_peer_at = Some(now);
        }
        self.status.peers = 0;
        self.status.connected_since = None;
        self.set_state("stopped", now);
    }

    fn set_state(&mut self, state: &str, now: u64) {
        if self.status.state != state {
            self.status.state = state.to_string();
            self.status.since = now;
        }
    }

    /// Write [`SYNC_FILE`] (`.tmp` + rename) when the status differs from the last write. Returns
    /// whether it wrote. A failed write is reported once and retried on the next call.
    pub fn save(&mut self) -> bool {
        let bytes = serde_json::to_vec_pretty(&self.status).unwrap_or_default();
        if bytes == self.last_written {
            return false;
        }
        let path = self.dir.join(SYNC_FILE);
        let tmp = self.dir.join(format!("{SYNC_FILE}.tmp"));
        match std::fs::write(&tmp, &bytes).and_then(|()| std::fs::rename(&tmp, &path)) {
            Ok(()) => {
                self.last_written = bytes;
                true
            }
            Err(e) => {
                if !std::mem::replace(&mut self.warned, true) {
                    eprintln!("[mesh] writing {}: {e}", path.display());
                }
                false
            }
        }
    }
}

impl Drop for SyncTracker {
    fn drop(&mut self) {
        self.end(crate::sync::control::unix_now_secs());
        self.save();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("riftpipe-status-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn tracker_records_neighbors_and_writes_only_on_change() {
        let d = dir("track");
        let mut t = SyncTracker::start(&d, 100, 0, None);
        assert!(t.save(), "the first save writes");
        assert!(!t.save(), "unchanged: no write");
        let s = read_sync_status(&d).unwrap();
        assert_eq!((s.state.as_str(), s.peers, s.since, s.connected_since, s.last_peer_at), ("waiting", 0, 100, None, None));

        t.on_neighbors(1, 110);
        assert!(t.save());
        let s = read_sync_status(&d).unwrap();
        assert_eq!((s.state.as_str(), s.peers, s.since, s.connected_since), ("connected", 1, 110, Some(110)));

        t.on_neighbors(2, 120);
        assert!(t.save(), "the peer count changed");
        let s = read_sync_status(&d).unwrap();
        assert_eq!((s.peers, s.since, s.connected_since), (2, 110, Some(110)), "still the same connection");
        t.on_neighbors(2, 125);
        assert!(!t.save(), "nothing changed");

        t.on_neighbors(0, 130);
        assert!(t.save());
        let s = read_sync_status(&d).unwrap();
        assert_eq!(
            (s.state.as_str(), s.peers, s.since, s.connected_since, s.last_peer_at),
            ("reconnecting", 0, 130, None, Some(130))
        );

        t.set_blocked(Some("not-approved"));
        assert!(t.save());
        assert_eq!(read_sync_status(&d).unwrap().blocked.as_deref(), Some("not-approved"));
        drop(t);
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_dropped_tracker_says_stopped_and_the_next_session_keeps_last_peer_at() {
        let d = dir("drop");
        {
            let mut t = SyncTracker::start(&d, 100, 0, None);
            t.on_neighbors(1, 110);
            t.save();
        }
        let s = read_sync_status(&d).unwrap();
        assert_eq!((s.state.as_str(), s.peers, s.connected_since), ("stopped", 0, None));
        assert!(s.last_peer_at.is_some_and(|t| t >= 110), "ended while connected: {s:?}");

        let t = SyncTracker::start(&d, 200, 0, None);
        assert_eq!(t.status().last_peer_at, s.last_peer_at, "carried over");
        assert_eq!((t.status().state.as_str(), t.status().since), ("waiting", 200));
        drop(t);
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn start_takes_the_newest_of_the_old_file_and_the_peer_book() {
        let d = dir("start");
        assert_eq!(SyncTracker::start(&d, 100, 0, None).status().last_peer_at, None, "never had a peer");
        std::fs::remove_file(d.join(SYNC_FILE)).ok();
        assert_eq!(SyncTracker::start(&d, 100, 50, None).status().last_peer_at, Some(50), "from the book");
        std::fs::remove_file(d.join(SYNC_FILE)).ok();

        // A killed session: its file still says connected since 150.
        let killed = SyncStatus {
            version: 1,
            pid: 1,
            state: "connected".into(),
            since: 150,
            peers: 1,
            connected_since: Some(150),
            last_peer_at: Some(90),
            blocked: None,
        };
        std::fs::write(d.join(SYNC_FILE), serde_json::to_vec(&killed).unwrap()).unwrap();
        let t = SyncTracker::start(&d, 200, 120, Some("no-key"));
        assert_eq!(t.status().last_peer_at, Some(150));
        assert_eq!(t.status().blocked.as_deref(), Some("no-key"));
        std::mem::forget(t); // no Drop: keep the killed file for the next start
        assert_eq!(SyncTracker::start(&d, 200, 300, None).status().last_peer_at, Some(300), "a newer book wins");
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn the_file_is_camel_case_json() {
        let d = dir("json");
        let mut t = SyncTracker::start(&d, 100, 0, None);
        t.on_neighbors(1, 110);
        t.save();
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(d.join(SYNC_FILE)).unwrap()).unwrap();
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["blocked", "connectedSince", "lastPeerAt", "peers", "pid", "since", "state", "version"]);
        drop(t);
        std::fs::remove_dir_all(&d).ok();
    }
}
```

Note on the third test: each `SyncTracker::start(..)` in an `assert_eq!` is a temporary. It's dropped at the end of
that statement, and its `Drop` writes a `stopped` file with no `last_peer_at` change. That's why the test removes the
file between those calls. Keep the `remove_file` lines and the `std::mem::forget` exactly as written.

Check (rust): `cargo test --lib sync::status`. Passing: 4 tests `ok`.

Commit: `sync: .riftpipe-sync.json (sync::status) — a mesh session's neighbors, last peer and held edits, written on change`

---

## Step 2: `TreePeer::write_block` (Rust; parallel with step 1)

File: `src/sync/tree.rs`.

1. Right after `fn view_only(&self) -> bool { … }` (search `fn view_only`), add:

```rust
    /// Why this peer's local edits reach nobody right now, or `None` when they go out (as soon as
    /// a neighbor is up): `"view-only"` (a link viewer, not a member: `sign_local` drops them),
    /// `"not-approved"` (a board that takes only members' writes and this device isn't one: peers
    /// drop them), `"no-key"` (a sealed board whose current epoch key this device doesn't hold:
    /// `sign_local` holds them). Written to `.riftpipe-sync.json` as `blocked`.
    pub fn write_block(&self) -> Option<&'static str> {
        if self.view_only() {
            return Some("view-only");
        }
        let mode = self.mode();
        if mode.requires_signed_writes() && !self.me_authorized() {
            return Some("not-approved");
        }
        if mode.seals_content() && !self.epochs.as_ref().is_some_and(|b| b.can_seal(&self.trust)) {
            return Some("no-key");
        }
        None
    }
```

2. In the tests module, right after the test `auth_state_json_reports_members_requests_and_my_request` (it ends with
   `std::fs::remove_dir_all(&df).ok();` + `}`), add:

```rust
    /// `write_block`: an open board's peer and an approved founder send; a restricted joiner
    /// waiting for approval, a link viewer, and a member without the epoch key don't.
    #[test]
    fn write_block_names_why_local_edits_are_held() {
        assert_eq!(TreePeer::new().write_block(), None, "open board, no identity");
        assert_eq!(founder_peer().write_block(), None, "the founder holds epoch 1");
        assert_eq!(restricted_peer(5).write_block(), Some("not-approved"));

        let dl = dir("write-block-viewer");
        let founder = viewer_founder();
        let mut l = TreePeer::new();
        for m in founder.auth_catchup() {
            l.authorize_and_apply(m, &dl);
        }
        assert_eq!(l.mode(), AccessMode::LinkViewer);
        assert_eq!(l.write_block(), Some("view-only"));

        // Granted in the trust log, but nobody wrapped the epoch key to it yet.
        let k = DeviceKey::from_seed(&[1u8; 32]);
        let mut m = restricted_peer(2);
        m.add_trust(k.genesis());
        m.add_trust(k.grant(DeviceKey::from_seed(&[2u8; 32]).id(), Role::Member, [7u8; 16]));
        assert_eq!(m.write_block(), Some("no-key"));
        std::fs::remove_dir_all(&dl).ok();
    }
```

If `viewer_founder` or `dir` isn't visible from where you put the test (they're defined in the same tests module
further down / up), move the test to just after `fn viewer_board_link_holder_reads_but_never_writes` instead. Change
nothing else.

Check (rust): `cargo test --lib write_block_names_why_local_edits_are_held`. Passing: 1 test `ok`. Then
`cargo test --lib sync::tree` passes too (no other test changed).

Commit: `sync: TreePeer::write_block — why local edits reach nobody (view-only, not-approved, no-key)`

---

## Step 3: `mesh::run` keeps the sync file (Rust; after steps 1 and 2)

Files: `src/sync/mesh.rs` (fn `run`), `tests/mesh.rs`, `src/sync/tree.rs` (test `dot_paths_never_sync` only).

1. `src/sync/mesh.rs`, in `pub async fn run(…)`, right after the block that primes the auth snapshot:
   ```rust
       if peer.auth_state_json().is_none() {
           crate::sync::control::remove_state(dir);
       } else {
           sync_state(peer, dir, &mut last_state);
       }
   ```
   insert:
   ```rust
       // `.riftpipe-sync.json`: neighbors, last peer, held edits. Rewritten only when one of them
       // changes, and once more (state "stopped") when this loop ends, however it ends (Drop) —
       // declared after `_peer_lock`, so it's written while the lock is still held.
       let mut sync = crate::sync::status::SyncTracker::start(
           dir,
           crate::sync::control::unix_now_secs(),
           book.seen().into_iter().max().unwrap_or(0),
           peer.write_block(),
       );
       sync.save();
   ```
2. In the `control_tick` arm, after `sync_state(peer, dir, &mut last_state);` add:
   ```rust
                   sync.set_blocked(peer.write_block());
                   sync.save();
   ```
3. In the `other =>` arm, change
   ```rust
                                   if auth_msg {
                                       sync_state(peer, dir, &mut last_state);
                                   }
   ```
   to
   ```rust
                                   if auth_msg {
                                       sync_state(peer, dir, &mut last_state);
                                       sync.set_blocked(peer.write_block());
                                       sync.save();
                                   }
   ```
4. In `Event::NeighborUp(id)`, after `report_status(&mut last_status, list.len(), ever);` add
   ```rust
                           sync.on_neighbors(list.len(), crate::sync::control::unix_now_secs());
                           sync.save();
   ```
   Add the same two lines after `report_status(&mut last_status, list.len(), ever);` in `Event::NeighborDown(id)`.
5. `tests/mesh.rs`: add `use riftpipe::sync::status::read_sync_status;` after the `use riftpipe::sync::mesh::…` line.
   In `native_peers_converge_over_gossip_mesh`, replace the closing lines
   ```rust
       a_task.abort();
       b_task.abort();
       std::fs::remove_dir_all(&da).ok();
       std::fs::remove_dir_all(&db).ok();
   }
   ```
   (the first occurrence in the file, the end of that test) with:
   ```rust
       // Both sessions record their neighbor in `.riftpipe-sync.json` …
       fn connected(d: &std::path::Path) -> bool {
           read_sync_status(d).is_some_and(|s| {
               s.state == "connected" && s.peers >= 1 && s.connected_since.is_some() && s.blocked.is_none()
           })
       }
       tokio::time::timeout(BUDGET, async {
           while !(connected(&da) && connected(&db)) {
               tokio::time::sleep(Duration::from_millis(100)).await;
           }
       })
       .await
       .expect("both .riftpipe-sync.json say connected");

       // … and a session that ends says so, with when it last had a peer.
       b_task.abort();
       tokio::time::timeout(Duration::from_secs(10), async {
           while !read_sync_status(&db).is_some_and(|s| s.state == "stopped" && s.peers == 0 && s.last_peer_at.is_some()) {
               tokio::time::sleep(Duration::from_millis(100)).await;
           }
       })
       .await
       .expect("B's .riftpipe-sync.json says stopped once its session ended");

       a_task.abort();
       std::fs::remove_dir_all(&da).ok();
       std::fs::remove_dir_all(&db).ok();
   }
   ```
6. `src/sync/tree.rs`, test `dot_paths_never_sync`: after
   `std::fs::write(da.join(crate::sync::mesh::ENDPOINT_KEY_FILE), "00".repeat(32)).unwrap();` add
   `std::fs::write(da.join(crate::sync::status::SYNC_FILE), "{}\n").unwrap();`. Add `".riftpipe-sync.json"` to the
   `converge(&da, &db, &[…])` path list, right after `".riftpipe-endpoint"`. After the line
   `assert!(!db.join(".riftpipe-endpoint").exists(), …);` add
   `assert!(!db.join(".riftpipe-sync.json").exists(), "the sync file must never sync");`.

Check (rust), two runs one after the other:
- `cargo test --test mesh native_peers_converge_over_gossip_mesh`. Passing: 1 test `ok`.
- `cargo test --lib dot_paths_never_sync sync::status`. If cargo refuses two filters, run
  `cargo test --lib dot_paths_never_sync && cargo test --lib sync::status`. Passing: all `ok`.

Commit: `sync: mesh::run writes .riftpipe-sync.json on every neighbor and write-block change, and "stopped" when the session ends`

---

## Step 4: `riftpipe boards status` shows each board's link (Rust; after step 1)

Files: `src/boards/cmd.rs`, `tests/boards_cli.rs`.

1. `src/boards/cmd.rs`: add `use crate::sync::status::{read_sync_status, SyncStatus};` after the
   `use crate::sync::mesh::{…};` line.
2. Right after `fn cmd_status(…) -> i32 { … }` ends, add:

```rust
/// One board's link as `boards status` prints it, from its `.riftpipe-sync.json` (`sync::status`).
pub fn link_summary(s: &SyncStatus, now: u64) -> String {
    let mut out = if s.peers > 0 {
        let since = s.connected_since.map(|t| format!(" for {}s", now.saturating_sub(t))).unwrap_or_default();
        format!("connected to {} peer{}{since}", s.peers, if s.peers == 1 { "" } else { "s" })
    } else {
        match s.last_peer_at {
            Some(t) => format!("no peer connected, last synced {}s ago", now.saturating_sub(t)),
            None => "no peer connected, never synced".to_string(),
        }
    };
    if let Some(b) = &s.blocked {
        out.push_str(&format!("; local edits held ({b})"));
    }
    out
}
```

3. In `cmd_status`, replace the per-board loop
   ```rust
       for (slug, b) in &status.boards {
           let since_ago = now.saturating_sub(b.since);
           match &b.error {
               Some(err) => println!("{:<20} {} since {}s, error: {err}", slug, b.state, since_ago),
               None => println!("{:<20} {} since {}s", slug, b.state, since_ago),
           }
       }
   ```
   with
   ```rust
       // Each listed board's link, from its dir's `.riftpipe-sync.json` (none when it has no file).
       let dirs: BTreeMap<String, PathBuf> = BoardList::load(&list_path())
           .map(|l| l.boards.into_iter().map(|e| (e.slug, e.dir)).collect())
           .unwrap_or_default();
       for (slug, b) in &status.boards {
           let since_ago = now.saturating_sub(b.since);
           let link = dirs
               .get(slug)
               .and_then(|d| read_sync_status(d))
               .map(|s| format!(" — {}", link_summary(&s, now)))
               .unwrap_or_default();
           match &b.error {
               Some(err) => println!("{:<20} {} since {}s, error: {err}{link}", slug, b.state, since_ago),
               None => println!("{:<20} {} since {}s{link}", slug, b.state, since_ago),
           }
       }
   ```
4. In `mod tests` of `cmd.rs`, after `fn write_run_status_writes_only_on_change`, add:

```rust
    #[test]
    fn link_summary_says_peers_or_last_sync_and_held_edits() {
        let s = SyncStatus {
            version: 1,
            pid: 1,
            state: "connected".into(),
            since: 100,
            peers: 1,
            connected_since: Some(100),
            last_peer_at: None,
            blocked: None,
        };
        assert_eq!(link_summary(&s, 130), "connected to 1 peer for 30s");
        let s = SyncStatus { peers: 3, ..s };
        assert_eq!(link_summary(&s, 130), "connected to 3 peers for 30s");
        let s = SyncStatus { state: "reconnecting".into(), peers: 0, connected_since: None, last_peer_at: Some(70), ..s };
        assert_eq!(link_summary(&s, 130), "no peer connected, last synced 60s ago");
        let s = SyncStatus { last_peer_at: None, blocked: Some("not-approved".into()), ..s };
        assert_eq!(link_summary(&s, 130), "no peer connected, never synced; local edits held (not-approved)");
    }
```

5. `tests/boards_cli.rs`: after the test `alive_follows_a_board_dirs_peer_lock` (end of file is fine), add:

```rust
/// `boards status` adds each listed board's link from its `.riftpipe-sync.json`.
#[test]
fn status_shows_each_boards_link() {
    use riftpipe::sync::status::{SyncStatus, SYNC_FILE};
    let base = temp_dir("status-link");
    let cfg = base.join("cfg");
    let root = base.join("boards");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::create_dir_all(&root).unwrap();
    for slug in ["a", "b", "c"] {
        let (_, err, code) = boards(&cfg, &root, &["host", slug]);
        assert_eq!(code, Some(0), "stderr: {err}");
        std::fs::create_dir_all(root.join(slug)).unwrap();
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let run = format!(
        r#"{{"pid":1,"ts":{now},"boards":{{"a":{{"state":"running","since":{now},"error":null}},"b":{{"state":"running","since":{now},"error":null}},"c":{{"state":"running","since":{now},"error":null}}}}}}"#
    );
    std::fs::write(cfg.join(riftpipe::boards::cmd::RUN_STATUS_FILE), run).unwrap();
    let a = SyncStatus {
        version: 1,
        pid: 1,
        state: "connected".into(),
        since: now,
        peers: 2,
        connected_since: Some(now - 30),
        last_peer_at: None,
        blocked: None,
    };
    let b = SyncStatus {
        state: "reconnecting".into(),
        peers: 0,
        connected_since: None,
        last_peer_at: Some(now - 300),
        blocked: Some("not-approved".into()),
        ..a.clone()
    };
    std::fs::write(root.join("a").join(SYNC_FILE), serde_json::to_vec(&a).unwrap()).unwrap();
    std::fs::write(root.join("b").join(SYNC_FILE), serde_json::to_vec(&b).unwrap()).unwrap();

    let (out, err, code) = boards(&cfg, &root, &["status"]);
    assert_eq!(code, Some(0), "stderr: {err}");
    let line = |slug: &str| out.lines().find(|l| l.starts_with(&format!("{slug} "))).unwrap_or_else(|| panic!("no {slug} line: {out}")).to_string();
    assert!(line("a").contains("— connected to 2 peers for 3"), "{out}");
    assert!(line("b").contains("— no peer connected, last synced 3"), "{out}");
    assert!(line("b").contains("; local edits held (not-approved)"), "{out}");
    assert!(!line("c").contains("—"), "no sync file, no link: {out}");
    let _ = std::fs::remove_dir_all(&base);
}
```

Check (rust), one run:
`cargo test --lib link_summary_says_peers_or_last_sync_and_held_edits && cargo test --test boards_cli`.
Passing: both `test result: ok`, and `status_shows_each_boards_link` listed `ok`. `run_syncs_every_board` stays
ignored.

Commit: `boards status: each board's link from its .riftpipe-sync.json (peers, last synced, held edits)`

---

## Step 5: `cli/syncState.ts`, reading the sync state (Deno; parallel with 1–4)

Files: `projects/kanban/cli/boardList.ts`, new `projects/kanban/cli/syncState.ts`, new
`projects/kanban/cli/syncState.test.ts`.

1. `boardList.ts`: replace `boardListPath` with:

```ts
/** riftpipe's config dir (as `boards::list::config_dir`): $RIFTPIPE_CONFIG_DIR, else
 *  ($XDG_CONFIG_HOME ?? $HOME/.config)/riftpipe. */
export function riftpipeConfigDir(env: Record<string, string | undefined>): string {
  return env.RIFTPIPE_CONFIG_DIR || `${env.XDG_CONFIG_HOME || `${env.HOME ?? "."}/.config`}/riftpipe`;
}

/** riftpipeConfigDir + /boards.toml. */
export function boardListPath(env: Record<string, string | undefined>): string {
  return `${riftpipeConfigDir(env)}/boards.toml`;
}
```

2. Create `syncState.ts` with exactly:

```ts
// Is this board's edit synced? riftboard reads what riftpipe leaves on disk — never the network:
// - <peer dir>/.riftpipe-sync.json: the mesh session's link (src/sync/status.rs), written on change;
// - <peer dir>/.riftpipe-peer.lock: flock-held by a running mesh peer for its whole session;
// - <riftpipe config>/boards-run.lock + boards-run.json: `riftpipe boards run` and its boards.
// The peer dir is the board dir, or its parent when one peer syncs a folder of boards
// (`riftpipe connect <link> ~/boards`).

export const SYNC_FILE = ".riftpipe-sync.json";
export const PEER_LOCK_FILE = ".riftpipe-peer.lock";
export const RUN_LOCK_FILE = "boards-run.lock";
export const RUN_STATUS_FILE = "boards-run.json";

/** The fields of `.riftpipe-sync.json` riftboard uses. */
export interface SyncFile {
  peers: number;
  state: string;
  connectedSince: number | null;
  lastPeerAt: number | null;
  blocked: string | null;
}

export interface SyncInputs {
  board: string;
  /** On riftpipe's boards.toml. */
  listed: boolean;
  /** `boards-run.json` exists but neither lock file does: written by a riftpipe from before the locks. */
  oldRiftpipe: boolean;
  /** A process holds the peer dir's `.riftpipe-peer.lock`. */
  peerRunning: boolean;
  file: SyncFile | null;
  /** A process holds `boards-run.lock`. */
  runAlive: boolean;
  /** This board's entry in `boards-run.json`. */
  runBoard: { state: string; error: string | null } | null;
  /** Unix seconds. */
  now: number;
}

export type SyncState = "synced" | "offline" | "held" | "stopped" | "unknown";

export interface SyncReport {
  state: SyncState;
  /** The edit goes out now. */
  ok: boolean;
  peers: number;
  /** Unix seconds: `now` while connected, else when the board last had a peer; null = never or unknown. */
  lastSync: number | null;
  /** Why it isn't synced; null when `ok`. */
  why: string | null;
}

export function parseSyncFile(text: string): SyncFile | null {
  try {
    const v = JSON.parse(text);
    if (typeof v !== "object" || v === null || typeof v.peers !== "number") return null;
    const num = (x: unknown): number | null => (typeof x === "number" ? x : null);
    return {
      peers: v.peers,
      state: typeof v.state === "string" ? v.state : "",
      connectedSince: num(v.connectedSince),
      lastPeerAt: num(v.lastPeerAt),
      blocked: typeof v.blocked === "string" ? v.blocked : null,
    };
  } catch {
    return null;
  }
}

/** `secs` as `42s`, `5m`, `3h` or `2d` (rounded down). */
export function agoText(secs: number): string {
  const s = Math.max(0, Math.floor(secs));
  if (s < 60) return `${s}s`;
  if (s < 3600) return `${Math.floor(s / 60)}m`;
  if (s < 86400) return `${Math.floor(s / 3600)}h`;
  return `${Math.floor(s / 86400)}d`;
}

export const OLD_RIFTPIPE_WHY =
  "the riftpipe running here is too old to say whether it's connected; update it (cargo install --path . --locked) and restart boards run";

const BLOCKED_WHY: Record<string, string> = {
  "view-only": "this device can only view this board; ask an admin to approve it to edit",
  "not-approved": "this device isn't approved on this board yet; approve it in the browser",
  "no-key": "this device doesn't hold the board's current key yet; an admin's browser wraps it in",
};

function lastSyncText(t: number | null, now: number): string {
  return t === null ? "never synced with a peer" : `last synced ${agoText(now - t)} ago`;
}

export function describeSync(i: SyncInputs): SyncReport {
  const f = i.file;
  if (i.oldRiftpipe) return { state: "unknown", ok: false, peers: 0, lastSync: null, why: OLD_RIFTPIPE_WHY };
  if (!i.peerRunning) {
    // A killed session's file may still say connected: it had a peer until at least then.
    const candidates = [f?.lastPeerAt ?? null, f !== null && f.peers > 0 ? f.connectedSince : null]
      .filter((t): t is number => t !== null);
    const last = candidates.length ? Math.max(...candidates) : null;
    let why: string;
    if (!i.listed) why = "no riftpipe peer is running on this board (riftpipe boards join, then riftpipe boards run)";
    else if (!i.runAlive) why = "riftpipe boards run isn't running here (start it: riftpipe boards run, or its launchd/systemd service)";
    else if (i.runBoard?.state === "retrying") why = `riftpipe boards run is retrying ${i.board}: ${i.runBoard.error ?? "its session ended"}`;
    else why = `riftpipe boards run hasn't started ${i.board} yet`;
    return { state: "stopped", ok: false, peers: 0, lastSync: last, why: `${why}; ${lastSyncText(last, i.now)}` };
  }
  if (f === null) return { state: "unknown", ok: false, peers: 0, lastSync: null, why: OLD_RIFTPIPE_WHY };
  if (f.blocked !== null) {
    return {
      state: "held",
      ok: false,
      peers: f.peers,
      lastSync: f.peers > 0 ? i.now : f.lastPeerAt,
      why: BLOCKED_WHY[f.blocked] ?? `local edits are held (${f.blocked})`,
    };
  }
  if (f.peers === 0) {
    return {
      state: "offline",
      ok: false,
      peers: 0,
      lastSync: f.lastPeerAt,
      why: `no peer connected, ${lastSyncText(f.lastPeerAt, i.now)}; it goes out when one connects`,
    };
  }
  return { state: "synced", ok: true, peers: f.peers, lastSync: i.now, why: null };
}

/** The one stderr line after a write. */
export function syncLine(r: SyncReport): string {
  return r.ok
    ? `sync: connected to ${r.peers} peer${r.peers === 1 ? "" : "s"}; this edit goes out now`
    : `saved here; not synced yet: ${r.why}`;
}

/** The short form `riftboard boards` shows after a board's card counts. */
export function syncSummary(r: SyncReport, now: number): string {
  const last = r.lastSync === null ? "never synced" : `last synced ${agoText(now - r.lastSync)} ago`;
  switch (r.state) {
    case "synced":
      return `synced (${r.peers} peer${r.peers === 1 ? "" : "s"})`;
    case "offline":
      return `no peer connected, ${last}`;
    case "held":
      return `edits held: ${r.why}`;
    case "stopped":
      return `not running, ${last}`;
    case "unknown":
      return "unknown (update riftpipe)";
  }
}

/** The report as `riftboard boards --json` gives it (`lastSync` as ISO). */
export function syncJson(r: SyncReport): Record<string, unknown> {
  return {
    state: r.state,
    ok: r.ok,
    peers: r.peers,
    lastSync: r.lastSync === null ? null : new Date(r.lastSync * 1000).toISOString(),
    why: r.why,
  };
}

async function exists(path: string): Promise<boolean> {
  try {
    await Deno.stat(path);
    return true;
  } catch {
    return false;
  }
}

async function readText(path: string): Promise<string | null> {
  try {
    return await Deno.readTextFile(path);
  } catch {
    return null;
  }
}

/** Whether some process holds a flock on `path` (riftpipe's `control::lock_held`): probes with a
 *  shared lock, released at once. False when the file doesn't exist. */
export async function lockHeld(path: string): Promise<boolean> {
  let f: Deno.FsFile;
  try {
    f = await Deno.open(path, { read: true });
  } catch {
    return false;
  }
  try {
    const got = await f.tryLock(false);
    if (got) await f.unlock();
    return !got;
  } catch {
    return false;
  } finally {
    f.close();
  }
}

/** The dir riftpipe's peer files for `boardDir` are in: the board dir, else its parent if only
 *  the parent has a peer lock or sync file, else the board dir. */
export async function peerDirFor(boardDir: string): Promise<string> {
  const trimmed = boardDir.replace(/\/+$/, "");
  const parent = trimmed.slice(0, trimmed.lastIndexOf("/")) || "/";
  for (const d of [trimmed, parent]) {
    if ((await exists(`${d}/${PEER_LOCK_FILE}`)) || (await exists(`${d}/${SYNC_FILE}`))) return d;
  }
  return trimmed;
}

export async function readSyncInputs(a: {
  board: string;
  boardDir: string;
  listed: boolean;
  cfgDir: string;
  now: number;
}): Promise<SyncInputs> {
  const peerDir = await peerDirFor(a.boardDir);
  const peerLock = `${peerDir}/${PEER_LOCK_FILE}`;
  const runLock = `${a.cfgDir}/${RUN_LOCK_FILE}`;
  const syncText = await readText(`${peerDir}/${SYNC_FILE}`);
  const runText = await readText(`${a.cfgDir}/${RUN_STATUS_FILE}`);
  let runBoard: SyncInputs["runBoard"] = null;
  if (runText !== null) {
    try {
      const b = JSON.parse(runText)?.boards?.[a.board];
      if (b && typeof b.state === "string") runBoard = { state: b.state, error: typeof b.error === "string" ? b.error : null };
    } catch { /* unreadable: no entry */ }
  }
  return {
    board: a.board,
    listed: a.listed,
    oldRiftpipe: runText !== null && !(await exists(runLock)) && !(await exists(peerLock)),
    peerRunning: await lockHeld(peerLock),
    file: syncText === null ? null : parseSyncFile(syncText),
    runAlive: await lockHeld(runLock),
    runBoard,
    now: a.now,
  };
}
```

3. Create `syncState.test.ts` with exactly:

```ts
import assert from "node:assert/strict";
import {
  agoText,
  describeSync,
  lockHeld,
  OLD_RIFTPIPE_WHY,
  parseSyncFile,
  peerDirFor,
  readSyncInputs,
  type SyncInputs,
  syncJson,
  syncLine,
  syncSummary,
} from "./syncState.ts";
import { boardListPath, riftpipeConfigDir } from "./boardList.ts";

const NOW = 1_000_000;
const base: SyncInputs = {
  board: "alpha",
  listed: true,
  oldRiftpipe: false,
  peerRunning: true,
  file: { peers: 1, state: "connected", connectedSince: NOW - 60, lastPeerAt: null, blocked: null },
  runAlive: true,
  runBoard: { state: "running", error: null },
  now: NOW,
};

Deno.test("describeSync — connected: ok, one line says it goes out now", () => {
  const r = describeSync(base);
  assert.deepEqual(r, { state: "synced", ok: true, peers: 1, lastSync: NOW, why: null });
  assert.equal(syncLine(r), "sync: connected to 1 peer; this edit goes out now");
  assert.equal(syncSummary(r, NOW), "synced (1 peer)");
  assert.equal(syncLine(describeSync({ ...base, file: { ...base.file!, peers: 2 } })), "sync: connected to 2 peers; this edit goes out now");
});

Deno.test("describeSync — no peer: offline, with when it last synced", () => {
  const r = describeSync({ ...base, file: { peers: 0, state: "reconnecting", connectedSince: null, lastPeerAt: NOW - 300, blocked: null } });
  assert.equal(r.state, "offline");
  assert.equal(syncLine(r), "saved here; not synced yet: no peer connected, last synced 5m ago; it goes out when one connects");
  assert.equal(syncSummary(r, NOW), "no peer connected, last synced 5m ago");
  const never = describeSync({ ...base, file: { peers: 0, state: "waiting", connectedSince: null, lastPeerAt: null, blocked: null } });
  assert.equal(never.why, "no peer connected, never synced with a peer; it goes out when one connects");
});

Deno.test("describeSync — held edits name the reason, even when connected", () => {
  const r = describeSync({ ...base, file: { ...base.file!, blocked: "not-approved" } });
  assert.equal(r.state, "held");
  assert.equal(r.ok, false);
  assert.equal(syncLine(r), "saved here; not synced yet: this device isn't approved on this board yet; approve it in the browser");
  assert.equal(describeSync({ ...base, file: { ...base.file!, blocked: "view-only" } }).why, "this device can only view this board; ask an admin to approve it to edit");
  assert.equal(describeSync({ ...base, file: { ...base.file!, blocked: "no-key" } }).why, "this device doesn't hold the board's current key yet; an admin's browser wraps it in");
  assert.equal(describeSync({ ...base, file: { ...base.file!, blocked: "later" } }).why, "local edits are held (later)");
});

Deno.test("describeSync — no running peer: says which part isn't running", () => {
  const stopped = { ...base, peerRunning: false, file: { peers: 0, state: "stopped", connectedSince: null, lastPeerAt: NOW - 7200, blocked: null } };
  const r = describeSync({ ...stopped, runAlive: false });
  assert.equal(r.state, "stopped");
  assert.equal(r.why, "riftpipe boards run isn't running here (start it: riftpipe boards run, or its launchd/systemd service); last synced 2h ago");
  assert.equal(syncSummary(r, NOW), "not running, last synced 2h ago");
  assert.equal(
    describeSync({ ...stopped, runBoard: { state: "retrying", error: "relay unreachable" } }).why,
    "riftpipe boards run is retrying alpha: relay unreachable; last synced 2h ago",
  );
  assert.equal(describeSync(stopped).why, "riftpipe boards run hasn't started alpha yet; last synced 2h ago");
  assert.equal(
    describeSync({ ...stopped, listed: false, file: null }).why,
    "no riftpipe peer is running on this board (riftpipe boards join, then riftpipe boards run); never synced with a peer",
  );
  // Killed while connected: its file still says peers 1 since NOW - 60.
  const killed = describeSync({ ...base, peerRunning: false, runAlive: false });
  assert.equal(killed.lastSync, NOW - 60);
});

Deno.test("describeSync — an old riftpipe: unknown, update it", () => {
  assert.deepEqual(describeSync({ ...base, oldRiftpipe: true }), { state: "unknown", ok: false, peers: 0, lastSync: null, why: OLD_RIFTPIPE_WHY });
  const noFile = describeSync({ ...base, file: null });
  assert.equal(noFile.state, "unknown");
  assert.equal(syncSummary(noFile, NOW), "unknown (update riftpipe)");
});

Deno.test("agoText, parseSyncFile, syncJson", () => {
  assert.deepEqual([agoText(0), agoText(59), agoText(60), agoText(3599), agoText(3600), agoText(86400 * 3), agoText(-5)], ["0s", "59s", "1m", "59m", "1h", "3d", "0s"]);
  assert.deepEqual(
    parseSyncFile('{"version":1,"pid":9,"state":"connected","since":5,"peers":2,"connectedSince":5,"lastPeerAt":null,"blocked":null}'),
    { peers: 2, state: "connected", connectedSince: 5, lastPeerAt: null, blocked: null },
  );
  assert.equal(parseSyncFile("{}"), null);
  assert.equal(parseSyncFile("not json"), null);
  assert.deepEqual(syncJson(describeSync(base)), { state: "synced", ok: true, peers: 1, lastSync: new Date(NOW * 1000).toISOString(), why: null });
});

Deno.test("riftpipeConfigDir — like riftpipe's config_dir", () => {
  assert.equal(riftpipeConfigDir({ RIFTPIPE_CONFIG_DIR: "/c" }), "/c");
  assert.equal(riftpipeConfigDir({ XDG_CONFIG_HOME: "/x", HOME: "/h" }), "/x/riftpipe");
  assert.equal(riftpipeConfigDir({ HOME: "/h" }), "/h/.config/riftpipe");
  assert.equal(boardListPath({ HOME: "/h" }), "/h/.config/riftpipe/boards.toml");
});

Deno.test("lockHeld — true while another handle holds the lock, false when free or missing", async () => {
  const d = await Deno.makeTempDir();
  try {
    const p = `${d}/x.lock`;
    assert.equal(await lockHeld(p), false, "missing");
    const f = await Deno.open(p, { read: true, write: true, create: true });
    await f.lock(true);
    assert.equal(await lockHeld(p), true, "held");
    assert.equal(await lockHeld(p), true, "a probe doesn't take it");
    f.close();
    assert.equal(await lockHeld(p), false, "released");
  } finally {
    await Deno.remove(d, { recursive: true });
  }
});

Deno.test("peerDirFor + readSyncInputs — board dir, else the parent that has the peer files", async () => {
  const d = await Deno.makeTempDir();
  try {
    await Deno.mkdir(`${d}/boards/alpha`, { recursive: true });
    await Deno.mkdir(`${d}/cfg`);
    assert.equal(await peerDirFor(`${d}/boards/alpha`), `${d}/boards/alpha`, "nothing anywhere");
    await Deno.writeTextFile(`${d}/boards/.riftpipe-sync.json`, '{"peers":0,"state":"waiting","connectedSince":null,"lastPeerAt":null,"blocked":null}');
    assert.equal(await peerDirFor(`${d}/boards/alpha/`), `${d}/boards`, "a tree of boards");
    await Deno.writeTextFile(`${d}/boards/alpha/.riftpipe-sync.json`, '{"peers":3,"state":"connected","connectedSince":1,"lastPeerAt":null,"blocked":null}');
    assert.equal(await peerDirFor(`${d}/boards/alpha`), `${d}/boards/alpha`, "the board's own wins");

    const lock = await Deno.open(`${d}/boards/alpha/.riftpipe-peer.lock`, { read: true, write: true, create: true });
    await lock.lock(true);
    await Deno.writeTextFile(`${d}/cfg/boards-run.json`, '{"pid":1,"ts":1,"boards":{"alpha":{"state":"running","since":1,"error":null}}}');
    await Deno.writeTextFile(`${d}/cfg/boards-run.lock`, "");
    const i = await readSyncInputs({ board: "alpha", boardDir: `${d}/boards/alpha`, listed: true, cfgDir: `${d}/cfg`, now: 10 });
    lock.close();
    assert.deepEqual(i, {
      board: "alpha",
      listed: true,
      oldRiftpipe: false,
      peerRunning: true,
      file: { peers: 3, state: "connected", connectedSince: 1, lastPeerAt: null, blocked: null },
      runAlive: false,
      runBoard: { state: "running", error: null },
      now: 10,
    });

    await Deno.remove(`${d}/cfg/boards-run.lock`);
    await Deno.remove(`${d}/boards/alpha/.riftpipe-peer.lock`);
    const old = await readSyncInputs({ board: "alpha", boardDir: `${d}/boards/alpha`, listed: true, cfgDir: `${d}/cfg`, now: 10 });
    assert.equal(old.oldRiftpipe, true, "boards-run.json with no lock files");
  } finally {
    await Deno.remove(d, { recursive: true });
  }
});
```

Check (cli). Passing: exit 0, `0 failed`, and the 9 new `syncState.test.ts` tests listed `ok`.

Commit: `riftboard: syncState.ts — a board's sync state from riftpipe's files (peer lock, .riftpipe-sync.json, boards-run)`

---

## Step 6: riftboard prints the sync line after writes, and `boards` shows it (Deno; after step 5)

Files: `projects/kanban/cli/riftboard.ts`, `projects/kanban/cli/riftboard.test.ts`.

1. Imports: change `import { boardListPath, parseBoardList } from "./boardList.ts";` to
   `import { boardListPath, parseBoardList, riftpipeConfigDir } from "./boardList.ts";` and add after it
   `import { describeSync, readSyncInputs, type SyncReport, syncJson, syncLine, syncSummary } from "./syncState.ts";`.
2. USAGE:
   - change the line `  boards                                  the boards on this device, by name` to
     `  boards                                  the boards on this device, by name, with their sync state`;
   - change `write (need --author / RIFTBOARD_AUTHOR):` to
     `write (need --author / RIFTBOARD_AUTHOR; each ends with one line on stderr: "sync: connected …" or "saved here; not synced yet: <why>"):`.
3. After `class UsageError extends Error {}` add:

```ts
/** Commands that write a board (`rest[0]` is the board); each ends with a sync line on stderr.
 *  `subtask` writes only with an action; `archive` is the archive branch's command. */
const WRITE_COMMANDS = new Set(["create", "edit", "move", "done", "reopen", "tag", "untag", "comment", "attach", "rename", "archive"]);
function isWrite(command: string, rest: string[]): boolean {
  return WRITE_COMMANDS.has(command) || (command === "subtask" && rest[2] !== undefined);
}
```

4. In `run()`, right after the `const board = createBoard({ … });` statement, add:

```ts
  /** `slug`'s sync state at `now` (unix s), from the files riftpipe leaves (syncState.ts). */
  const syncReport = async (slug: string, now: number): Promise<SyncReport> =>
    describeSync(await readSyncInputs({ board: slug, boardDir: dirOf(slug), listed: listBySlug.has(slug), cfgDir: riftpipeConfigDir(io.env), now }));
```

5. The `case "boards":` body becomes:

```ts
        case "boards": {
          const now = Math.floor(Date.now() / 1000);
          for (const { slug } of await knownBoards()) {
            const b = await board.getBoard(slug);
            const name = (await board.boardName(slug)) ?? slug;
            const open = b.cards.filter((c) => !c.done).length;
            const sync = await syncReport(slug, now);
            if (flags.json) {
              io.out(JSON.stringify({ board: slug, name, columns: b.columns, cards: b.cards.length, open, sync: syncJson(sync) }));
            } else {
              io.out(`${slug.padEnd(20)} ${name}  (${b.cards.length} cards, ${open} open)  sync: ${syncSummary(sync, now)}`);
            }
          }
          return 0;
        }
```

6. At the end of `run()`, change
   ```ts
       await board.flushPendingEdits();
       return code;
     } catch (e) {
   ```
   to
   ```ts
       await board.flushPendingEdits();
       if (code === 0 && isWrite(command, rest)) {
         try {
           io.err(syncLine(await syncReport(rest[0], Math.floor(Date.now() / 1000))));
         } catch (e) {
           io.err(`saved here; can't tell whether it synced: ${e instanceof Error ? e.message : String(e)}`);
         }
       }
       return code;
     } catch (e) {
   ```
7. `riftboard.test.ts`:
   - In `riftboard boards — lists every board`, the two regexes become
     `/^alpha\s+Alpha\s+\(3 cards, 2 open\)  sync: not running, never synced$/` and
     `/^beta\s+Beta\s+\(1 cards, 1 open\)  sync: not running, never synced$/`.
   - In `riftboard boards — includes a board only in boards.toml and list works on it`, the regex becomes
     `/^gamma\s+Gamma External\s+\(1 cards, 1 open\)  sync: not running, never synced$/`.
   - Add at the end of the file:

```ts
/** Make `dir/<slug>` look like a running, connected (or not) riftpipe peer: hold its peer lock and
 *  write its `.riftpipe-sync.json`. Returns the lock, to close when done. */
async function fakePeer(dir: string, slug: string, sync: Record<string, unknown>): Promise<Deno.FsFile> {
  await Deno.writeTextFile(`${dir}/${slug}/.riftpipe-sync.json`, JSON.stringify({ version: 1, pid: 1, since: 1, ...sync }));
  const lock = await Deno.open(`${dir}/${slug}/.riftpipe-peer.lock`, { read: true, write: true, create: true });
  await lock.lock(true);
  return lock;
}

Deno.test("riftboard write — no riftpipe peer: still writes (code 0), warns on stderr", async () => {
  await withFixture(async ({ dir, ids }) => {
    const { code, out, err } = await runCli(dir, ["tag", "alpha", ids.a2, "x", "--author", "agent-1"]);
    assert.equal(code, 0);
    assert.match(out[0], /^alpha\//);
    assert.deepEqual(err, [
      "saved here; not synced yet: no riftpipe peer is running on this board (riftpipe boards join, then riftpipe boards run); never synced with a peer",
    ]);
  });
});

Deno.test("riftboard write — listed board, boards run not running: says so", async () => {
  await withFixture(async ({ dir, ids }) => {
    const cfg = `${dir}/.cfg`; // a dot dir: never taken for a board
    await Deno.mkdir(cfg);
    await Deno.writeTextFile(`${cfg}/boards.toml`, `version = 1\n\n[[board]]\nslug = "alpha"\ndir = "${dir}/alpha"\nrole = "join"\n`);
    await Deno.writeTextFile(`${cfg}/boards-run.lock`, "");
    const { code, err } = await runCli(dir, ["comment", "alpha", ids.a1, "hi", "--author", "agent-1"], "", { RIFTPIPE_CONFIG_DIR: cfg });
    assert.equal(code, 0);
    assert.equal(err.length, 1);
    assert.match(err[0], /^saved here; not synced yet: riftpipe boards run isn't running here/);
  });
});

Deno.test("riftboard write — connected peer: one 'sync: connected' line; read commands print none", async () => {
  await withFixture(async ({ dir, ids }) => {
    const lock = await fakePeer(dir, "alpha", { state: "connected", peers: 2, connectedSince: 1, lastPeerAt: null, blocked: null });
    try {
      const w = await runCli(dir, ["move", "alpha", ids.a1, "Done", "--author", "agent-1", "--json"]);
      assert.equal(w.code, 0);
      assert.equal(JSON.parse(w.out[0]).id, ids.a1, "stdout stays the card JSON");
      assert.deepEqual(w.err, ["sync: connected to 2 peers; this edit goes out now"]);
      const sub = await runCli(dir, ["subtask", "alpha", ids.a2, "add", "step", "--author", "agent-1"]);
      assert.deepEqual(sub.err, ["sync: connected to 2 peers; this edit goes out now"]);
      for (const args of [["list", "alpha"], ["show", "alpha", ids.a1], ["subtask", "alpha", ids.a2]]) {
        const r = await runCli(dir, args);
        assert.equal(r.code, 0);
        assert.deepEqual(r.err, [], `${args.join(" ")} prints no sync line`);
      }
    } finally {
      lock.close();
    }
  });
});

Deno.test("riftboard write — running peer with no neighbor, or held edits: warns why", async () => {
  await withFixture(async ({ dir, ids }) => {
    const lastPeerAt = Math.floor(Date.now() / 1000) - 600;
    const lock = await fakePeer(dir, "alpha", { state: "reconnecting", peers: 0, connectedSince: null, lastPeerAt, blocked: null });
    try {
      const { code, err } = await runCli(dir, ["done", "alpha", ids.a2, "--author", "agent-1"]);
      assert.equal(code, 0);
      assert.deepEqual(err, ["saved here; not synced yet: no peer connected, last synced 10m ago; it goes out when one connects"]);
    } finally {
      lock.close();
    }
    const held = await fakePeer(dir, "alpha", { state: "connected", peers: 1, connectedSince: 1, lastPeerAt: null, blocked: "not-approved" });
    try {
      const { err } = await runCli(dir, ["reopen", "alpha", ids.a2, "--author", "agent-1"]);
      assert.deepEqual(err, ["saved here; not synced yet: this device isn't approved on this board yet; approve it in the browser"]);
    } finally {
      held.close();
    }
  });
});

Deno.test("riftboard write — a peer syncing the whole boards folder counts (parent dir)", async () => {
  await withFixture(async ({ dir, ids }) => {
    await Deno.writeTextFile(`${dir}/.riftpipe-sync.json`, JSON.stringify({ state: "connected", peers: 1, connectedSince: 1, lastPeerAt: null, blocked: null }));
    const lock = await Deno.open(`${dir}/.riftpipe-peer.lock`, { read: true, write: true, create: true });
    await lock.lock(true);
    try {
      const { err } = await runCli(dir, ["tag", "beta", ids.b1, "y", "--author", "agent-1"]);
      assert.deepEqual(err, ["sync: connected to 1 peer; this edit goes out now"]);
    } finally {
      lock.close();
    }
  });
});

Deno.test("riftboard boards — shows each board's sync state; --json has it as an object", async () => {
  await withFixture(async ({ dir }) => {
    const lock = await fakePeer(dir, "alpha", { state: "connected", peers: 1, connectedSince: 1, lastPeerAt: null, blocked: null });
    try {
      const { code, out } = await runCli(dir, ["boards"]);
      assert.equal(code, 0);
      assert.match(out[0], /^alpha\s+Alpha\s+\(3 cards, 2 open\)  sync: synced \(1 peer\)$/);
      assert.match(out[1], /^beta\s+Beta\s+\(1 cards, 1 open\)  sync: not running, never synced$/);
      const j = await runCli(dir, ["boards", "--json"]);
      const alpha = JSON.parse(j.out[0]);
      assert.equal(alpha.sync.state, "synced");
      assert.equal(alpha.sync.ok, true);
      assert.equal(alpha.sync.peers, 1);
      assert.match(alpha.sync.lastSync, /^\d{4}-\d\d-\d\dT/);
      assert.equal(alpha.sync.why, null);
      const beta = JSON.parse(j.out[1]);
      assert.deepEqual(
        { state: beta.sync.state, ok: beta.sync.ok, lastSync: beta.sync.lastSync },
        { state: "stopped", ok: false, lastSync: null },
      );
    } finally {
      lock.close();
    }
  });
});
```

The fixture dir is `HOME` in `runCli`, so riftpipe's config dir is `<dir>/.config/riftpipe` (absent) unless a test
sets `RIFTPIPE_CONFIG_DIR`. That's why the unlisted boards report `no riftpipe peer is running on this board`.

Check (cli). Passing: exit 0, `0 failed`, and the 6 new tests plus the 2 changed `boards` tests `ok`.

Commit: `riftboard: every write ends with one sync line on stderr ("saved here; not synced yet: <why>"); boards shows each board's sync state, --json too`

---

## Step 7: docs (parallel with anything; no hal run)

Files: `projects/kanban/docs/riftboard-cli.md`, `PROJECT.md`.

1. `riftboard-cli.md`, §4: insert this subsection right before the line `### macOS launchd`:

````markdown
### Is it synced?

riftboard only writes files, so after every write it says on stderr whether that edit reaches anyone, in one
line (the write itself always succeeds):

```text
sync: connected to 1 peer; this edit goes out now
saved here; not synced yet: no peer connected, last synced 5m ago; it goes out when one connects
saved here; not synced yet: riftpipe boards run isn't running here (start it: riftpipe boards run, or its launchd/systemd service); last synced 2h ago
saved here; not synced yet: this device isn't approved on this board yet; approve it in the browser
```

Nothing is lost while it isn't synced: the edit stays in the board folder, and riftpipe sends the whole board to
the first peer it meets, including after a restart. `riftboard boards` shows every board's state
(`sync: synced (1 peer)`, `sync: no peer connected, last synced 5m ago`, …), and `riftboard boards --json` gives
`"sync": {"state", "ok", "peers", "lastSync", "why"}`. `state` is `synced`, `offline` (no peer connected),
`held` (this device's edits aren't accepted yet), `stopped` (no riftpipe peer runs on the board) or `unknown`
(the riftpipe running is too old to say: update it). `riftpipe boards status` shows the same per board
(`— connected to 2 peers for 30s`).

riftboard reads this from files riftpipe keeps, never the network: the peer's lock
(`<board>/.riftpipe-peer.lock`, held while it runs), `<board>/.riftpipe-sync.json` (its neighbors, when it last had
one, and whether its edits are held; written only when that changes, never synced) and `boards run`'s
`~/.config/riftpipe/boards-run.{lock,json}`.
````

2. `riftboard-cli.md` §6 Recipes: after the line `- see the boards on this device (by name): \`riftboard boards\``
   add `- is this board synced? \`riftboard boards\` (each line ends with \`sync: …\`), or the line every write prints`.
3. `PROJECT.md`, `## What's done`: append this bullet at the end of that section's list (just before
   `## Planned (design docs)`):

```markdown
- **Sync state for the CLI** (branch `pi/sync-state`, tk_7e33c614): every mesh session keeps
  `<dir>/.riftpipe-sync.json` (`sync::status`: neighbors, since when, when it last had one, and why local edits
  are held, from `TreePeer::write_block`), written only on change and "stopped" at session end. riftboard prints
  one line on stderr after each write (`sync: connected …` / `saved here; not synced yet: <why>`), and
  `riftboard boards [--json]` and `riftpipe boards status` show each board's link. Plan: `plan-sync-state.md`.
```

Check: `grep -n "Is it synced" projects/kanban/docs/riftboard-cli.md` prints 1 line;
`grep -n "riftpipe-sync.json" PROJECT.md projects/kanban/docs/riftboard-cli.md` prints ≥ 2 lines.

Commit: `docs: riftboard says whether an edit synced (.riftpipe-sync.json, riftboard boards, boards status)`

---

## Step 8: the riftboard skill (pi-kit repo; parallel with anything; no hal run)

Repo: pi-kit. Make a worktree so its checked-out branch isn't touched:
`git -C /Users/earv1/Documents/git/personal/pi-kit/main worktree add ../pi-kit-sync-state -b riftboard-sync-state origin/HEAD`,
then edit `/Users/earv1/Documents/git/personal/pi-kit/pi-kit-sync-state/skills/riftboard/SKILL.md`.

1. §1 item 2: replace `(every board \`running\`)` with
   `(every board \`running\`, and \`riftboard boards\` ends each line with \`sync: synced (N peers)\` once riftpipe is new enough)`.
2. §6 table: after the row starting `| A write doesn't show in the browser or on hal |` add:
   `| A write prints \`saved here; not synced yet: …\` | The edit is saved and goes out once the reason clears; the line says why (no peer connected, \`boards run\` not running, waiting for approval). Fix what it names (restart: \`launchctl kickstart -k gui/$(id -u)/dev.riftpipe.boards\`); never re-make the edit. If it stays for more than a few minutes, tell the owner. |`
3. `## Commands` table, row `| Boards on this device |`: append ` · sync state: \`riftboard boards\` (\`--json\`: \`sync\`)`
   inside the command cell, before the closing ` |`.

Check: `grep -n "not synced yet\|sync state" skills/riftboard/SKILL.md` (in the pi-kit worktree) prints 2–3 lines.

Commit (in pi-kit, branch `riftboard-sync-state`): `riftboard skill: the sync line after writes, and sync state in riftboard boards`

---

## Step 9 (supervisor only, not a worker step): live on the laptop

After steps 1–8 are reviewed and the supervisor has merged `pi/sync-state` into origin/main (and pi-kit's
`riftboard-sync-state`), build the macOS binaries on the laptop from merged origin/main. This is the one allowed
laptop build: hal can't make a Mac binary, and only the install runs here, no test suites.

```sh
cd /Users/earv1/Documents/git/personal/riftpipe/riftpipe-pi-sync-state && git fetch origin && git checkout --detach origin/HEAD
nice -n 19 env CARGO_BUILD_JOBS=2 cargo install --path . --locked
(cd projects/kanban && nice -n 19 deno task riftboard:compile && install -m 755 dist-cli/riftboard ~/.local/bin/riftboard)
launchctl kickstart -k gui/$(id -u)/dev.riftpipe.boards
sleep 20
riftpipe boards status        # each board: "running since Ns — connected to 1 peer for Ns"
ls ~/boards/riftpipe/.riftpipe-peer.lock ~/boards/riftpipe/.riftpipe-sync.json ~/.config/riftpipe/boards-run.lock
tail -20 /tmp/riftpipe-boards.log   # "[mesh] status=connected peers=1" per board, no errors
riftboard boards              # riftpipe, unseen, homeserver: "sync: synced (1 peer)"
RIFTBOARD_AUTHOR=pi-supervisor riftboard comment riftpipe tk_7e33c614 "live on the laptop"   # stderr: "sync: connected to 1 peer; …"
```

Then tick the subtasks "Live on the laptop", "Tests" and the three feature subtasks.

## Supervisor, at the archive deploy: live check that a card written while hal restarts reaches hal

This is the card's first subtask. The supervisor does it, and no worker restarts hal's pod. While the archive deploy
rolls hal's riftboard pod (`deploy/riftboard-deploy.sh` waits on `kubectl -n riftboard rollout status deploy/riftboard`),
in a second shell on the laptop:

```sh
K="ssh hal kubectl -n riftboard exec deploy/riftboard -c peer --"
ssh hal kubectl -n riftboard get pods -w          # wait for the old pod to go Terminating
RIFTBOARD_AUTHOR=pi-supervisor riftboard create riftpipe --title "sync check during the archive deploy" --groomed
#   with the new riftboard: stderr says "saved here; not synced yet: no peer connected, …"
#   with the old one (step 9 not done yet): no line
ID=<the tk_… id it printed>
# once the new pod is Running and the deploy finished:
sleep 30; $K ls /data/boards/riftpipe/tickets/$ID        # card.md  row.toml
riftboard boards                                         # riftpipe: sync: synced (1 peer)
```

Passing: the `ls` lists `card.md` and `row.toml` within a minute of the new pod running. Record the result as a
comment on tk_7e33c614, tick its first subtask, then move the test card to Done (`riftboard done riftpipe $ID`).

## Merging

- The branch is based on origin/main bc66420. `pi/archive` also edits `projects/kanban/cli/riftboard.ts`. If it
  merges first, expect conflicts in two places:
  - USAGE (keep both the archive lines and this plan's two changed lines);
  - the `boards` case. Keep archive's `archived` counts and this plan's `sync`. The text line becomes
    `` `${slug.padEnd(20)} ${name}  (${b.cards.length} cards, ${open} open${b.archived > 0 ? `, ${b.archived} archived` : ""})  sync: ${syncSummary(sync, now)}` ``,
    and the JSON gets both `archived: b.archived` and `sync: syncJson(sync)`. archive's own `boards` tests then
    need the `  sync: not running, never synced` suffix too.
- `archive` is already in `WRITE_COMMANDS`, so `riftboard archive` prints the sync line once both are merged.
- A riftboard built from this branch, run against the laptop's current (Dec 4) riftpipe, says
  `unknown (update riftpipe)` for every board. That's expected until step 9.

## Out of scope

- Any network probe from riftboard (pinging hal, a status socket): it reads files only.
- Waiting for, or confirming, delivery of a particular edit (per-edit acks). "Connected" means the edit goes out
  now. Delivery is still gossip + full-state catch-up + anti-entropy.
- Sync state for the WebRTC/folder `connect` paths (connection ids, `--pipe`). They don't run `mesh::run`, hold no
  peer lock and write no sync file, and riftboard reports them as `stopped`.
- The web app's own sync indicator; hal's probes and homeserver manifests (no change needed: the new file is
  written on change only).
- Showing *which* peer (hal or another laptop) is connected, or per-peer last-seen in the CLI.
- A `riftboard sync` command, or a sync field in write commands' `--json` stdout.
````
