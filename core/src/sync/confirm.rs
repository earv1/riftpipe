//! Per-peer, per-path sync confirmation derived from existing `SyncMsg::Hello` digests
//! (Layer 1 of R2 — zero wire changes).
//!
//! Peers already exchange `SyncMsg::Hello { versions, lww_versions }` on connect and during
//! periodic anti-entropy. [`SyncConfirmTracker`] records the latest direct `Hello` digest per
//! peer (`[u8; 32]`) and projects it against the current [`Syncer`] state into a
//! [`SyncConfirmSnapshot`]:
//! - `.wal` logs: per-writer contiguous confirmed frame seq (0-indexed), verified against our
//!   prefix hash so equivocated replicas are never falsely confirmed.
//! - LWW files (including `events/*.jsonl` segments and regular files): confirmed monotonic
//!   version `>=` our current version.
//! - Structured records (`*.toml`): confirmed digest matching our current record digest.
//! - Managed text CRDTs (`.md`): confirmed version vector containing every op in our current doc.
//!
//! Pure Rust, sans-I/O, wasm-safe, explicit `now_ms`.

use std::collections::{BTreeMap, BTreeSet};

use crate::file_types::record;

use super::mode::SyncMode;
use super::paths::{is_image_path, is_record_path, is_text_path, is_wal_path};
use super::syncer::Syncer;
use super::wal_wire::{wal_hashes, wal_wm};
use super::wire::{SyncMsg, Vv};

/// Raw per-peer digest captured from a direct `SyncMsg::Hello`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct PeerHelloDigest {
    observed_at_ms: u64,
    /// `.wal` path -> (writer -> (contiguous watermark seq, optional prefix hash)).
    wals: BTreeMap<String, BTreeMap<String, (u64, Option<u32>)>>,
    /// `.md` path -> version vector.
    text: BTreeMap<String, Vv>,
    /// LWW path (including `events/*.jsonl`) -> monotonic version.
    lww: BTreeMap<String, u64>,
    /// Record path (`*.toml`) -> record digest.
    records: BTreeMap<String, u64>,
}

impl PeerHelloDigest {
    fn from_hello(versions: &[(String, Vv)], lww_versions: &[(String, u64)], now_ms: u64) -> Self {
        let mut digest = Self { observed_at_ms: now_ms, ..Self::default() };
        for (path, vv) in versions {
            if is_wal_path(path) {
                let wm = wal_wm(vv);
                let hashes = wal_hashes(vv);
                let mut entries = BTreeMap::new();
                for (w, s) in wm {
                    let h = hashes.get(&w).copied();
                    entries.insert(w, (s, h));
                }
                if !entries.is_empty() {
                    digest.wals.insert(path.clone(), entries);
                }
            } else if is_text_path(path) {
                digest.text.insert(path.clone(), vv.clone());
            }
        }
        for (path, v) in lww_versions {
            if is_wal_path(path) || is_image_path(path) || is_text_path(path) {
                continue;
            }
            if is_record_path(path) {
                digest.records.insert(path.clone(), *v);
            } else {
                digest.lww.insert(path.clone(), *v);
            }
        }
        digest
    }

    /// Monotonically merge an admitted relayed `Hello` digest so multi-hop peers (e.g. a sink
    /// behind a plumtree-pruned edge) confirm progress without another spoke's empty `Hello`
    /// erasing it.
    fn merge_monotonic(&mut self, other: PeerHelloDigest) {
        self.observed_at_ms = self.observed_at_ms.max(other.observed_at_ms);
        for (path, entries) in other.wals {
            let dst = self.wals.entry(path).or_default();
            for (writer, (seq, hash)) in entries {
                if hash.is_none() {
                    continue;
                }
                match dst.get(&writer) {
                    Some(&(cur_seq, _)) if cur_seq >= seq => {}
                    _ => {
                        dst.insert(writer, (seq, hash));
                    }
                }
            }
        }
        for (path, v) in other.lww {
            self.lww.entry(path).and_modify(|cur| *cur = (*cur).max(v)).or_insert(v);
        }
        for (path, d) in other.records {
            self.records.insert(path, d);
        }
        for (path, vv) in other.text {
            let dst = self.text.entry(path).or_default();
            for (agent, seq) in vv {
                if let Some((_, cur)) = dst.iter_mut().find(|(a, _)| *a == agent) {
                    *cur = (*cur).max(seq);
                } else {
                    dst.push((agent, seq));
                }
            }
        }
    }
}

