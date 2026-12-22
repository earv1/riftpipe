//! Tree sync — the native driver for the shared `riftpipe_core::sync` protocol
//! (the same one the browser speaks over its gossip mesh / WebRTC links). It
//! binds that pure protocol to ANY file tree + a split link: remote edits land
//! on disk, local edits (any editor touching the files) are watched and pushed.
//! Text files (`*.md`) merge as CRDTs, everything else as LWW, and dot-paths
//! never sync — all conflict resolution lives in `riftpipe_core::sync::Syncer`;
//! this module is only I/O. A file-backed app is the showcase consumer (its data
//! directory is just such a tree), not the owner.
//!
//! Transport-blind: takes the `net::{Sink, Source}` halves, so it runs over
//! whatever dialed the link — WebRTC via signaling for browser peers; `main.rs`
//! owns that dialing, [`run_over`] is the common entry. (The gossip-mesh path —
//! `connect --accept` and mesh tickets — drives the same `TreePeer` via
//! [`super::mesh`] instead of a single link.)
//!
//! Shape matches the sibling sessions (`folder::session`, `pipe::session`): the
//! caller owns the state ([`TreePeer`]) and the watcher channel; [`run`] is a
//! single `tokio::select!` loop — no spawned tasks, no shared-state locks.

pub(crate) mod atomic;
mod auth;
#[cfg(feature = "server")]
mod bundle;
pub mod filter;
mod fs_watch;
mod io;
pub(crate) use io::safe_drop_target_path;
mod text_recovery;
mod wire;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use riftpipe_core::security::auth_session::{AuthConfig, AuthSession};
use riftpipe_core::security::identity::DeviceId;
use riftpipe_core::sync::recovery::RebirthCounter;
use riftpipe_core::sync::{
    BlobHash, BlobManifest, HelloCmp, MeshMsg, PathFilter, SyncConfirmSnapshot, SyncConfirmTracker,
    SyncMode, SyncMsg, Syncer,
};

use crate::sync::recovery::TextRecovery;

#[cfg(test)]
use auth::RevokeStop;
use fs_watch::safety_scan_interval;

pub use atomic::{atomic_write, is_riftpipe_temp_name, is_riftpipe_temp_path, sweep_stale_temps, AtomicTempWriter};
pub use auth::{AuthRestore, PendingRequest, StartupAccess, StartupGrant, REQUEST_INBOX_CAP};
#[cfg(feature = "server")]
pub use bundle::{BundleSnapshot, WAKE_DEPOSIT_CAP_PER_CALLER, WAKE_DEPOSIT_CAP_PER_SESSION};
pub use filter::load_path_filter;
pub use fs_watch::{prepare_dir, watch, watch_filtered, watch_target, watch_target_filtered};
#[cfg(any(feature = "http-server", feature = "manifest", feature = "mesh", test))]
pub(crate) use fs_watch::is_change;
#[cfg(feature = "mesh")]
pub(crate) use fs_watch::DELETE_CHECK;
#[cfg(any(feature = "mesh", test))]
pub(crate) use fs_watch::scan_files;
pub(crate) use fs_watch::SYNC_DIR;
#[cfg(feature = "webrtc")]
pub use wire::connect;
pub use wire::{run, run_over};

