mod apply;
mod hello;
mod restore;
mod tombstone;

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::file_types::binary::image::TileImage;
use crate::file_types::record::{self, Fields};
use crate::file_types::text::EgWalkerText;
use crate::sync::recovery::{self, LateCut, PathCut};

use super::blob::{BlobHash, BlobManifest, DEFAULT_LARGE_FILE_THRESHOLD};
use super::filter::PathFilter;
use super::paths::{deletable_path, is_image_path, is_record_path, is_text_path, is_wal_path};
use super::tombstone::{PastTomb, Tomb};
use super::wal_wire::WAL_MAX_FRAMES_PER_MSG;
use super::wire::{Origin, SyncMsg, Vv};

/// While awaiting a resync, re-ask only after this many further failed merges:
/// the first failure is usually just the tail of the gapped-delta stream that
/// triggered the request; a second means the full state itself didn't land.
pub(in crate::sync) const RESYNC_FAILURES_PER_RETRY: u8 = 2;
/// Total full-resync requests per path (1 initial + 2 retries) before parking.
pub(in crate::sync) const MAX_RESYNC_REQUESTS: u8 = 3;

/// Progress of one path's full-resync recovery (see [`Syncer::resync`]).
#[derive(Clone, Copy)]
pub(in crate::sync) struct ResyncState {
    /// Resync requests sent so far for this path.
    pub(in crate::sync) requests: u8,
    /// Failed merges since the most recent request.
    pub(super) failures: u8,
}

pub(super) struct DraftResync {
    pub(super) pending: Option<ResyncState>,
    pub(super) parked: bool,
}


/// A file-level effect of [`Syncer::receive`] for the driver to apply on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Write { path: String, bytes: Vec<u8> },
    /// Pure tail append to an existing canonical `.wal` file.
    /// Callers that support in-place append verify on-disk state and append `bytes`;
    /// otherwise call [`Syncer::wal_canonical_bytes`] to materialize the full file.
    WalAppend { path: String, bytes: Vec<u8> },
    Remove { path: String },
}

impl Change {
    pub fn path(&self) -> &str {
        match self {
            Self::Write { path, .. } | Self::WalAppend { path, .. } | Self::Remove { path } => path,
        }
    }
}

/// What `receive` produced. Drivers apply `change` (write / delete the file), THEN rewrite `save`'s
/// durable record from `durable(save)` — or delete that record when `durable` is `None`.
pub type HeadWalEntry = (String, u64, u32);

/// Canonical, deterministically sorted snapshot of a [`Syncer`]'s replicated state
/// for computing the public head object's `state_digest`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct HeadStateInput {
    pub docs: Vec<(String, Origin, Vv)>,
    pub wals: Vec<(String, Vec<HeadWalEntry>)>,
    pub lww: Vec<(String, u64, [u8; 32])>,
    pub records: Vec<(String, u64)>,
    pub images: Vec<(String, Vec<u8>)>,
    pub tombs: Vec<(String, Vec<u64>, u64)>,
}

#[derive(Default)]
pub struct Applied {
    pub change: Option<Change>,
    pub replies: Vec<SyncMsg>,
    pub save: Option<String>,
}

/// What [`Syncer::wal_observe`] made of a `.wal` file's text.
pub struct WalObserved {
    /// The frames new to us (raw lines just framed, or frames copied in) — send it.
    pub msg: Option<SyncMsg>,
    /// The file as it should read: every frame in agreed order, then the unterminated tail.
    pub text: String,
    /// `text` differs from what was observed — the driver rewrites the file.
    pub rewrite: bool,
    /// Raw lines dropped as invalid payloads (over `WAL_MAX_PAYLOAD` bytes).
    pub rejected: usize,
    /// Malformed `@` lines dropped (e.g. an unescaped `echo '@mention' >> log.wal`).
    pub junk: usize,
}