/// Per-path confirmation status for one remote peer relative to our current local [`Syncer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathConfirm {
    /// `.wal` log confirmation.
    Wal {
        /// Per-writer highest contiguous 0-indexed frame seq confirmed by this peer (after
        /// verifying prefix hash match against our replica whenever we hold that prefix).
        confirmed_watermarks: BTreeMap<String, u64>,
        /// Per-writer highest contiguous 0-indexed frame seq currently held locally.
        local_watermarks: BTreeMap<String, u64>,
        /// True when the peer holds every writer's frames up to our current local watermark
        /// without prefix-hash equivocation.
        caught_up: bool,
    },
    /// LWW file confirmation (covers `events/*.jsonl` active/segment logs and regular files).
    Lww {
        /// Version confirmed by the peer's latest `Hello`, if present.
        confirmed_version: Option<u64>,
        /// Our current local LWW version, if held.
        local_version: Option<u64>,
        /// True when `confirmed_version >= local_version` (or we hold no live version).
        caught_up: bool,
    },
    /// Structured record (`*.toml`) confirmation.
    Record {
        /// True when the peer's record digest equals ours (or we hold no live record).
        caught_up: bool,
    },
    /// Managed text CRDT (`.md`) confirmation.
    Text {
        /// True when the peer's version vector knows every op in our current document.
        caught_up: bool,
    },
    /// Locally tombstoned path confirmation.
    Deleted {
        /// True when the peer no longer advertises this deleted path in its `Hello`.
        caught_up: bool,
    },
}

impl PathConfirm {
    /// Whether this peer has confirmed receipt of our current local state for this path.
    pub fn is_caught_up(&self) -> bool {
        match self {
            Self::Wal { caught_up, .. }
            | Self::Lww { caught_up, .. }
            | Self::Record { caught_up }
            | Self::Text { caught_up }
            | Self::Deleted { caught_up } => *caught_up,
        }
    }

    /// For a `.wal` path, the highest contiguous 0-indexed frame seq confirmed for `writer`.
    pub fn wal_confirmed_seq(&self, writer: &str) -> Option<u64> {
        match self {
            Self::Wal { confirmed_watermarks, .. } => confirmed_watermarks.get(writer).copied(),
            _ => None,
        }
    }

    /// For an LWW path (including `events/*.jsonl`), the version confirmed by this peer.
    pub fn lww_confirmed_version(&self) -> Option<u64> {
        match self {
            Self::Lww { confirmed_version, .. } => *confirmed_version,
            _ => None,
        }
    }
}

/// Sync confirmation state for a single direct peer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerSyncConfirm {
    /// Direct peer identifier (iroh EndpointId bytes in mesh mode).
    pub peer: [u8; 32],
    /// Caller-supplied timestamp (ms) when this peer's latest direct `Hello` was observed.
    pub observed_at_ms: u64,
    /// Per-path confirmation details for every locally held (or peer-confirmed) path.
    pub paths: BTreeMap<String, PathConfirm>,
    /// True when every outbound-permitted local path in our syncer is caught up on this peer.
    pub all_local_synced: bool,
    /// True when this peer's latest `Hello` advertises inbound-permitted state that our local
    /// syncer has not yet received.
    pub peer_ahead: bool,
}

impl PeerSyncConfirm {
    /// Highest contiguous 0-indexed WAL frame seq confirmed by this peer for `(path, writer)`.
    pub fn wal_confirmed_seq(&self, path: &str, writer: &str) -> Option<u64> {
        self.paths.get(path).and_then(|c| c.wal_confirmed_seq(writer))
    }

    /// True when this peer has confirmed `path` for `writer` up to at least `seq` (0-indexed).
    pub fn is_wal_seq_confirmed(&self, path: &str, writer: &str, seq: u64) -> bool {
        self.wal_confirmed_seq(path, writer).is_some_and(|c| c >= seq)
    }