/// What an apply sends back out — always to the whole swarm. Even a `Hello`'s
/// replies (which only the asker needs) go swarm-wide: iroh-gossip's
/// neighbors-only scope reaches only plumtree's EAGER peers, and plumtree prunes a
/// fresh neighbor to lazy within milliseconds of NeighborUp (a duplicate of any
/// swarm frame that also arrived via a third peer), so in a mesh with a cycle a
/// neighbors-only reply can silently miss the asker. Swarm scope reaches a lazy
/// peer via `IHave` → `Graft`. See `docs/planned/iroh-gossip-upstream.md`.
#[derive(Default)]
pub(crate) struct Outbound {
    /// To the whole swarm — every reply, including a `Hello`'s, a Resync answer,
    /// epoch housekeeping.
    pub(crate) swarm: Vec<MeshMsg>,
    /// `swarm[i]`'s outbound-queue coalescing key (`outqueue::coalesce_key` of the
    /// unwrapped reply), so identical `Lww` replies — several Hellos answered
    /// from the same current state — replace each other while queued. Empty =
    /// all unkeyed.
    pub(super) swarm_keys: Vec<Option<String>>,
    /// Bulk sync replies (`Hello` diff replies, `writes_unheld` full-state) to be
    /// drained through `BulkPacer` -> `Out::push_bulk` when paced mode is enabled.
    pub(crate) bulk: Vec<SyncMsg>,
    /// How an applied Hello compared to our state (anti-entropy).
    pub(crate) hello: Option<HelloCmp>,
    /// Filtered `SyncMsg::Hello` digest observed on receive, for Layer 1 per-peer sync
    /// confirmation when delivered directly from a neighbor.
    pub(crate) hello_msg: Option<SyncMsg>,
    /// Whether an applied Hello was a `SyncMsg::ScopedHello` (`Some(true)`) or plain
    /// `SyncMsg::Hello` (`Some(false)`).
    pub(crate) hello_scoped: Option<bool>,
    /// Verified author of an admitted `SignedSync` (or `Sealed(SignedSync)`).
    pub(crate) author: Option<DeviceId>,
    /// Remote peer's `SyncMsg::StateDigest` observed on receive.
    pub(crate) state_digest: Option<[u8; 32]>,
    /// Remote peer requested a paced full resend via `SyncMsg::ResyncRequest`.
    pub(crate) resync_request: bool,
}

#[cfg_attr(not(feature = "mesh"), allow(dead_code))]
impl Outbound {
    /// Every swarm message with its coalescing key.
    pub(crate) fn keyed_swarm(self) -> impl Iterator<Item = (Option<String>, MeshMsg)> {
        let keys = self.swarm_keys.into_iter().chain(std::iter::repeat(None));
        keys.zip(self.swarm)
    }
}

