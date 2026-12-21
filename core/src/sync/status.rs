//! A mesh session's link to its board's swarm, as a pure model: the [`SyncStatus`] snapshot a
//! native peer keeps in `<dir>/.riftpipe-sync.json` (the file, its peer lock and its writes stay
//! native, in `riftpipe`'s `sync::status`), the [`SyncModel`] that moves it on neighbor changes,
//! and the [`sync_health`] projection that says whether a board's edits are synced now — what
//! `riftpipe boards status --json` reports and riftboard's `describeSync` computes. No I/O, no
//! clock: callers pass unix seconds.

use serde::{Deserialize, Serialize};

use crate::network::reconnect::link_state;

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
    /// Why local edits don't reach anyone even with a neighbor (`AuthSession::write_block`):
    /// "view-only" | "not-approved" | "no-key"; `None` when they go out.
    pub blocked: Option<String>,
    /// Last confirmed server sync timestamp from `check_head` or `POST /wake` (unix ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_server_sync_ms: Option<u64>,
}

impl SyncStatus {
    /// The last moment this snapshot's session is known to have had a neighbor: `last_peer_at`,
    /// or `connected_since` when it still says `peers > 0` (a killed session's file may still say
    /// connected: it had a peer until at least then). `None` = never.
    pub fn last_peer_seen(&self) -> Option<u64> {
        let killed_while_connected = self.connected_since.filter(|_| self.peers > 0);
        self.last_peer_at.max(killed_while_connected)
    }
}

/// The state machine behind a session's [`SyncStatus`]: neighbor counts in, snapshot out.
#[derive(Clone, Debug)]
pub struct SyncModel {
    status: SyncStatus,
    ever: bool,
}

impl SyncModel {
    /// A new session by `pid` at `now`. `last_peer_at` starts as the newest of the previous
    /// session's snapshot (`prev`, its [`SyncStatus::last_peer_seen`]) and `book_last_seen` (the
    /// PeerBook's newest seen time, 0 = none).
    pub fn start(pid: u32, now: u64, prev: Option<&SyncStatus>, book_last_seen: u64, blocked: Option<&str>) -> Self {
        let prev_server_sync_ms = prev.and_then(|p| p.last_server_sync_ms);
        let prev = prev.and_then(SyncStatus::last_peer_seen);
        let book = (book_last_seen > 0).then_some(book_last_seen);
        SyncModel {
            status: SyncStatus {
                version: SYNC_FILE_VERSION,
                pid,
                state: "waiting".to_string(),
                since: now,
                peers: 0,
                connected_since: None,
                last_peer_at: prev.max(book),
                blocked: blocked.map(str::to_string),
                last_server_sync_ms: prev_server_sync_ms,
            },
            ever: false,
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

    /// Why local edits are held now (`AuthSession::write_block`), or `None`.
    pub fn set_blocked(&mut self, blocked: Option<&str>) {
        self.status.blocked = blocked.map(str::to_string);
    }
    /// Record the latest confirmed server sync timestamp (unix ms).
    pub fn set_last_server_sync_ms(&mut self, ms: u64) {
        let next = self.status.last_server_sync_ms.map_or(ms, |cur| cur.max(ms));
        self.status.last_server_sync_ms = Some(next);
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
}

/// One board's link as `riftpipe boards status` prints it, from its [`SyncStatus`] and whether
/// its peer still runs (`running`: it holds the dir's peer lock).
pub fn link_summary(s: &SyncStatus, running: bool, now: u64) -> String {
    if !running {
        return match s.last_peer_seen() {
            Some(t) => format!("not running, last synced {}s ago", now.saturating_sub(t)),
            None => "not running, never synced".to_string(),
        };
    }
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

/// Whether a board's edits are synced now, in one word.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SyncHealthState {
    /// A running peer has a neighbor and its edits go out.
    Synced,
    /// A running peer has no neighbor; edits go out when one connects.
    Offline,
    /// A running peer may not send its edits (view-only, not approved, no key).
    Held,
    /// No peer runs on the board (or its session is ending).
    Stopped,
    /// A peer runs but reports no sync state.
    Unknown,
}

/// [`sync_health`]'s answer.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SyncHealth {
    pub state: SyncHealthState,
    /// The board's edits go out now.
    pub ok: bool,
    pub peers: usize,
    /// Unix seconds: `now` while connected, else when the board last had a peer; `None` = never
    /// or unknown.
    pub last_sync: Option<u64>,
    /// Why it isn't synced; `None` when `ok`.
    pub why: Option<String>,
}

/// A board's entry in `boards run`'s status (`boards-run.json`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunBoard<'a> {
    /// "running" | "retrying".
    pub state: &'a str,
    pub error: Option<&'a str>,
}

/// What [`sync_health`] reads: everything a native host learns from its files and locks.
#[derive(Clone, Copy, Debug)]
pub struct SyncHealthInputs<'a> {
    /// The board's slug.
    pub board: &'a str,
    /// On this device's board list.
    pub listed: bool,
    /// A process holds the board's peer lock.
    pub peer_running: bool,
    /// The board's last [`SyncStatus`] snapshot, if any.
    pub file: Option<&'a SyncStatus>,
    /// `boards run` is alive (holds its lock).
    pub run_alive: bool,
    /// This board's entry in `boards run`'s status.
    pub run_board: Option<RunBoard<'a>>,
    /// Unix seconds.
    pub now: u64,
}