    /// Highest LWW version confirmed by this peer for `path` (e.g. `events/<dev>.jsonl`).
    pub fn lww_confirmed_version(&self, path: &str) -> Option<u64> {
        self.paths.get(path).and_then(PathConfirm::lww_confirmed_version)
    }

    /// True when this peer has confirmed our current local state for `path`.
    pub fn is_path_synced(&self, path: &str) -> bool {
        self.paths.get(path).is_some_and(PathConfirm::is_caught_up)
    }

    /// True when both sides are mutually in sync for this peer (`all_local_synced && !peer_ahead`).
    pub fn is_mutually_synced(&self) -> bool {
        self.all_local_synced && !self.peer_ahead
    }
}

/// Immutable snapshot of Layer 1 sync confirmation across all observed direct peers.
///
/// Designed for both synchronous inspection and reactive `tokio::sync::watch` delivery.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncConfirmSnapshot {
    /// Local syncer's WAL writer id (used by convenience helpers like [`Self::local_wal_confirmed_seq`]).
    pub local_wal_writer: String,
    /// Local syncer's current monotonic generation at snapshot creation.
    pub local_generation: u64,
    /// Per-peer confirmation snapshots keyed by direct (or cryptographically signed) peer id.
    pub peers: BTreeMap<[u8; 32], PeerSyncConfirm>,
    /// Monotonic aggregate confirmation observed from unsigned admitted relayed `Hello`s
    /// (for multi-hop plumtree meshes where a sink's `Hello` arrives relayed through another peer).
    pub relayed: Option<PeerSyncConfirm>,
}

impl SyncConfirmSnapshot {
    fn all_views(&self) -> impl Iterator<Item = &PeerSyncConfirm> {
        self.peers.values().chain(self.relayed.iter())
    }

    /// Number of direct/signed peers from which at least one `Hello` has been observed.
    pub fn peer_count(&self) -> usize {
        self.peers.len()
    }

    /// Confirmation snapshot for a specific peer, if observed.
    pub fn peer(&self, peer: &[u8; 32]) -> Option<&PeerSyncConfirm> {
        self.peers.get(peer)
    }

    /// Highest contiguous 0-indexed WAL frame seq confirmed by `peer` for `(path, writer)`.
    pub fn wal_confirmed_seq(&self, peer: &[u8; 32], path: &str, writer: &str) -> Option<u64> {
        self.peers.get(peer).and_then(|p| p.wal_confirmed_seq(path, writer))
    }

    /// Highest contiguous 0-indexed WAL frame seq confirmed by **any** admitted peer (direct or
    /// relayed) for `(path, writer)`.
    pub fn max_wal_confirmed_seq(&self, path: &str, writer: &str) -> Option<u64> {
        self.all_views().filter_map(|p| p.wal_confirmed_seq(path, writer)).max()
    }

    /// Highest contiguous 0-indexed WAL frame seq confirmed by `peer` for **this syncer's own**
    /// WAL writer id on `path`.
    pub fn local_wal_confirmed_seq(&self, peer: &[u8; 32], path: &str) -> Option<u64> {
        self.wal_confirmed_seq(peer, path, &self.local_wal_writer)
    }

    /// Highest contiguous 0-indexed WAL frame seq confirmed by **any** admitted peer for **this
    /// syncer's own** WAL writer id on `path`.
    pub fn max_local_wal_confirmed_seq(&self, path: &str) -> Option<u64> {
        self.max_wal_confirmed_seq(path, &self.local_wal_writer)
    }

    /// True when `peer` has confirmed our current local state for `path`.
    pub fn is_path_synced_to(&self, peer: &[u8; 32], path: &str) -> bool {
        self.peers.get(peer).is_some_and(|p| p.is_path_synced(path))
    }

    /// True when at least one admitted peer (direct or relayed) has confirmed our current local
    /// state for `path`.
    pub fn is_path_synced_to_any(&self, path: &str) -> bool {
        self.all_views().any(|p| p.is_path_synced(path))
    }

    /// True when at least one admitted peer (direct or relayed) has confirmed `path` for `writer`
    /// up to at least `seq` (0-indexed). Useful for pre-framed WAL files authored under an
    /// application writer id (such as a node id).
    pub fn is_wal_synced_to_any(&self, path: &str, writer: &str, seq: u64) -> bool {
        self.max_wal_confirmed_seq(path, writer).is_some_and(|c| c >= seq)
    }