/// One peer's tree-sync state, owned by the caller (like `Workspace` for
/// folder mode): the protocol `Syncer` plus a content-hash memo.
pub struct TreePeer {
    syncer: Syncer,
    /// Rebirth order belongs to the writer session, not a draft or journal snapshot.
    rebirths: RebirthCounter,
    /// blake3 of the last-known content per rel path — updated on every push
    /// and every remote persist. A push is skipped when the on-disk hash equals
    /// this (covers both the echo of a remote write and a no-op event), and it
    /// is what the fallback poll diffs against. Hashes, not bytes, so it never
    /// holds file copies.
    seen: HashMap<String, [u8; 32]>,
    /// Cached filesystem stat metadata for paths in `seen`, used to skip reading
    /// and re-hashing unchanged files aged past [`STAT_SKIP_MIN_AGE`].
    seen_stat: HashMap<String, SeenFileStat>,
    #[cfg(test)]
    pub(crate) stat_skip_hits: usize,
    /// Paths already reported as parked (resync retries exhausted in the core
    /// `Syncer`), so the stderr breadcrumb fires once per park — and again if a
    /// path recovers and later parks anew.
    parked_reported: HashSet<String>,
    /// Non-text paths whose current state needs to be materialized again.
    failed_writes: HashSet<String>,
    /// Rel paths whose `remove_file` failed (anything but `NotFound`), retried before every later
    /// apply. `seen` and the old record are kept while a path is in here, so the retry doesn't
    /// look like a re-creation.
    failed_removes: HashSet<String>,
    /// Paths found missing on the previous `detect_missing` check (a delete needs two in a row, so
    /// an editor's atomic save — which briefly removes the file — isn't mistaken for a delete).
    missing: HashSet<String>,
    /// Rel paths a watcher event named since the last delete check: the only paths (besides
    /// `missing`) the idle check stats. A directory path here covers everything under it.
    touched: HashSet<String>,
    /// When the last full rescan ran (`seed` counts as one).
    last_full: std::time::Instant,
    /// The watcher lost events (queue overflow, watch error): rescan everything on the next tick.
    rescan_requested: bool,
    /// How often the safety-net full rescan runs.
    safety_scan: Duration,
    /// Counters the idle-cost tests read: per-path `exists()` stats done by delete checks, and
    /// files read by rescans.
    stat_checks: u64,
    scanned_files: u64,
    // --- board auth, trust log, epochs, join-request inbox (unified core session) ---
    auth: AuthSession,
    /// A view-only local edit was held once already (warned).
    #[cfg_attr(not(feature = "mesh"), allow(dead_code))]
    warned_view_only: bool,
    /// Epochs already reported as "dropped content (no key)", so the breadcrumb
    /// fires once per epoch.
    no_key_reported: HashSet<u64>,
    /// An open peer received sealed content once already (warned to rejoin restricted).
    warned_restricted: bool,
    /// A local edit was held back because we hold no epoch key yet (warned once).
    #[cfg_attr(not(feature = "mesh"), allow(dead_code))]
    warned_keyless: bool,
    /// Epochs already reported as "not the current sealable epoch — writes held".
    #[cfg_attr(not(feature = "mesh"), allow(dead_code))]
    stale_epoch_reported: HashSet<u64>,
    /// The request list hit [`REQUEST_INBOX_CAP`] once already (warned).
    warned_inbox_full: bool,
    /// A join request with a non-canonical name was dropped once already (warned).
    warned_bad_name: bool,
    /// (trust entries, epoch announces) counts last persisted to auth.state — skip unchanged saves.
    auth_saved: (usize, usize),
    /// The last auth.state save failed (reported once; retried on every `save_auth`).
    auth_save_failing: bool,
    /// Host only: every auth.state save also raises the high-water mark in
    /// `<dir>/.riftpipe-host` (see [`track_auth_mark`](Self::track_auth_mark)).
    auth_mark: bool,
    /// Image paths whose file on disk is currently not a decodable PNG (an APNG, an oversize
    /// image, a renamed JPEG, …): not synced, and merged images are NOT written over them
    /// until a decodable version is saved again. Warned once per transition.
    undecodable: HashSet<String>,
    /// Mesh directory lock, taken before startup trust actions or touching the managed tree.
    mesh_lock: Option<std::fs::File>,
    /// No live trust actions or wire output while a prepared revoke or its commit is uncertain.
    recovery_auth_blocked: bool,
    // Trust is append-only and normal auth ingress is held during revoke recovery.
    // A failed recovery may already have refreshed live trust, but it owes these sends.
    #[cfg_attr(not(feature = "mesh"), allow(dead_code))]
    revoke_publication: Option<(usize, bool)>,
    #[cfg(test)]
    revoke_stop: Option<RevokeStop>,
    /// The board's compensator lock (`<records>/late.lock`, flock), held for the process's life.
    late_lock: Option<std::fs::File>,
    text: TextRecovery,
    /// Local outbound publication policy (`ReadWrite` by default; `Sink` filters outbound writes).
    mode: SyncMode,
    /// Per-peer `Hello` digest tracker for Layer 1 sync confirmation.
    confirm: SyncConfirmTracker,
    /// Per-`.wal` incremental on-disk state for safe append-in-place writes.
    wal_state: HashMap<String, WalFileState>,
    /// Optional content/state layout separating `content_root` from `state_dir`.
    /// `None` preserves the legacy in-tree layout (`state_dir == dir`, `ContentTarget::Dir`).
    layout: Option<crate::sync::layout::StateLayout>,
    /// Symmetric path ignore/include/exclude filter (defaults to [`PathFilter::allow_all`]).
    path_filter: PathFilter,
    /// Optional virtual outbound prefix for `Role::Drop` peers (overrides `auth.my_drop_prefix()`).
    drop_outbound_prefix: Option<String>,
    /// Pending blob paths admitted via `Role::Drop` (`apply_drop_and_persist`), which must
    /// never overwrite an existing file on disk during finalization.
    drop_pending_blobs: HashSet<String>,
}

