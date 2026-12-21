//! `<dir>/.riftpipe-sync.json` ([`SYNC_FILE`]): how a mesh session on `dir` is linked to its board's
//! swarm — direct neighbors now, since when, when it last had one, and whether its local edits can
//! reach anyone. Machine-local (a dot-file: never synced). Only the holder of `dir`'s peer lock writes
//! it: `mesh::run` right after taking the lock, whenever a field changes, and once more when the
//! session ends (`state = "stopped"`, from `Drop`, before the lock goes); never on a timer. It stays
//! after the session, so a reader can still say when `dir` last synced. Whether its writer still runs
//! is `control::peer_running(dir)`, not this file: a killed peer leaves its last snapshot behind.
//!
//! The snapshot and its state machine are core's `sync::status` ([`SyncStatus`], [`SyncModel`]);
//! this module owns the file, its lock and its writes.

use std::path::{Path, PathBuf};

pub use riftpipe_core::sync::status::{SyncModel, SyncStatus, SYNC_FILE_VERSION};

pub const SYNC_FILE: &str = ".riftpipe-sync.json";

/// `dir`'s [`SYNC_FILE`], parsed; `None` when it's missing or unreadable.
pub fn read_sync_status(dir: &Path) -> Option<SyncStatus> {
    serde_json::from_str(&std::fs::read_to_string(dir.join(SYNC_FILE)).ok()?).ok()
}

/// A session's [`SyncStatus`], written to `dir` by [`SyncTracker::save`] only when it changed.
/// It holds `dir`'s peer lock (`control::lock_peer`) for the session. Dropping it ends the session:
/// `state = "stopped"`, saved, then the lock released.
pub struct SyncTracker {
    dir: PathBuf,
    /// `dir`'s peer lock; `None` when another peer holds it, and then nothing is written.
    lock: Option<std::fs::File>,
    model: SyncModel,
    last_written: Vec<u8>,
    warned: bool,
}

impl SyncTracker {
    /// A new session on `dir` at `now` ([`SyncModel::start`] over `dir`'s previous file). `lock` is
    /// `dir`'s peer lock, held until the tracker is dropped; without it (another peer runs on
    /// `dir`) [`save`](Self::save) writes nothing. Nothing is written until [`save`](Self::save).
    pub fn start(dir: &Path, lock: Option<std::fs::File>, now: u64, book_last_seen: u64, blocked: Option<&str>) -> Self {
        let prev = read_sync_status(dir);
        SyncTracker {
            dir: dir.to_path_buf(),
            lock,
            model: SyncModel::start(std::process::id(), now, prev.as_ref(), book_last_seen, blocked),
            last_written: Vec::new(),
            warned: false,
        }
    }

    pub fn status(&self) -> &SyncStatus {
        self.model.status()
    }

    /// The session now has `n` direct neighbors.
    pub fn on_neighbors(&mut self, n: usize, now: u64) {
        self.model.on_neighbors(n, now);
    }

    /// Why local edits are held now (`TreePeer::write_block`), or `None`.
    pub fn set_blocked(&mut self, blocked: Option<&str>) {
        self.model.set_blocked(blocked);
    }
    /// Record the latest confirmed server sync timestamp (unix ms).
    pub fn set_last_server_sync_ms(&mut self, ms: u64) {
        self.model.set_last_server_sync_ms(ms);
    }

    /// The session ended at `now`.
    pub fn end(&mut self, now: u64) {
        self.model.end(now);
    }

