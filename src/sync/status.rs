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