/// Minimum age a file's mtime must have before [`TreePeer::local_changes_for_rel`]
/// trusts matching stat metadata to skip reading and hashing the file.
/// Prevents missing rapid same-second edits on coarse-granularity filesystems.
pub(super) const STAT_SKIP_MIN_AGE: Duration = Duration::from_secs(2);

/// Cached filesystem metadata for a path in [`TreePeer::seen`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SeenFileStat {
    pub(super) len: u64,
    pub(super) mtime: std::time::SystemTime,
    #[cfg(unix)]
    pub(super) dev: u64,
    #[cfg(unix)]
    pub(super) ino: u64,
}

impl SeenFileStat {
    pub(super) fn from_meta(meta: &std::fs::Metadata) -> Option<Self> {
        let mtime = meta.modified().ok()?;
        #[cfg(unix)]
        let (dev, ino) = (
            std::os::unix::fs::MetadataExt::dev(meta),
            std::os::unix::fs::MetadataExt::ino(meta),
        );
        Some(Self {
            len: meta.len(),
            mtime,
            #[cfg(unix)]
            dev,
            #[cfg(unix)]
            ino,
        })
    }

    pub(super) fn can_skip(&self, cur: &Self, now: std::time::SystemTime) -> bool {
        self == cur
            && now
                .duration_since(cur.mtime)
                .is_ok_and(|age| age >= STAT_SKIP_MIN_AGE)
    }
}

/// Incremental on-disk state for a synced `.wal` file.
///
/// Tracks an incremental `blake3::Hasher` plus file metadata (`len`, `mtime`,
/// and unix `ino`) so pure tail appends can write directly to the open file
/// descriptor and compute the new full-file hash in O(delta) without re-reading
/// or rewriting the entire `.wal`.
#[derive(Clone)]
pub(crate) struct WalFileState {
    pub(super) hasher: blake3::Hasher,
    pub(super) len: u64,
    pub(super) mtime: Option<std::time::SystemTime>,
    #[cfg(unix)]
    pub(super) ino: Option<u64>,
}

impl WalFileState {
    pub(crate) fn from_bytes(bytes: &[u8], meta: Option<&std::fs::Metadata>) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(bytes);
        #[cfg(unix)]
        let ino = meta.map(std::os::unix::fs::MetadataExt::ino);
        Self {
            hasher,
            len: bytes.len() as u64,
            mtime: meta.and_then(|m| m.modified().ok()),
            #[cfg(unix)]
            ino,
        }
    }

    pub(crate) fn hash(&self) -> [u8; 32] {
        *self.hasher.finalize().as_bytes()
    }
}