const UNKNOWN_WHY: &str = "the riftpipe peer running on this board doesn't report sync state";

fn blocked_why(blocked: &str) -> String {
    match blocked {
        "view-only" => "this device can only view this board; ask an admin to approve it to edit".to_string(),
        "not-approved" => "this device isn't approved on this board yet; approve it in the browser".to_string(),
        "no-key" => "this device doesn't hold the board's current key yet; an admin's browser wraps it in".to_string(),
        other => format!("local edits are held ({other})"),
    }
}

/// `secs` as `42s`, `5m`, `3h` or `2d` (rounded down).
pub fn ago_text(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

fn last_sync_text(t: Option<u64>, now: u64) -> String {
    match t {
        None => "never synced with a peer".to_string(),
        Some(t) => format!("last synced {} ago", ago_text(now.saturating_sub(t))),
    }
}

/// `text` folded onto one line.
fn one_line(text: &str) -> String {
    text.split('\n').map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ")
}

/// Is this board's edit synced? The live/stale/held/offline classification of a board from what
/// its host knows locally (never the network).
pub fn sync_health(i: &SyncHealthInputs<'_>) -> SyncHealth {
    let f = i.file;
    // The lock still held but the snapshot says "stopped": the session is ending (it writes that last).
    let ending = i.peer_running && f.is_some_and(|f| f.state == "stopped");
    if !i.peer_running || ending {
        let last = f.and_then(SyncStatus::last_peer_seen);
        let why = if ending {
            "riftpipe's session on this board is ending".to_string()
        } else if !i.listed {
            "no riftpipe peer is running on this board (riftpipe boards join, then riftpipe boards run)".to_string()
        } else if !i.run_alive {
            "riftpipe boards run isn't running here (start it: riftpipe boards run, or its launchd/systemd service)"
                .to_string()
        } else if let Some(RunBoard { state: "retrying", error }) = i.run_board {
            format!("riftpipe boards run is retrying {}: {}", i.board, one_line(error.unwrap_or("its session ended")))
        } else {
            format!("riftpipe boards run hasn't started {} yet", i.board)
        };
        return SyncHealth {
            state: SyncHealthState::Stopped,
            ok: false,
            peers: 0,
            last_sync: last,
            why: Some(format!("{why}; {}", last_sync_text(last, i.now))),
        };
    }
    let Some(f) = f else {
        return SyncHealth {
            state: SyncHealthState::Unknown,
            ok: false,
            peers: 0,
            last_sync: None,
            why: Some(UNKNOWN_WHY.to_string()),
        };
    };
    if let Some(b) = &f.blocked {
        return SyncHealth {
            state: SyncHealthState::Held,
            ok: false,
            peers: f.peers,
            last_sync: if f.peers > 0 { Some(i.now) } else { f.last_peer_at },
            why: Some(blocked_why(b)),
        };
    }
    if f.peers == 0 {
        return SyncHealth {
            state: SyncHealthState::Offline,
            ok: false,
            peers: 0,
            last_sync: f.last_peer_at,
            why: Some(format!(
                "no peer connected, {}; it goes out when one connects",
                last_sync_text(f.last_peer_at, i.now)
            )),
        };
    }
    SyncHealth { state: SyncHealthState::Synced, ok: true, peers: f.peers, last_sync: Some(i.now), why: None }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn connected() -> SyncStatus {
        SyncStatus {
            version: 1,
            pid: 1,
            state: "connected".into(),
            since: 100,
            peers: 1,
            connected_since: Some(100),
            last_peer_at: None,
            blocked: None,
            last_server_sync_ms: None,
        }
    }

    #[test]
    fn model_tracks_neighbors_and_state_changes() {
        let mut m = SyncModel::start(7, 100, None, 0, None);
        let s = m.status();
        assert_eq!((s.state.as_str(), s.pid, s.peers, s.since, s.connected_since, s.last_peer_at), ("waiting", 7, 0, 100, None, None));

        m.on_neighbors(1, 110);
        let s = m.status();
        assert_eq!((s.state.as_str(), s.peers, s.since, s.connected_since), ("connected", 1, 110, Some(110)));

        m.on_neighbors(2, 120);
        let s = m.status();
        assert_eq!((s.peers, s.since, s.connected_since), (2, 110, Some(110)), "still the same connection");

        m.on_neighbors(0, 130);
        let s = m.status();
        assert_eq!(
            (s.state.as_str(), s.peers, s.since, s.connected_since, s.last_peer_at),
            ("reconnecting", 0, 130, None, Some(130))
        );

        m.set_blocked(Some("not-approved"));
        assert_eq!(m.status().blocked.as_deref(), Some("not-approved"));
        m.on_neighbors(1, 140);
        m.end(150);
        let s = m.status();
        assert_eq!((s.state.as_str(), s.peers, s.connected_since, s.last_peer_at, s.since), ("stopped", 0, None, Some(150), 150));
    }

    #[test]
    fn start_takes_the_newest_of_the_previous_snapshot_and_the_peer_book() {
        assert_eq!(SyncModel::start(1, 100, None, 0, None).status().last_peer_at, None, "never had a peer");
        assert_eq!(SyncModel::start(1, 100, None, 50, None).status().last_peer_at, Some(50), "from the book");
        let killed = SyncStatus { since: 150, connected_since: Some(150), last_peer_at: Some(90), ..connected() };
        let m = SyncModel::start(1, 200, Some(&killed), 120, Some("no-key"));
        assert_eq!(m.status().last_peer_at, Some(150), "killed while connected");
        assert_eq!(m.status().blocked.as_deref(), Some("no-key"));
        assert_eq!(SyncModel::start(1, 200, Some(&killed), 300, None).status().last_peer_at, Some(300), "a newer book wins");
    }

    #[test]
    fn link_summary_says_peers_or_last_sync_and_held_edits() {
        let s = connected();
        assert_eq!(link_summary(&s, true, 130), "connected to 1 peer for 30s");
        assert_eq!(link_summary(&s, false, 130), "not running, last synced 30s ago", "killed while connected");
        let s = SyncStatus { peers: 3, ..s };
        assert_eq!(link_summary(&s, true, 130), "connected to 3 peers for 30s");
        let s = SyncStatus { state: "reconnecting".into(), peers: 0, connected_since: None, last_peer_at: Some(70), ..s };
        assert_eq!(link_summary(&s, true, 130), "no peer connected, last synced 60s ago");
        assert_eq!(link_summary(&s, false, 130), "not running, last synced 60s ago");
        let s = SyncStatus { last_peer_at: None, blocked: Some("not-approved".into()), ..s };
        assert_eq!(link_summary(&s, true, 130), "no peer connected, never synced; local edits held (not-approved)");
        assert_eq!(link_summary(&s, false, 130), "not running, never synced");
    }

    fn inputs<'a>(file: Option<&'a SyncStatus>, peer_running: bool) -> SyncHealthInputs<'a> {
        SyncHealthInputs { board: "alpha", listed: true, peer_running, file, run_alive: true, run_board: None, now: 1000 }
    }

    #[test]
    fn health_synced_offline_held_unknown_for_a_running_peer() {
        let s = connected();
        let h = sync_health(&inputs(Some(&s), true));
        assert_eq!(h, SyncHealth { state: SyncHealthState::Synced, ok: true, peers: 1, last_sync: Some(1000), why: None });

        let off = SyncStatus { state: "reconnecting".into(), peers: 0, connected_since: None, last_peer_at: Some(940), ..s.clone() };
        let h = sync_health(&inputs(Some(&off), true));
        assert_eq!((h.state, h.ok, h.last_sync), (SyncHealthState::Offline, false, Some(940)));
        assert_eq!(h.why.as_deref(), Some("no peer connected, last synced 1m ago; it goes out when one connects"));

        let held = SyncStatus { blocked: Some("view-only".into()), ..s.clone() };
        let h = sync_health(&inputs(Some(&held), true));
        assert_eq!((h.state, h.ok, h.peers, h.last_sync), (SyncHealthState::Held, false, 1, Some(1000)));
        assert!(h.why.unwrap().contains("can only view"));
        let odd = SyncStatus { blocked: Some("other".into()), peers: 0, last_peer_at: Some(5), ..s };
        let h = sync_health(&inputs(Some(&odd), true));
        assert_eq!((h.last_sync, h.why.as_deref()), (Some(5), Some("local edits are held (other)")));

        let h = sync_health(&inputs(None, true));
        assert_eq!((h.state, h.ok, h.peers, h.last_sync), (SyncHealthState::Unknown, false, 0, None));
    }

    #[test]
    fn health_stopped_says_why_and_when_it_last_synced() {
        let s = connected();
        let mut i = inputs(Some(&s), false);
        let h = sync_health(&i);
        assert_eq!((h.state, h.ok, h.peers, h.last_sync), (SyncHealthState::Stopped, false, 0, Some(100)), "killed while connected");
        assert_eq!(h.why.as_deref(), Some("riftpipe boards run hasn't started alpha yet; last synced 15m ago"));

        i.run_board = Some(RunBoard { state: "retrying", error: Some("dial failed\n  timed out") });
        assert_eq!(
            sync_health(&i).why.as_deref(),
            Some("riftpipe boards run is retrying alpha: dial failed timed out; last synced 15m ago")
        );
        i.run_alive = false;
        assert!(sync_health(&i).why.unwrap().starts_with("riftpipe boards run isn't running here"));
        i.listed = false;
        assert!(sync_health(&i).why.unwrap().starts_with("no riftpipe peer is running on this board"));

        let stopped = SyncStatus { state: "stopped".into(), peers: 0, connected_since: None, last_peer_at: None, ..s };
        let h = sync_health(&inputs(Some(&stopped), true));
        assert_eq!(h.state, SyncHealthState::Stopped);
        assert_eq!(h.why.as_deref(), Some("riftpipe's session on this board is ending; never synced with a peer"));
        let h = sync_health(&inputs(None, false));
        assert_eq!((h.state, h.last_sync), (SyncHealthState::Stopped, None));
    }

    #[test]
    fn ago_text_rounds_down_to_one_unit() {
        assert_eq!(ago_text(0), "0s");
        assert_eq!(ago_text(59), "59s");
        assert_eq!(ago_text(60), "1m");
        assert_eq!(ago_text(3599), "59m");
        assert_eq!(ago_text(3600), "1h");
        assert_eq!(ago_text(86_399), "23h");
        assert_eq!(ago_text(86_400 * 3), "3d");
    }
}