/// Per-file sync state for one peer. Author under a **unique** `agent` (a shared
/// agent id would corrupt the CRDT).
/// `.wal` paths: drivers route them to `local_wal` / `wal_observe`, never `local_text` /
/// `local_lww`.
pub struct Syncer {
    pub(in crate::sync) agent: String,
    pub(in crate::sync) docs: HashMap<String, EgWalkerText>,
    /// Our best knowledge of what the peer already has, per text path — so we send
    /// only deltas. Advanced optimistically on send and from the peer's reported vv.
    pub(in crate::sync) peer_vv: HashMap<String, Vv>,
    /// Paths mid-resync: we've asked the peer for a full resync and count failed
    /// merges since, so a stream of un-appliable deltas can't storm — and a full
    /// state that itself fails to merge (corrupt transport) gets a bounded number
    /// of re-requests instead of looping forever. Cleared on the first success.
    pub(in crate::sync) resync: HashMap<String, ResyncState>,
    /// Paths that exhausted the resync retry budget — parked (quiet) until some
    /// merge for them succeeds. Core does no I/O, so the breadcrumb is exposed
    /// via [`Syncer::parked_paths`] for an I/O-owning driver to report.
    pub(in crate::sync) parked: HashSet<String>,
    /// Per structural path: the LWW `(version, bytes)` — bytes cached so a new mesh
    /// neighbor can be caught up with them (`full_state`).
    pub(in crate::sync) lww: HashMap<String, (u64, Vec<u8>)>,
    /// Bumped whenever held state actually changes — drivers feed it to
    /// `AntiEntropy::poll`.
    pub(in crate::sync) generation: u64,
    /// Per re-created path: the deletion ids it overrules (a `Delete` naming any is answered with
    /// `Restore` + full state instead of being applied).
    pub(in crate::sync) superseded: HashMap<String, Vec<u64>>,
    /// Per deleted path: its tombstone (and, for text, the deleted doc).
    pub(in crate::sync) tombs: HashMap<String, Tomb>,
    /// Local re-creations so far — each re-created text doc is authored under
    /// `"{agent}~{rebirths}"` so its op ids can't collide with the deleted doc's.
    pub(in crate::sync) rebirths: u64,
    /// Per path: the TEXT tombstones it was re-created after, newest last (capped). The latest
    /// tombstone describes the latest doc only, so a peer that was away since an EARLIER round and
    /// still holds that round's (different) doc can't be judged by it; a copy one of these covers
    /// is answered with that round's own `Delete`, which the holder can judge. Kept across later
    /// deletes and re-creations.
    pub(in crate::sync) past: HashMap<String, Vec<PastTomb>>,
    /// Per `.wal` path: its frames.
    pub(in crate::sync) wals: HashMap<String, crate::file_types::wal::Replica>,
    /// A view-only peer (it can't send its own docs) always adopts the remote doc on an
    /// origin conflict, so a doc it seeded locally can't win here and never reach anyone.
    pub(in crate::sync) defer_conflicts: bool,
    /// Per image path ([`is_image_path`]): its tile image, synced on the strategy channel.
    pub(in crate::sync) images: HashMap<String, TileImage>,
    /// Image adverts already answered — `(path, digest of what was advertised)` — so the many
    /// identical answers a swarm-wide `Hello` draws (one per holder) cost one reply here, not
    /// one each. Cleared on every received `Hello` and on every image change.
    pub(in crate::sync) image_answered: HashSet<(String, [u8; 16])>,
    /// Per record path ([`is_record_path`]): its per-field LWW state.
    pub(in crate::sync) records: HashMap<String, Fields>,
    /// Cumulative distinct file paths included in replies to incoming `Hello`/`ScopedHello`.
    pub(in crate::sync) hello_diff_files_total: u64,
    /// Cumulative encoded payload bytes of replies to incoming `Hello`/`ScopedHello`.
    pub(in crate::sync) hello_diff_bytes_total: u64,
    /// Symmetric path filter applied to inbound messages, `Hello` diffs, and outbound adverts.
    pub(in crate::sync) path_filter: PathFilter,
    /// Materialized local large-file manifests indexed by rel path: `(version, BlobManifest)`.
    /// Disjoint from `lww` (small LWW files keep bytes in `lww`; large LWW files keep only their
    /// manifest here so RAM stays O(1) per file).
    pub(in crate::sync) blob_manifests: BTreeMap<String, (u64, BlobManifest)>,
    /// Inbound manifests advertised by peers whose chunks are still downloading (NOT yet materialized).
    /// Does NOT advance `lww` or `blob_manifests` until `complete_blob_materialization` runs.
    pub(in crate::sync) pending_blobs: BTreeMap<String, (u64, BlobManifest)>,
    /// Newly queued or updated pending blob paths waiting to be drained by the native driver.
    pub(in crate::sync) new_pending_blobs: Vec<String>,
    /// Byte threshold above which local LWW files switch to `BlobManifest` + `BLOB_ALPN`.
    pub(in crate::sync) large_file_threshold: u64,
}