impl TreePeer {
    pub fn new() -> Self {
        TreePeer {
            syncer: Syncer::new(format!("n{:016x}", rand::random::<u64>())),
            rebirths: RebirthCounter::default(),
            seen: HashMap::new(),
            seen_stat: HashMap::new(),
            #[cfg(test)]
            stat_skip_hits: 0,
            parked_reported: HashSet::new(),
            failed_writes: HashSet::new(),
            failed_removes: HashSet::new(),
            missing: HashSet::new(),
            touched: HashSet::new(),
            last_full: std::time::Instant::now(),
            rescan_requested: false,
            safety_scan: safety_scan_interval(),
            stat_checks: 0,
            scanned_files: 0,
            auth: AuthSession::new(AuthConfig::native()),
            warned_view_only: false,
            no_key_reported: HashSet::new(),
            warned_restricted: false,
            warned_keyless: false,
            stale_epoch_reported: HashSet::new(),
            warned_inbox_full: false,
            warned_bad_name: false,
            auth_saved: (0, 0),
            auth_save_failing: false,
            auth_mark: false,
            undecodable: HashSet::new(),
            mesh_lock: None,
            recovery_auth_blocked: false,
            revoke_publication: None,
            #[cfg(test)]
            revoke_stop: None,
            late_lock: None,
            text: TextRecovery::default(),
            mode: SyncMode::ReadWrite,
            confirm: SyncConfirmTracker::new(),
            wal_state: HashMap::new(),
            layout: None,
            path_filter: PathFilter::allow_all(),
            drop_outbound_prefix: None,
            drop_pending_blobs: HashSet::new(),
        }
    }
    /// Record or clear cached stat metadata for a path in `seen`.
    pub(super) fn set_seen_stat(&mut self, rel: &str, meta: Option<&std::fs::Metadata>) {
        if let Some(stat) = meta.and_then(SeenFileStat::from_meta) {
            self.seen_stat.insert(rel.to_string(), stat);
        } else {
            self.seen_stat.remove(rel);
        }
    }


    /// Allow dev/loopback server URLs in `TrustEntry::Server` (for hermetic tests).
    pub fn set_allow_dev_urls(&mut self, allow: bool) {
        self.auth.set_allow_dev_urls(allow);
    }

    /// Configure this peer's outbound sync mode (`ReadWrite` or `Sink`).
    pub fn set_sync_mode(&mut self, mode: SyncMode) {
        self.mode = mode;
        self.syncer.set_defer_conflicts(self.defer_conflicts_for(None));
    }

    /// Configure an explicit outbound prefix mount for `Role::Drop` peers.
    pub fn set_drop_outbound_prefix(&mut self, prefix: Option<String>) {
        self.drop_outbound_prefix = prefix;
    }

    /// Whether root-origin `.md` conflicts should yield to the remote peer.
    /// View-only devices always defer; sink peers defer for any path not permitted outbound.
    pub(super) fn defer_conflicts_for(&self, path: Option<&str>) -> bool {
        self.view_only()
            || match path {
                Some(p) => !self.mode.allows_outbound_path(p),
                None => !self.mode.has_outbound(),
            }
    }
    /// Current outbound sync mode.
    pub fn sync_mode(&self) -> &SyncMode {
        &self.mode
    }

    /// This peer's WAL writer id (used in `.wal` frame headers and [`SyncConfirmSnapshot`] queries).
    pub fn wal_writer(&self) -> String {
        self.syncer.wal_writer()
    }

    /// Highest contiguous 0-indexed `.wal` frame seq currently held locally under this peer's
    /// own WAL writer id.
    pub fn local_wal_watermark(&self, path: &str) -> Option<u64> {
        self.syncer.local_wal_watermark(path)
    }

    /// Record a direct (or cryptographically signed) `SyncMsg::Hello` from `peer` at `now_ms`
    /// for Layer 1 sync confirmation.
    pub fn observe_direct_hello(&mut self, peer: [u8; 32], msg: &SyncMsg, now_ms: u64) -> bool {
        self.confirm.observe_hello(peer, msg, now_ms)
    }

    /// Record an unsigned admitted `SyncMsg::Hello` that arrived relayed through another peer
    /// (multi-hop plumtree meshes).
    pub fn observe_relayed_hello(&mut self, msg: &SyncMsg, now_ms: u64) -> bool {
        self.confirm.observe_relayed_hello(msg, now_ms)
    }

    /// Project all observed direct-peer `Hello` digests against this peer's current local state.
    pub fn confirm_snapshot(&self) -> SyncConfirmSnapshot {
        self.confirm.snapshot(&self.syncer, &self.mode)
    }

    /// Monotonic counter bumped on every `Syncer` state mutation (for wake settle quiet detection).
    pub fn syncer_generation(&self) -> u64 {
        self.syncer.generation()
    }