    /// True when at least one admitted peer (direct or relayed) has confirmed `path` for our
    /// local WAL writer up to at least `seq` (0-indexed).
    pub fn is_local_wal_synced_to_any(&self, path: &str, seq: u64) -> bool {
        self.max_local_wal_confirmed_seq(path).is_some_and(|c| c >= seq)
    }

    /// True when `peer` has confirmed every outbound-permitted local path in our syncer.
    pub fn is_all_synced_to(&self, peer: &[u8; 32]) -> bool {
        self.peers.get(peer).is_some_and(|p| p.all_local_synced)
    }

    /// True when at least one admitted peer (direct or relayed) has confirmed every
    /// outbound-permitted local path.
    pub fn is_all_synced_to_any(&self) -> bool {
        self.all_views().any(|p| p.all_local_synced)
    }

    /// Number of direct/signed peers that are mutually in sync with our local state
    /// (`all_local_synced && !peer_ahead`).
    pub fn peer_count_confirmed(&self) -> usize {
        self.peers.values().filter(|p| p.is_mutually_synced()).count()
    }
}

/// Pure, sans-I/O tracker of per-peer `SyncMsg::Hello` digests for Layer 1 sync confirmation.
#[derive(Clone, Debug, Default)]
pub struct SyncConfirmTracker {
    digests: BTreeMap<[u8; 32], PeerHelloDigest>,
    relayed: Option<PeerHelloDigest>,
}

impl SyncConfirmTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a direct (or cryptographically signed) `SyncMsg::Hello` received from `peer` at `now_ms`.
    /// Non-`Hello` messages are ignored and return `false`.
    pub fn observe_hello(&mut self, peer: [u8; 32], msg: &SyncMsg, now_ms: u64) -> bool {
        let (SyncMsg::Hello { versions, lww_versions }
        | SyncMsg::ScopedHello { versions, lww_versions, .. }) = msg
        else {
            return false;
        };
        self.digests.insert(peer, PeerHelloDigest::from_hello(versions, lww_versions, now_ms));
        true
    }

    /// Record an unsigned admitted `SyncMsg::Hello` that arrived relayed through another peer
    /// (`direct == false`, e.g. across a plumtree-pruned edge in an N-peer mesh).
    /// Merged monotonically so another spoke's empty `Hello` cannot erase a sink's confirmation.
    pub fn observe_relayed_hello(&mut self, msg: &SyncMsg, now_ms: u64) -> bool {
        let (SyncMsg::Hello { versions, lww_versions }
        | SyncMsg::ScopedHello { versions, lww_versions, .. }) = msg
        else {
            return false;
        };
        let digest = PeerHelloDigest::from_hello(versions, lww_versions, now_ms);
        match &mut self.relayed {
            Some(cur) => cur.merge_monotonic(digest),
            None => self.relayed = Some(digest),
        }
        true
    }

    /// Drop a peer's cached digest (for example, if a caller wants to forget a permanently
    /// removed peer). Note: transient disconnects usually keep the last confirmed watermark
    /// because confirmation is monotonic; calling `forget_peer` is optional.
    pub fn forget_peer(&mut self, peer: &[u8; 32]) -> bool {
        self.digests.remove(peer).is_some()
    }

    /// Project all observed peer digests against the current `syncer` state under `mode`.
    pub fn snapshot(&self, syncer: &Syncer, mode: &SyncMode) -> SyncConfirmSnapshot {
        let local_wal_writer = syncer.wal_writer();
        let local_generation = syncer.generation();
        let mut peers = BTreeMap::new();
        for (&peer, digest) in &self.digests {
            peers.insert(peer, project_peer(peer, digest, syncer, mode));
        }
        let relayed = self.relayed.as_ref().map(|d| project_peer([0u8; 32], d, syncer, mode));
        SyncConfirmSnapshot { local_wal_writer, local_generation, peers, relayed }
    }
}