/// What [`Syncer::local_image_outcome`] did with a local `.png` snapshot.
#[derive(Default)]
pub struct LocalImage {
    /// The changed tiles to send, in patches of about [`crate::file_types::binary::image::PATCH_BUDGET`] each.
    pub msgs: Vec<SyncMsg>,
    /// The bytes aren't a decodable PNG within the caps: nothing was synced.
    pub undecodable: bool,
    /// The snapshot still carried tiles a peer's merge had already replaced (a stale copy):
    /// those weren't taken as edits, and the driver should write these merged bytes back over
    /// the file.
    pub write_back: Option<Vec<u8>>,
}


impl Syncer {
    pub fn new(agent: impl Into<String>) -> Self {
        Syncer {
            agent: agent.into(),
            docs: HashMap::new(),
            peer_vv: HashMap::new(),
            resync: HashMap::new(),
            parked: HashSet::new(),
            lww: HashMap::new(),
            generation: 0,
            superseded: HashMap::new(),
            tombs: HashMap::new(),
            rebirths: 0,
            past: HashMap::new(),
            wals: HashMap::new(),
            defer_conflicts: false,
            images: HashMap::new(),
            image_answered: HashSet::new(),
            records: HashMap::new(),
            hello_diff_files_total: 0,
            hello_diff_bytes_total: 0,
            path_filter: PathFilter::allow_all(),
            blob_manifests: BTreeMap::new(),
            pending_blobs: BTreeMap::new(),
            new_pending_blobs: Vec::new(),
            large_file_threshold: DEFAULT_LARGE_FILE_THRESHOLD,
        }
    }

    /// Configure this syncer's symmetric [`PathFilter`].
    pub fn set_path_filter(&mut self, filter: PathFilter) {
        self.path_filter = filter;
    }

    /// Current [`PathFilter`] applied to inbound messages and `Hello` comparisons.
    pub fn path_filter(&self) -> &PathFilter {
        &self.path_filter
    }

    /// Byte threshold above which local LWW files switch to `BlobManifest` + `BLOB_ALPN`.
    pub fn large_file_threshold(&self) -> u64 {
        self.large_file_threshold
    }

    /// Override the large-file threshold (useful in tests or custom deployments).
    pub fn set_large_file_threshold(&mut self, bytes: u64) {
        self.large_file_threshold = bytes;
    }

    /// Current LWW version of `path` (from either inline `lww` or materialized `blob_manifests`).
    /// Does NOT include `pending_blobs`, so convergence remains gated until materialization.
    pub(in crate::sync) fn lww_version_of(&self, path: &str) -> Option<u64> {
        self.lww
            .get(path)
            .map(|(v, _)| *v)
            .or_else(|| self.blob_manifests.get(path).map(|(v, _)| *v))
    }

    /// Current LWW BLAKE3 hash of `path` (from either inline `lww` or materialized `blob_manifests`).
    pub(in crate::sync) fn lww_hash_of(&self, path: &str) -> Option<BlobHash> {
        self.lww
            .get(path)
            .map(|(_, b)| *blake3::hash(b).as_bytes())
            .or_else(|| self.blob_manifests.get(path).map(|(_, m)| m.file_hash))
    }

    /// Record a local large-file LWW write from a streaming-computed [`BlobManifest`].
    /// No-op (`None`) if the manifest is invalid, the path is not an LWW path, or the current
    /// materialized content already has the same `file_hash`.
    pub fn record_local_blob(&mut self, path: &str, manifest: BlobManifest, now: u64) -> Option<SyncMsg> {
        if manifest.validate().is_err()
            || !deletable_path(path)
            || is_text_path(path)
            || is_wal_path(path)
            || is_record_path(path)
            || is_image_path(path)
        {
            return None;
        }
        if !self.tombs.contains_key(path)
            && self.blob_manifests.get(path).is_some_and(|(_, m)| m.file_hash == manifest.file_hash)
        {
            return None;
        }
        let floor = self.untomb(path).map(|t| t.t.version.saturating_add(1)).unwrap_or(0);
        let cur_ver = self.lww_version_of(path).unwrap_or(0);
        let version = now.max(cur_ver.saturating_add(1)).max(floor);
        self.lww.remove(path);
        self.pending_blobs.remove(path);
        self.blob_manifests.insert(path.to_string(), (version, manifest.clone()));
        self.generation += 1;
        Some(SyncMsg::BlobManifest { path: path.to_string(), version, manifest })
    }