    /// Shared core auth state machine (for `riftpipe_core::sync::session` catch-up helpers).
    #[cfg_attr(not(feature = "mesh"), allow(dead_code))]
    pub(crate) fn auth_session(&self) -> &AuthSession {
        &self.auth
    }

    /// Shared core tree syncer (for `riftpipe_core::sync::session` catch-up helpers).
    #[cfg_attr(not(feature = "mesh"), allow(dead_code))]
    pub(crate) fn syncer(&self) -> &Syncer {
        &self.syncer
    }

    /// Whether `path` is currently held back from publication by text recovery.
    #[cfg_attr(not(feature = "mesh"), allow(dead_code))]
    pub(crate) fn blocks_path(&self, path: &str) -> bool {
        self.text.blocks(path)
    }
    /// Configure an explicit [`StateLayout`] separating synced content from machine-local state.
    pub fn set_layout(&mut self, layout: crate::sync::layout::StateLayout) {
        self.layout = Some(layout);
    }

    /// Configured [`StateLayout`], if any (`None` = legacy in-tree directory layout).
    pub fn layout(&self) -> Option<&crate::sync::layout::StateLayout> {
        self.layout.as_ref()
    }

    /// Machine-local state directory (`layout.state_dir()`, falling back to `fallback_dir`).
    pub(crate) fn state_dir<'a>(&'a self, fallback_dir: &'a Path) -> &'a Path {
        self.layout.as_ref().map(|l| l.state_dir()).unwrap_or(fallback_dir)
    }

    /// Configured [`ContentTarget`], if any.
    pub fn content_target(&self) -> Option<&crate::sync::layout::ContentTarget> {
        self.layout.as_ref().map(|l| l.target())
    }

    /// Configure a symmetric [`PathFilter`] applied to scanning, watching, local edits, and
    /// inbound messages.
    pub fn set_path_filter(&mut self, filter: PathFilter) {
        self.syncer.set_path_filter(filter.clone());
        self.path_filter = filter;
    }

    /// Current [`PathFilter`].
    pub fn path_filter(&self) -> &PathFilter {
        &self.path_filter
    }

    /// Byte threshold above which local LWW files switch to `BlobManifest` + `BLOB_ALPN`.
    pub fn large_file_threshold(&self) -> u64 {
        self.syncer.large_file_threshold()
    }

    /// Override the large-file threshold (useful in tests or custom deployments).
    pub fn set_large_file_threshold(&mut self, bytes: u64) {
        self.syncer.set_large_file_threshold(bytes);
    }

    /// Number of pending inbound blob downloads awaiting out-of-band chunk transfer.
    pub fn pending_blob_count(&self) -> usize {
        self.syncer.pending_blob_count()
    }

    /// Pending inbound blob manifests indexed by relative path.
    pub fn pending_blobs(&self) -> &BTreeMap<String, (u64, BlobManifest)> {
        self.syncer.pending_blobs()
    }

    /// Drain newly queued/updated pending blob manifests for the native fetcher.
    pub fn drain_new_blob_requests(&mut self) -> Vec<(String, u64, BlobManifest)> {
        self.syncer.drain_new_blob_requests()
    }

    /// All currently active materialized large-file manifests indexed by relative path.
    pub fn active_blob_manifests(&self) -> &BTreeMap<String, (u64, BlobManifest)> {
        self.syncer.blob_manifests()
    }

    /// Whether `(rel, version, file_hash)` is still the active pending blob download
    /// (not superseded by a newer manifest, LWW write, or tombstone).
    pub fn is_blob_pending(&self, rel: &str, version: u64, file_hash: &BlobHash) -> bool {
        self.syncer.is_blob_pending(rel, version, file_hash)
    }

    /// Whether `rel` is a pending blob admitted from a `Role::Drop` peer (create-only on disk).
    pub(crate) fn is_drop_pending_blob(&self, rel: &str) -> bool {
        self.drop_pending_blobs.contains(rel)
    }