    /// Write [`SYNC_FILE`] (`.tmp` + rename) when the status differs from the last write and this
    /// tracker holds the peer lock. Returns whether it wrote. A failed write is reported once and
    /// retried on the next call.
    pub fn save(&mut self) -> bool {
        if self.lock.is_none() {
            return false;
        }
        let bytes = serde_json::to_vec_pretty(self.model.status()).unwrap_or_default();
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
    use crate::sync::control::{lock_peer, peer_running};

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("riftpipe-status-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn tracker_records_neighbors_and_writes_only_on_change() {
        let d = dir("track");
        let mut t = SyncTracker::start(&d, lock_peer(&d), 100, 0, None);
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
            let mut t = SyncTracker::start(&d, lock_peer(&d), 100, 0, None);
            t.on_neighbors(1, 110);
            t.save();
        }
        let s = read_sync_status(&d).unwrap();
        assert_eq!((s.state.as_str(), s.peers, s.connected_since), ("stopped", 0, None));
        assert!(s.last_peer_at.is_some_and(|t| t >= 110), "ended while connected: {s:?}");

        let t = SyncTracker::start(&d, lock_peer(&d), 200, 0, None);
        assert_eq!(t.status().last_peer_at, s.last_peer_at, "carried over");
        assert_eq!((t.status().state.as_str(), t.status().since), ("waiting", 200));
        drop(t);
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn start_takes_the_newest_of_the_old_file_and_the_peer_book() {
        let d = dir("start");
        // No lock: these trackers write nothing, so each start reads only what the test wrote.
        assert_eq!(SyncTracker::start(&d, None, 100, 0, None).status().last_peer_at, None, "never had a peer");
        assert_eq!(SyncTracker::start(&d, None, 100, 50, None).status().last_peer_at, Some(50), "from the book");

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
            last_server_sync_ms: None,
        };
        std::fs::write(d.join(SYNC_FILE), serde_json::to_vec(&killed).unwrap()).unwrap();
        let t = SyncTracker::start(&d, None, 200, 120, Some("no-key"));
        assert_eq!(t.status().last_peer_at, Some(150));
        assert_eq!(t.status().blocked.as_deref(), Some("no-key"));
        drop(t);
        assert_eq!(SyncTracker::start(&d, None, 200, 300, None).status().last_peer_at, Some(300), "a newer book wins");
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn the_file_is_camel_case_json() {
        let d = dir("json");
        let mut t = SyncTracker::start(&d, lock_peer(&d), 100, 0, None);
        t.on_neighbors(1, 110);
        t.save();
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(d.join(SYNC_FILE)).unwrap()).unwrap();
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["blocked", "connectedSince", "lastPeerAt", "peers", "pid", "since", "state", "version"]);
        drop(t);
        std::fs::remove_dir_all(&d).ok();
    }

    /// `mesh::run` starts the tracker with the lock it just took and saves at once: a dead
    /// session's "connected" file is replaced while the lock is held. A tracker without the lock
    /// (a second peer on `dir`) writes nothing, not even "stopped" when dropped.
    #[test]
    fn only_the_peer_lock_holder_writes_the_file() {
        let d = dir("lock");
        let killed = SyncStatus {
            version: 1,
            pid: 1,
            state: "connected".into(),
            since: 150,
            peers: 1,
            connected_since: Some(150),
            last_peer_at: None,
            blocked: None,
            last_server_sync_ms: None,
        };
        std::fs::write(d.join(SYNC_FILE), serde_json::to_vec(&killed).unwrap()).unwrap();

        let mut t = SyncTracker::start(&d, lock_peer(&d), 200, 0, None);
        assert!(peer_running(&d), "the tracker holds the lock");
        assert!(t.save());
        let s = read_sync_status(&d).unwrap();
        assert_eq!((s.state.as_str(), s.pid, s.peers, s.last_peer_at), ("waiting", std::process::id(), 0, Some(150)));

        let mut second = SyncTracker::start(&d, None, 210, 0, None);
        second.on_neighbors(1, 210);
        assert!(!second.save(), "no lock: no write");
        drop(second);
        assert_eq!(read_sync_status(&d).unwrap().state, "waiting", "nor on drop");

        drop(t);
        assert_eq!(read_sync_status(&d).unwrap().state, "stopped");
        assert!(!peer_running(&d), "released after the last write");
        std::fs::remove_dir_all(&d).ok();
    }
}