    /// Register an inbound [`BlobManifest`] advertised by a peer.
    ///
    /// Returns `true` when the manifest was queued in `pending_blobs` for out-of-band chunk
    /// fetching (without advancing `lww`/`blob_manifests` yet), or `false` when it was rejected,
    /// superseded, or already satisfied locally (same `file_hash` already materialized — in which
    /// case `blob_manifests` advances immediately with zero network transfer).
    pub fn register_inbound_blob_manifest(
        &mut self,
        path: String,
        version: u64,
        manifest: BlobManifest,
    ) -> bool {
        if manifest.validate().is_err()
            || !deletable_path(&path)
            || is_text_path(&path)
            || is_wal_path(&path)
            || is_record_path(&path)
            || is_image_path(&path)
            || !self.path_filter.allows_file(&path)
        {
            return false;
        }
        let cur_ver = self.lww_version_of(&path).unwrap_or(0);
        let cur_hash = self.lww_hash_of(&path);
        let wins = version > cur_ver
            || (version == cur_ver && cur_hash.is_some_and(|h| manifest.file_hash > h));
        if !wins {
            return false;
        }
        // Same content already materialized on disk (e.g., identical file created on both peers):
        // advance version/manifest immediately without any network transfer.
        if cur_hash == Some(manifest.file_hash) && !self.tombs.contains_key(&path) {
            self.lww.remove(&path);
            self.pending_blobs.remove(&path);
            self.blob_manifests.insert(path, (version, manifest));
            self.generation += 1;
            return false;
        }
        if let Some((pv, pm)) = self.pending_blobs.get(&path) {
            if *pv > version || (*pv == version && pm.file_hash >= manifest.file_hash) {
                return false;
            }
        }
        self.pending_blobs.insert(path.clone(), (version, manifest));
        if !self.new_pending_blobs.contains(&path) {
            self.new_pending_blobs.push(path);
        }
        true
    }

    /// Mark a pending blob as materialized AFTER all chunks and the full `file_hash` have been
    /// verified and atomically renamed into place on disk.
    ///
    /// Returns `false` if the pending entry was superseded or deleted while downloading.
    pub fn complete_blob_materialization(
        &mut self,
        path: &str,
        version: u64,
        manifest: BlobManifest,
    ) -> bool {
        let matches_pending = self
            .pending_blobs
            .get(path)
            .is_some_and(|(pv, pm)| *pv == version && pm.file_hash == manifest.file_hash);
        if !matches_pending {
            return false;
        }
        if let Some(tomb) = self.tombs.get(path) {
            if version <= tomb.t.version {
                self.pending_blobs.remove(path);
                return false;
            }
            self.untomb(path);
        }
        self.pending_blobs.remove(path);
        self.lww.remove(path);
        self.blob_manifests.insert(path.to_string(), (version, manifest));
        self.generation += 1;
        true
    }
    /// Remove a pending blob entry without materializing it (e.g. when a drop-only
    /// write refuses to overwrite an existing file on disk).
    pub fn remove_pending_blob(&mut self, path: &str) {
        self.pending_blobs.remove(path);
        self.new_pending_blobs.retain(|p| p != path);
    }

    /// Whether `(path, version, file_hash)` is still the active pending blob download
    /// and has not been superseded by a newer manifest, LWW write, or tombstone.
    pub fn is_blob_pending(&self, path: &str, version: u64, file_hash: &BlobHash) -> bool {
        let matches = self
            .pending_blobs
            .get(path)
            .is_some_and(|(pv, pm)| *pv == version && pm.file_hash == *file_hash);
        if !matches {
            return false;
        }
        if let Some(tomb) = self.tombs.get(path) {
            if version <= tomb.t.version {
                return false;
            }
        }
        true
    }

    /// Pending inbound blob manifests awaiting out-of-band chunk download.
    pub fn pending_blobs(&self) -> &BTreeMap<String, (u64, BlobManifest)> {
        &self.pending_blobs
    }

    /// Number of pending inbound blob downloads.
    pub fn pending_blob_count(&self) -> usize {
        self.pending_blobs.len()
    }

    /// Drain newly queued/updated pending blob requests for the native fetcher.
    pub fn drain_new_blob_requests(&mut self) -> Vec<(String, u64, BlobManifest)> {
        let paths = std::mem::take(&mut self.new_pending_blobs);
        paths
            .into_iter()
            .filter_map(|p| self.pending_blobs.get(&p).map(|(v, m)| (p, *v, m.clone())))
            .collect()
    }

    /// All currently active materialized large-file manifests indexed by relative path.
    pub fn blob_manifests(&self) -> &BTreeMap<String, (u64, BlobManifest)> {
        &self.blob_manifests
    }