    /// Discard a pending drop-originated blob (e.g. when the target path already exists on disk).
    pub(crate) fn discard_drop_pending_blob(&mut self, rel: &str) {
        self.drop_pending_blobs.remove(rel);
        self.syncer.remove_pending_blob(rel);
    }

    /// Finalize a pending blob AFTER its chunks + full-file BLAKE3 have been verified and
    /// atomically renamed into place at `dir.join(rel)`.
    pub fn complete_blob_materialization(
        &mut self,
        dir: &Path,
        rel: &str,
        version: u64,
        manifest: BlobManifest,
    ) -> bool {
        if !self.syncer.complete_blob_materialization(rel, version, manifest.clone()) {
            return false;
        }
        self.drop_pending_blobs.remove(rel);
        self.failed_writes.remove(rel);
        self.failed_removes.remove(rel);
        self.seen.insert(rel.to_string(), manifest.file_hash);
        let meta = std::fs::metadata(dir.join(rel)).ok();
        let valid_meta = meta.as_ref().filter(|m| m.len() == manifest.total_len);
        self.set_seen_stat(rel, valid_meta);
        self.save_record(dir, rel);
        println!("SYNCED:{rel}");
        true
    }

    /// Whether relative wire path `rel` is allowed by both the configured [`ContentTarget`]
    /// and the symmetric [`PathFilter`].
    pub fn allows_path(&self, rel: &str) -> bool {
        self.allows_target_rel(rel) && self.path_filter.allows_file(rel)
    }

    /// Convert `full` under `dir` into a normalized relative path, applying temp-file and
    /// dotfile visibility rules from `self.path_filter`.
    pub(super) fn rel_of(&self, full: &Path, dir: &Path) -> Option<String> {
        fs_watch::rel_of_filtered(full, dir, &self.path_filter)
    }

    /// Whether relative wire path `rel` is allowed by the configured [`ContentTarget`]
    /// (`true` when no layout is configured or for `ContentTarget::Dir`).
    pub(super) fn allows_target_rel(&self, rel: &str) -> bool {
        if atomic::is_riftpipe_temp_path(Path::new(rel)) {
            return false;
        }
        self.layout.as_ref().is_none_or(|l| l.target().allows_rel(rel))
    }

    /// Whether this peer is scoped to a single file (`ContentTarget::File`).
    pub(super) fn is_single_file_target(&self) -> bool {
        matches!(self.content_target(), Some(crate::sync::layout::ContentTarget::File(_)))
    }

    /// Where this tree's durable records live under `state_dir(dir)`.
    pub(super) fn records_dir(&self, dir: &Path) -> PathBuf {
        let base = self.state_dir(dir);
        match self.auth.topic() {
            Some(t) => base.join(SYNC_DIR).join(t.iter().map(|b| format!("{b:02x}")).collect::<String>()),
            None => base.join(SYNC_DIR),
        }
    }

    /// The syncer's change counter — the mesh driver feeds it to `AntiEntropy::poll`.
    #[cfg_attr(not(feature = "mesh"), allow(dead_code))]
    pub(crate) fn generation(&self) -> u64 {
        self.syncer.generation().wrapping_add(self.text.releases)
    }

    /// Make the next [`periodic`](Self::periodic) a full rescan.
    pub(crate) fn request_rescan(&mut self) {
        self.rescan_requested = true;
    }

    /// Per-file stats done by delete checks so far.
    #[cfg(test)]
    pub(crate) fn stat_checks(&self) -> u64 {
        self.stat_checks
    }

    /// Files read by rescans (full, or of a directory the watcher named) so far.
    #[cfg(test)]
    pub(crate) fn scanned_files(&self) -> u64 {
        self.scanned_files
    }
}

impl Default for TreePeer {
    fn default() -> Self {
        Self::new()
    }
}