fn project_peer(
    peer: [u8; 32],
    digest: &PeerHelloDigest,
    syncer: &Syncer,
    mode: &SyncMode,
) -> PeerSyncConfirm {
    let mut paths = BTreeMap::new();
    let mut all_local_synced = true;
    let mut peer_ahead = false;

    // Collect every path held locally or mentioned in the peer's digest.
    let mut wal_paths: BTreeSet<&str> = syncer.wals.keys().map(String::as_str).collect();
    wal_paths.extend(digest.wals.keys().map(String::as_str));
    for path in wal_paths {
        if !syncer.path_filter.allows_file(path) {
            continue;
        }
        let local_replica = syncer.wals.get(path);
        let local_watermarks = local_replica.map(|r| r.watermarks()).unwrap_or_default();
        let mut confirmed_watermarks = BTreeMap::new();
        if let Some(their_entries) = digest.wals.get(path) {
            for (writer, &(their_seq, their_hash)) in their_entries {
                // Require an affirmative prefix-hash match whenever we hold frames for this WAL:
                // rejects omitted hashes, corrupt frames, and inflated `their_seq > local_seq`
                // claims whose prefix cannot be verified locally.
                let verified = match (local_replica, their_hash) {
                    (Some(r), Some(h)) => r.prefix_hash(writer, their_seq) == Some(h),
                    _ => false,
                };
                if verified {
                    confirmed_watermarks.insert(writer.clone(), their_seq);
                }
            }
        }
        let caught_up = local_watermarks
            .iter()
            .all(|(w, local_seq)| confirmed_watermarks.get(w).is_some_and(|c| *c >= *local_seq));
        if !local_watermarks.is_empty() && mode.allows_outbound_path(path) && !caught_up {
            all_local_synced = false;
        }
        if mode.allows_inbound_path(path) {
            if let Some(their_entries) = digest.wals.get(path) {
                if their_entries.iter().any(|(w, &(their_seq, _))| {
                    local_watermarks.get(w).is_none_or(|&loc| their_seq > loc)
                }) {
                    peer_ahead = true;
                }
            }
        }
        paths.insert(
            path.to_string(),
            PathConfirm::Wal { confirmed_watermarks, local_watermarks, caught_up },
        );
    }

    // LWW paths (including events/*.jsonl and committed large-file blob manifests).
    let mut lww_paths: BTreeSet<&str> = syncer.lww.keys().map(String::as_str).collect();
    lww_paths.extend(syncer.blob_manifests.keys().map(String::as_str));
    lww_paths.extend(digest.lww.keys().map(String::as_str));
    for path in lww_paths {
        if !syncer.path_filter.allows_file(path) || syncer.tombs.contains_key(path) {
            continue; // handled in tombstones below
        }
        let local_version = syncer
            .lww
            .get(path)
            .map(|(v, _)| *v)
            .or_else(|| syncer.blob_manifests.get(path).map(|(v, _)| *v));
        let confirmed_version = digest.lww.get(path).copied();
        let caught_up = match (local_version, confirmed_version) {
            (Some(loc), Some(conf)) => conf >= loc,
            (Some(_), None) => false,
            (None, _) => true,
        };
        if local_version.is_some() && mode.allows_outbound_path(path) && !caught_up {
            all_local_synced = false;
        }
        if mode.allows_inbound_path(path)
            && confirmed_version.is_some_and(|conf| local_version.is_none_or(|loc| conf > loc))
        {
            peer_ahead = true;
        }
        paths.insert(
            path.to_string(),
            PathConfirm::Lww { confirmed_version, local_version, caught_up },
        );
    }

    // Records (*.toml).
    let mut rec_paths: BTreeSet<&str> = syncer.records.keys().map(String::as_str).collect();
    rec_paths.extend(digest.records.keys().map(String::as_str));
    for path in rec_paths {
        if !syncer.path_filter.allows_file(path) || syncer.tombs.contains_key(path) {
            continue;
        }
        let local_digest = syncer.records.get(path).map(record::digest);
        let peer_digest = digest.records.get(path).copied();
        let caught_up = match (local_digest, peer_digest) {
            (Some(loc), Some(conf)) => conf == loc,
            (Some(_), None) => false,
            (None, _) => true,
        };
        if local_digest.is_some() && mode.allows_outbound_path(path) && !caught_up {
            all_local_synced = false;
        }
        if mode.allows_inbound_path(path)
            && peer_digest.is_some_and(|conf| local_digest != Some(conf))
        {
            peer_ahead = true;
        }
        paths.insert(path.to_string(), PathConfirm::Record { caught_up });
    }

    // Managed text docs (*.md).
    let mut text_paths: BTreeSet<&str> = syncer.docs.keys().map(String::as_str).collect();
    text_paths.extend(digest.text.keys().map(String::as_str));
    for path in text_paths {
        if !syncer.path_filter.allows_file(path) || syncer.tombs.contains_key(path) {
            continue;
        }
        let caught_up = match syncer.docs.get(path) {
            Some(doc) => {
                let their_vv = digest.text.get(path).map(Vec::as_slice).unwrap_or(&[]);
                !doc.has_ops_since(their_vv)
            }
            None => true,
        };
        if syncer.docs.contains_key(path) && mode.allows_outbound_path(path) && !caught_up {
            all_local_synced = false;
        }
        if mode.allows_inbound_path(path) {
            if let Some(their_vv) = digest.text.get(path) {
                if !their_vv.is_empty() {
                    let missing_ops = match syncer.docs.get(path) {
                        None => true,
                        Some(doc) => their_vv.iter().any(|(a, s)| !doc.knows(a, *s)),
                    };
                    if missing_ops {
                        peer_ahead = true;
                    }
                }
            }
        }
        paths.insert(path.to_string(), PathConfirm::Text { caught_up });
    }

    // Locally tombstoned paths: caught up once the peer no longer advertises them.
    for path in syncer.tombs.keys() {
        if !syncer.path_filter.allows_file(path) {
            continue;
        }
        let peer_still_has = digest.text.contains_key(path)
            || digest.lww.contains_key(path)
            || digest.records.contains_key(path);
        let caught_up = !peer_still_has;
        if mode.allows_outbound_path(path) && !caught_up {
            all_local_synced = false;
        }
        paths.insert(path.clone(), PathConfirm::Deleted { caught_up });
    }

    PeerSyncConfirm {
        peer,
        observed_at_ms: digest.observed_at_ms,
        paths,
        all_local_synced,
        peer_ahead,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wal_confirmation_tracks_watermarks_and_rejects_equivocation() {
        let mut writer = Syncer::new("writer-a");
        let mut sink = Syncer::new("sink-1");
        let mut tracker = SyncConfirmTracker::new();
        let sink_id = [7u8; 32];

        // Writer appends 2 frames (seq 0 and 1).
        let msg = writer.local_wal("metrics/a.wal", &["e0", "e1"]).expect("wal msg");
        let w_id = writer.wal_writer();

        // Before sink receives anything, its empty Hello confirms nothing.
        assert!(tracker.observe_hello(sink_id, &sink.hello(), 1_000));
        let snap0 = tracker.snapshot(&writer, &SyncMode::ReadWrite);
        assert_eq!(snap0.local_wal_confirmed_seq(&sink_id, "metrics/a.wal"), None);
        assert!(!snap0.is_path_synced_to(&sink_id, "metrics/a.wal"));
        assert!(!snap0.is_all_synced_to(&sink_id));

        // Sink receives frames 0..=1 and sends Hello.
        sink.receive(msg);
        assert!(tracker.observe_hello(sink_id, &sink.hello(), 2_000));
        let snap1 = tracker.snapshot(&writer, &SyncMode::ReadWrite);
        assert_eq!(snap1.local_wal_confirmed_seq(&sink_id, "metrics/a.wal"), Some(1));
        assert_eq!(snap1.wal_confirmed_seq(&sink_id, "metrics/a.wal", &w_id), Some(1));
        assert!(snap1.is_path_synced_to(&sink_id, "metrics/a.wal"));
        assert!(snap1.is_all_synced_to(&sink_id));

        // Writer appends frame 2 locally without sending it yet: snapshot immediately shows
        // confirmed=1 (monotonic) while caught_up flips to false!
        let _msg2 = writer.local_wal("metrics/a.wal", &["e2"]).expect("wal msg2");
        let snap2 = tracker.snapshot(&writer, &SyncMode::ReadWrite);
        assert_eq!(snap2.local_wal_confirmed_seq(&sink_id, "metrics/a.wal"), Some(1));
        assert!(snap2.is_local_wal_synced_to_any("metrics/a.wal", 1));
        assert!(!snap2.is_local_wal_synced_to_any("metrics/a.wal", 2));
        assert!(!snap2.is_path_synced_to(&sink_id, "metrics/a.wal"));
        assert!(!snap2.is_all_synced_to(&sink_id));

        // An equivocated peer with same writer+seq=1 but DIFFERENT payload must NOT be confirmed.
        let mut evil = Syncer::new("writer-a");
        let _ = evil.local_wal("metrics/a.wal", &["CORRUPT", "DIFF"]);
        let evil_id = [9u8; 32];
        assert!(tracker.observe_hello(evil_id, &evil.hello(), 3_000));
        let snap3 = tracker.snapshot(&writer, &SyncMode::ReadWrite);
        assert_eq!(snap3.local_wal_confirmed_seq(&evil_id, "metrics/a.wal"), None);
        assert!(!snap3.is_path_synced_to(&evil_id, "metrics/a.wal"));

        // Omitted prefix hash must NOT be confirmed.
        let no_hash_id = [10u8; 32];
        let forged_no_hash = SyncMsg::Hello {
            versions: vec![("metrics/a.wal".into(), vec![(w_id.clone(), 2)])],
            lww_versions: vec![],
        };
        tracker.observe_hello(no_hash_id, &forged_no_hash, 3_500);
        let snap4 = tracker.snapshot(&writer, &SyncMode::ReadWrite);
        assert_eq!(snap4.local_wal_confirmed_seq(&no_hash_id, "metrics/a.wal"), None);
        assert!(!snap4.is_path_synced_to(&no_hash_id, "metrics/a.wal"));

        // Inflated seq > local watermark (with bogus hash) must NOT be confirmed.
        let inflated_id = [11u8; 32];
        let forged_inflated = SyncMsg::Hello {
            versions: vec![(
                "metrics/a.wal".into(),
                vec![(format!("#{w_id}"), 0xdead_beef), (w_id.clone(), 99)],
            )],
            lww_versions: vec![],
        };
        tracker.observe_hello(inflated_id, &forged_inflated, 3_600);
        let snap5 = tracker.snapshot(&writer, &SyncMode::ReadWrite);
        assert_eq!(snap5.local_wal_confirmed_seq(&inflated_id, "metrics/a.wal"), None);
        assert!(!snap5.is_path_synced_to(&inflated_id, "metrics/a.wal"));
    }

    #[test]
    fn cross_category_hello_entries_cannot_spoof_lww_or_record_confirmation() {
        let mut writer = Syncer::new("dev-a");
        let mut tracker = SyncConfirmTracker::new();
        let peer_id = [4u8; 32];

        let _ = writer.local_lww("events/dev-a.jsonl", b"{\"k\":1}\n".to_vec(), 100);
        // Peer puts an LWW path in `Hello.versions` instead of `lww_versions`: must be ignored
        // and must NOT overwrite `PathConfirm::Lww { caught_up: false }` with `Text { caught_up: true }`.
        let confused = SyncMsg::Hello {
            versions: vec![("events/dev-a.jsonl".into(), vec![("dev-a".into(), 1)])],
            lww_versions: vec![],
        };
        tracker.observe_hello(peer_id, &confused, 100);
        let snap = tracker.snapshot(&writer, &SyncMode::ReadWrite);
        assert!(!snap.is_path_synced_to(&peer_id, "events/dev-a.jsonl"));
        assert!(!snap.is_all_synced_to(&peer_id));
    }

    #[test]
    fn lww_events_and_text_confirmation_tracks_exact_progress() {
        let mut writer = Syncer::new("dev-a");
        let mut sink = Syncer::new("sink-1");
        let mut tracker = SyncConfirmTracker::new();
        let sink_id = [3u8; 32];

        let ev1 = writer.local_lww("events/dev-a.jsonl", b"{\"k\":1}\n".to_vec(), 100);
        let md1 = writer.local_text("notes.md", "hello\n").expect("md1");

        tracker.observe_hello(sink_id, &sink.hello(), 100);
        let s0 = tracker.snapshot(&writer, &SyncMode::ReadWrite);
        assert!(!s0.is_path_synced_to(&sink_id, "events/dev-a.jsonl"));
        assert!(!s0.is_path_synced_to(&sink_id, "notes.md"));
        assert!(!s0.is_all_synced_to_any());

        // Deliver only events/dev-a.jsonl.
        sink.receive(ev1);
        tracker.observe_hello(sink_id, &sink.hello(), 200);
        let s1 = tracker.snapshot(&writer, &SyncMode::ReadWrite);
        assert!(s1.is_path_synced_to(&sink_id, "events/dev-a.jsonl"));
        assert_eq!(s1.peer(&sink_id).unwrap().lww_confirmed_version("events/dev-a.jsonl"), Some(100));
        assert!(!s1.is_path_synced_to(&sink_id, "notes.md"));
        assert!(!s1.is_all_synced_to_any());

        // Deliver notes.md -> whole tree now confirmed.
        sink.receive(md1);
        tracker.observe_hello(sink_id, &sink.hello(), 300);
        let s2 = tracker.snapshot(&writer, &SyncMode::ReadWrite);
        assert!(s2.is_path_synced_to(&sink_id, "notes.md"));
        assert!(s2.is_all_synced_to_any());

        // Advance events/dev-a.jsonl locally -> no longer caught up until sink sees v=200.
        let ev2 = writer.local_lww("events/dev-a.jsonl", b"{\"k\":1}\n{\"k\":2}\n".to_vec(), 200);
        let s3 = tracker.snapshot(&writer, &SyncMode::ReadWrite);
        assert!(!s3.is_path_synced_to(&sink_id, "events/dev-a.jsonl"));
        assert_eq!(s3.peer(&sink_id).unwrap().lww_confirmed_version("events/dev-a.jsonl"), Some(100));
        assert!(!s3.is_all_synced_to_any());

        sink.receive(ev2);
        tracker.observe_hello(sink_id, &sink.hello(), 400);
        let s4 = tracker.snapshot(&writer, &SyncMode::ReadWrite);
        assert!(s4.is_path_synced_to(&sink_id, "events/dev-a.jsonl"));
        assert_eq!(s4.peer(&sink_id).unwrap().lww_confirmed_version("events/dev-a.jsonl"), Some(200));
        assert!(s4.is_all_synced_to_any());
    }

    #[test]
    fn relayed_hello_confirms_multi_hop_wal_and_ignores_empty_spoke_hellos() {
        let mut writer = Syncer::new("writer-a");
        let mut sink = Syncer::new("sink-1");
        let empty_spoke = Syncer::new("writer-b");
        let mut tracker = SyncConfirmTracker::new();

        let msg = writer.local_wal("metrics/a/day.wal", &["e0", "e1"]).expect("wal msg");
        sink.receive(msg);

        // Sink's Hello arrives relayed through another peer (unsigned, multi-hop).
        assert!(tracker.observe_relayed_hello(&sink.hello(), 1_000));
        // A subsequent empty relayed Hello from another spoke must NOT erase sink's confirmation.
        assert!(tracker.observe_relayed_hello(&empty_spoke.hello(), 2_000));

        let snap = tracker.snapshot(&writer, &SyncMode::ReadWrite);
        assert_eq!(snap.max_local_wal_confirmed_seq("metrics/a/day.wal"), Some(1));
        assert!(snap.is_path_synced_to_any("metrics/a/day.wal"));
        assert!(snap.is_all_synced_to_any());
        // Direct peer_count remains 0 (no misattribution to a direct peer id).
        assert_eq!(snap.peer_count(), 0);

        // A new local append immediately drops is_path_synced_to_any back to false.
        let _ = writer.local_wal("metrics/a/day.wal", &["e2"]);
        let snap2 = tracker.snapshot(&writer, &SyncMode::ReadWrite);
        assert_eq!(snap2.max_local_wal_confirmed_seq("metrics/a/day.wal"), Some(1));
        assert!(!snap2.is_path_synced_to_any("metrics/a/day.wal"));
    }
}