    /// Look up an active materialized large-file manifest by its full-file BLAKE3 hash.
    /// Used by `BlobRouter` to enforce live-manifest authorization.
    pub fn active_blob_manifest_by_hash(&self, hash: &BlobHash) -> Option<(&str, &BlobManifest)> {
        self.blob_manifests
            .iter()
            .find_map(|(path, (_, m))| (m.file_hash == *hash).then_some((path.as_str(), m)))
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Cumulative distinct file paths included in replies to incoming `Hello`/`ScopedHello`.
    pub fn hello_diff_files_total(&self) -> u64 {
        self.hello_diff_files_total
    }

    /// Cumulative encoded payload bytes of replies to incoming `Hello`/`ScopedHello`.
    pub fn hello_diff_bytes_total(&self) -> u64 {
        self.hello_diff_bytes_total
    }

    /// Author future docs under `agent` (drivers: `provenance::device_agent`). Call before any doc
    /// exists (before seeding/restoring); docs already held keep authoring under their own agent.
    pub fn set_agent(&mut self, agent: impl Into<String>) {
        self.agent = agent.into();
    }
    pub fn agent(&self) -> &str {
        &self.agent
    }
    /// Snapshot the revoking session's exact view, including retained text tomb histories.
    /// Does not install a cut, change trust, or mutate the publishing Syncer.
    pub fn snapshot_revoked(&self, device: crate::security::identity::DeviceId) -> LateCut {
        let tag = crate::security::provenance::device_tag(&device);
        let tomb_docs = self.tombs.iter().filter_map(|(p, t)| t.doc.as_ref().map(|d| (p, d)));
        let paths = self
            .docs
            .iter()
            .chain(tomb_docs)
            .filter_map(|(path, doc)| {
                if !recovery::valid_text_path(path) {
                    return None;
                }
                let origin = recovery::portable_origin(doc)?;
                let ends = doc.agent_seq_ends(&tag);
                (!ends.is_empty()).then(|| (path.clone(), PathCut { origin, ends }))
            })
            .collect();
        LateCut { device, paths }
    }

    pub(super) fn doc(&mut self, path: &str) -> &mut EgWalkerText {
        let agent = &self.agent;
        self.docs
            .entry(path.to_string())
            .or_insert_with(|| EgWalkerText::new(agent))
    }

    /// Merge an incoming vv into our record of what the peer has (per-agent max, so
    /// an out-of-order or stale report never regresses what we know they hold).
    pub(super) fn advance_peer_vv(&mut self, path: &str, incoming: &Vv) {
        let slot = self.peer_vv.entry(path.to_string()).or_default();
        for (agent, seq) in incoming {
            match slot.iter_mut().find(|(a, _)| a == agent) {
                Some(e) => e.1 = e.1.max(*seq),
                None => slot.push((agent.clone(), *seq)),
            }
        }
    }


    /// Turn origin-conflict deferral on/off (drivers set it to "this device is view-only").
    pub fn set_defer_conflicts(&mut self, on: bool) {
        self.defer_conflicts = on;
    }


    /// Record a local text edit (snapshot diff-to-ops); returns a **delta** of the
    /// new ops to send, or `None` if the peer already has everything.
    /// Re-creating a tombstoned path starts a NEW doc (a fresh agent, so op ids can't collide with
    /// the deleted doc's) that overrules the deletion(s).
    pub fn local_text(&mut self, path: &str, content: &str) -> Option<SyncMsg> {
        let reborn = self.untomb(path).is_some();
        if reborn {
            self.rebirths += 1;
            let agent = format!("{}~{}", self.agent, self.rebirths);
            self.docs.insert(path.to_string(), EgWalkerText::new(&agent));
            self.peer_vv.remove(path);
        }
        let peer = self.peer_vv.get(path).cloned().unwrap_or_default();
        let changed = {
            let doc = self.doc(path);
            let before = doc.version();
            doc.edit_to(content);
            doc.version() != before
        };
        if changed || reborn {
            self.generation += 1;
        }
        let doc = self.docs.get(path).expect("doc() just ensured it");
        let ops = doc.ops_since(&peer)?;
        let vv = doc.version_vector();
        let origin = doc.origin();
        self.advance_peer_vv(path, &vv); // optimistic: assume they'll get our ops
        Some(SyncMsg::TextDelta { path: path.to_string(), ops, vv, origin })
    }


    /// Paths whose full-resync retry budget is exhausted — parked until a merge
    /// for them succeeds. Sorted for stable reporting. Core is no-I/O, so the
    /// driver (which owns stderr/metrics) turns a newly-parked path into a
    /// visible breadcrumb.
    pub fn parked_paths(&self) -> Vec<String> {
        let mut v: Vec<String> = self.parked.iter().cloned().collect();
        v.sort();
        v
    }

    /// Record a local structural write — whole-file LWW, or per field for record paths
    /// ([`is_record_path`]); `now` is a millisecond clock. Re-creating a tombstoned path stamps a
    /// version past the deleted one.
    pub fn local_lww(&mut self, path: &str, bytes: Vec<u8>, now: u64) -> SyncMsg {
        if is_record_path(path) {
            return self.local_record(path, &bytes, now);
        }
        let floor = self.untomb(path).map(|t| t.t.version.saturating_add(1)).unwrap_or(0);
        let cur_ver = self.lww_version_of(path).unwrap_or(0);
        self.blob_manifests.remove(path);
        self.pending_blobs.remove(path);
        let entry = self.lww.entry(path.to_string()).or_insert((0, Vec::new()));
        entry.0 = now.max(cur_ver.saturating_add(1)).max(floor);
        entry.1 = bytes.clone();
        self.generation += 1;
        SyncMsg::Lww { path: path.to_string(), version: entry.0, bytes }
    }

    /// Record a local image write ([`is_image_path`]) and return its first patch (see
    /// [`local_image_outcome`](Self::local_image_outcome), which drivers use: it also returns
    /// the rest of a big push, undecodable input and the stale-copy write-back).
    pub fn local_image(&mut self, path: &str, bytes: &[u8]) -> Option<SyncMsg> {
        self.local_image_outcome(path, bytes).msgs.into_iter().next()
    }

    /// Record a local image write: observe the file's pixels and return the changed tiles as
    /// `StratDelta` patches. Nothing is sent for a dot/escaping path, undecodable bytes (not a
    /// PNG within the size caps — no state is created) or unchanged pixels. Re-creating a
    /// tombstoned path starts a fresh image whose clock is past the deleted one's, so its
    /// tiles beat every tile the deleted image held.
    pub fn local_image_outcome(&mut self, path: &str, bytes: &[u8]) -> LocalImage {
        let mut out = LocalImage::default();
        if !deletable_path(path) {
            return out;
        }
        if let Some(tomb) = self.tombs.get(path) {
            let mut fresh = TileImage::new();
            fresh.raise_clock(tomb.t.version);
            let obs = fresh.observe_detailed(bytes);
            out.undecodable = obs.undecodable;
            if !obs.changed {
                return out;
            }
            self.untomb(path);
            self.images.insert(path.to_string(), fresh);
        } else {
            let e = self.images.entry(path.to_string()).or_default();
            let obs = e.observe_detailed(bytes);
            out.undecodable = obs.undecodable;
            // Written back only as a whole picture (a grow whose tiles are still arriving waits).
            if obs.stale && e.is_complete() {
                out.write_back = Some(e.materialize());
            }
            if !obs.changed {
                if e.is_blank() {
                    self.images.remove(path);
                }
                return out;
            }
        }
        self.generation += 1;
        self.image_answered.clear();
        let img = self.images.get_mut(path).expect("just inserted or observed");
        out.msgs = img
            .take_pushes()
            .into_iter()
            .map(|bytes| SyncMsg::StratDelta { path: path.to_string(), bytes })
            .collect();
        out
    }

    /// A local write of a record path: each changed field is stamped `now.max(cur + 1)` ms (and,
    /// re-creating a deleted row, above the tombstone's version); returns the row's full state.
    pub(super) fn local_record(&mut self, path: &str, bytes: &[u8], now: u64) -> SyncMsg {
        let floor = self.untomb(path).map(|t| t.t.version.saturating_add(1));
        let reborn = floor.is_some();
        if reborn {
            self.records.insert(path.to_string(), Fields::new());
        }
        let floor = floor.unwrap_or(0);
        let new = !self.records.contains_key(path);
        let rec = self.records.entry(path.to_string()).or_default();
        let changed = !record::observe(rec, bytes, |cur| now.max(cur + 1).max(floor)).is_empty();
        if changed || new || reborn {
            self.generation += 1;
        }
        SyncMsg::Record { path: path.to_string(), fields: record::to_vec(rec) }
    }


    /// This syncer's WAL writer id: the agent when it is a valid writer id, else a stable
    /// `w<hex>` derived from it.
    pub fn wal_writer(&self) -> String {
        if crate::file_types::wal::valid_writer(&self.agent) {
            return self.agent.clone();
        }
        let hex: String = blake3::hash(self.agent.as_bytes()).as_bytes().iter().map(|b| format!("{b:02x}")).collect();
        format!("w{}", &hex[..16])
    }

    /// Record local appends to the `.wal` log `path`, one frame per payload in order; returns
    /// the `WalFrames` to send. `None` for a non-`.wal` or dot path, no payloads, any payload
    /// that isn't a valid tree-dialect payload (`wal::valid_payload`), or appends that would take
    /// this writer past `wal::WAL_MAX_SEQ`.
    pub fn local_wal(&mut self, path: &str, payloads: &[&str]) -> Option<SyncMsg> {
        if !is_wal_path(path)
            || !deletable_path(path)
            || payloads.is_empty()
            || !payloads.iter().all(|p| crate::file_types::wal::valid_payload(p.as_bytes()))
        {
            return None;
        }
        let writer = self.wal_writer();
        let next = self.wals.get(path).map_or(0, |r| r.next_seq(&writer));
        if next + payloads.len() as u64 - 1 > crate::file_types::wal::WAL_MAX_SEQ {
            return None; // this writer's log is full: a new session writes under a new id
        }
        let r = self.wals.entry(path.to_string()).or_default();
        let frames = r.append_batch(&writer, payloads.iter().map(|p| p.as_bytes().to_vec()).collect());
        self.generation += 1;
        Some(SyncMsg::WalFrames { path: path.to_string(), frames })
    }

    /// Observe a `.wal` file's text (a local write — "snapshot is the interface"): frames we
    /// lack are taken in (a held frame is never replaced from the file), raw lines become
    /// local appends, and the file's rebuilt text (all frames in agreed order + the
    /// unterminated tail) is returned for the driver to write
    /// back when `rewrite`. A non-`.wal` or dot path is observed as-is (nothing changes).
    pub fn wal_observe(&mut self, path: &str, text: &str) -> WalObserved {
        if !is_wal_path(path) || !deletable_path(path) {
            return WalObserved { msg: None, text: text.into(), rewrite: false, rejected: 0, junk: 0 };
        }
        let writer = self.wal_writer();
        let parsed = crate::file_types::wal::parse_lines(text);
        let r = self.wals.entry(path.to_string()).or_default();
        let mut new = Vec::new();
        let mut rejected = 0;
        // A frame line we already hold is never replaced from the file: a local snapshot only
        // ever adds (an edited `@` line can't rewrite history, even with a smaller encoding).
        for f in parsed.frames {
            if !r.contains(&f.id()) && r.add(f.clone()) {
                new.push(f);
            }
        }
        // Raw lines are framed in one batch (the frontier computed once, not per line).
        let room = (crate::file_types::wal::WAL_MAX_SEQ + 1).saturating_sub(r.next_seq(&writer));
        let mut payloads = Vec::new();
        for raw in parsed.raw {
            if crate::file_types::wal::valid_payload(raw.as_bytes()) && (payloads.len() as u64) < room {
                payloads.push(raw.into_bytes());
            } else {
                rejected += 1;
            }
        }
        if !payloads.is_empty() {
            new.extend(r.append_batch(&writer, payloads));
        }
        let out = r.encode_lines_and_cache() + parsed.tail.as_str();
        if r.is_empty() {
            self.wals.remove(path);
        }
        if !new.is_empty() {
            self.generation += 1;
        }
        let msg = (!new.is_empty()).then(|| SyncMsg::WalFrames { path: path.to_string(), frames: new });
        WalObserved { msg, rewrite: out != text, text: out, rejected, junk: parsed.junk }
    }

    /// Load only already-framed remote entries from a `.wal` file on disk without framing raw
    /// lines or rewriting the file. Used when seeding non-allow-listed `.wal` paths on a sink
    /// peer so previously-synced remote watermarks survive restart while local-only unframed
    /// writes (or self-authored frames) are never ingested or advertised in `Hello`.
    pub fn wal_seed_frames(&mut self, path: &str, text: &str) -> bool {
        if !is_wal_path(path) || !deletable_path(path) {
            return false;
        }
        let self_writer = self.wal_writer();
        let parsed = crate::file_types::wal::parse_lines(text);
        let mut added = false;
        let r = self.wals.entry(path.to_string()).or_default();
        for f in parsed.frames {
            if f.writer != self_writer
                && crate::file_types::wal::valid_frame(&f)
                && !r.contains(&f.id())
                && r.add(f)
            {
                added = true;
            }
        }
        if r.is_empty() {
            self.wals.remove(path);
        }
        if added {
            self.generation += 1;
        }
        added
    }
    /// The `.wal` file text for `path` — every linearizable frame in agreed order — or `None`
    /// if we hold no frames for it.
    pub fn wal_text(&self, path: &str) -> Option<String> {
        self.wals.get(path).map(|r| crate::file_types::wal::encode_lines(&r.linearize()))
    }

    /// Full canonical `.wal` bytes for `path` — every linearizable frame in agreed order —
    /// or `None` if we hold no frames for it. Used as fallback when a driver cannot apply
    /// [`Change::WalAppend`] in-place.
    pub fn wal_canonical_bytes(&self, path: &str) -> Option<Vec<u8>> {
        self.wal_text(path).map(String::into_bytes)
    }
    /// `path`'s linearizable frames in agreed order (what an app's view folds); empty if none.
    pub fn wal_entries(&self, path: &str) -> Vec<crate::file_types::wal::Frame> {
        self.wals.get(path).map(|r| r.linearize().into_iter().cloned().collect()).unwrap_or_default()
    }

    /// Every `.wal` path we hold frames for, sorted.
    pub fn wal_paths(&self) -> Vec<String> {
        let mut v: Vec<String> = self.wals.keys().cloned().collect();
        v.sort();
        v
    }

    /// Highest contiguous 0-indexed frame seq held for `(path, writer)`, if any.
    pub fn wal_watermark(&self, path: &str, writer: &str) -> Option<u64> {
        self.wals.get(path).and_then(|r| r.watermarks().get(writer).copied())
    }

    /// Highest contiguous 0-indexed frame seq held for `path` under this syncer's own WAL writer id.
    pub fn local_wal_watermark(&self, path: &str) -> Option<u64> {
        let writer = self.wal_writer();
        self.wal_watermark(path, &writer)
    }

    /// Explicitly forget a `.wal` path from local in-memory state WITHOUT emitting
    /// a `SyncMsg::Delete` or recording any tombstone.
    ///
    /// Used by bounded local retention / segment eviction: the segment stays valid on
    /// peers and collectors while freeing local memory and disk without triggering
    /// rewrite-back or network deletion.
    pub fn forget_wal(&mut self, path: &str) -> bool {
        let removed = self.wals.remove(path).is_some();
        if removed {
            self.generation += 1;
        }
        removed
    }

    /// Take in a peer's `WalFrames`: valid frames are merged (at most
    /// `WAL_MAX_FRAMES_PER_MSG`); the file is rewritten only when the agreed order changed
    /// (frames still waiting on a dep change nothing visible).
    pub(super) fn remote_wal(&mut self, path: String, mut frames: Vec<crate::file_types::wal::Frame>) -> Applied {
        if !is_wal_path(&path) || !deletable_path(&path) {
            return Applied::default();
        }
        frames.truncate(WAL_MAX_FRAMES_PER_MSG);
        let valid: Vec<crate::file_types::wal::Frame> =
            frames.into_iter().filter(crate::file_types::wal::valid_frame).collect();
        if valid.is_empty() {
            return Applied::default();
        }
        let r = self.wals.entry(path.clone()).or_default();
        let (changed, delta) = r.apply_remote_frames_tracked(valid);
        if !changed {
            if r.is_empty() {
                self.wals.remove(&path);
            }
            return Applied::default();
        }
        self.generation += 1;
        let change = match delta {
            crate::file_types::wal::WalApplyDelta::NoOp => None,
            crate::file_types::wal::WalApplyDelta::Append { bytes } => Some(Change::WalAppend { path, bytes }),
            crate::file_types::wal::WalApplyDelta::FullRewrite { bytes } => Some(Change::Write { path, bytes }),
        };
        Applied { change, replies: vec![], save: None }
    }

    /// Whether `path` already exists in any replicated store (text, LWW, blob manifest,
    /// image, WAL, record) or has an active tombstone.
    pub fn path_exists_or_tombstoned(&self, path: &str) -> bool {
        self.docs.contains_key(path)
            || self.lww.contains_key(path)
            || self.blob_manifests.contains_key(path)
            || self.pending_blobs.contains_key(path)
            || self.images.contains_key(path)
            || self.wals.contains_key(path)
            || self.records.contains_key(path)
            || self.tombs.contains_key(path)
    }

}
