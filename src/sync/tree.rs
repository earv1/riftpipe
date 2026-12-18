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

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{interval, MissedTickBehavior};

use riftpipe_core::security::epoch::{
    board_mode, AccessMode, AccessResend, Admit, AuthResend, EpochAnnounce, EpochBook, Ingested,
    OpenError, Writer,
};
use riftpipe_core::security::identity::{BoardBinding, ClaimDelegation, DeviceId, DeviceKey, Role, TrustEntry, TrustLog};
use riftpipe_core::security::onboard::JoinRequest;
use riftpipe_core::sync::recovery::{
    valid_text_path, DraftTextInput, Lookup, ReadyFence, RebirthCounter, RecoveryState, RevokeIntent, TextDraft, VisibleBase,
};
use riftpipe_core::sync::{
    is_record_path, is_text_path, is_wal_path, record_name, sign_inbox_overflow,
    verify_inbox_overflow, Applied, Change, DurableKind, DurablePath, HelloCmp, MeshMsg, Restored,
    SyncMsg, Syncer,
};

use crate::net::{anyerr, Result, Sink, Source};
use crate::security::auth_store;
use crate::sync::recovery;
use crate::sync::recovery::{Barrier, TextRecovery};
use crate::sync::control::{clean_name, is_canonical_name, NAME_MAX_BYTES};

/// Most verified join requests a peer keeps waiting (one per device); later ones
/// are ignored with a one-time warning, so a link-holder can't grow it unbounded.
pub const REQUEST_INBOX_CAP: usize = 64;

/// A verified join request waiting in the list, with its safety code computed
/// once on arrival (the state snapshot is rebuilt every second).
#[derive(Clone, Debug)]
pub struct PendingRequest {
    pub request: JoinRequest,
    pub safety: String,
}
/// Most new join requests deposited during a single server wake session.
pub const WAKE_DEPOSIT_CAP_PER_SESSION: usize = 4;

/// Most new join requests accepted from a single caller EndpointId per server wake session.
pub const WAKE_DEPOSIT_CAP_PER_CALLER: usize = 1;

/// Snapshot of a `TreePeer`'s durable state exported for `BoardBundleV1` persistence.
#[derive(Clone, Debug)]
pub struct BundleSnapshot {
    pub claimed: bool,
    pub auth_caught_up: bool,
    pub inbox_overflow: bool,
    pub durable_paths: Vec<DurablePath>,
    pub files: Vec<(String, Vec<u8>)>,
    pub trust: Vec<TrustEntry>,
    pub epochs: Vec<EpochAnnounce>,
    pub pending_requests: Vec<(JoinRequest, u64)>,
}


/// Outcome of [`TreePeer::restore_auth`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthRestore {
    /// Not restricted, no identity, or no board bound: nothing persists.
    Skipped,
    /// No persisted state for this board.
    Absent,
    /// Restored this many trust entries / epoch announces (as stored).
    Restored { trust: usize, epochs: usize },
    /// A file exists but was rejected whole (corrupt, edited, other board/device) — nothing applied.
    Rejected(String),
}

/// Outcome of [`TreePeer::access_at_startup`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupAccess {
    /// The board had no stored setting: an `Access` entry moved the dial.
    Set,
    /// Already in that mode.
    Unchanged,
    /// The board holds a different stored setting, which stays.
    Kept(AccessMode),
}

/// Outcome of [`TreePeer::grant_at_startup`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupGrant {
    Granted,
    AlreadyAuthorized,
    Revoked,
    NoIdentity,
}

fn hex32(b: &[u8; 32]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn role_str(r: Role) -> &'static str {
    match r {
        Role::Admin => "admin",
        Role::Member => "member",
    }
}

fn escapes(path: &str) -> bool {
    Path::new(path).components().any(|c| matches!(c, Component::ParentDir | Component::RootDir))
}

/// Any path with a `.`-prefixed component is machine-local (top-level `.site`
/// — the per-machine site id — nested `tickets/.hidden`, editor droppings) and
/// must never cross the wire, in EITHER direction.
fn hidden(rel: &str) -> bool {
    rel.split('/').any(|c| c.starts_with('.'))
}

/// Never-synced dot-dir holding one durable record per path (`<record_name>.rec`):
/// directly inside it for link sync, under `<hex topic>/` for a mesh board (see
/// [`TreePeer::set_board`]).
pub(crate) const SYNC_DIR: &str = ".riftpipe-sync";
/// How often the drivers check for local deletes ([`TreePeer::periodic`], or
/// [`TreePeer::detect_missing`] without a watcher). A delete needs two checks in a row, so this is
/// also the grace window that protects an editor's atomic save.
pub(crate) const DELETE_CHECK: Duration = Duration::from_secs(1);
/// Default interval of the safety-net full rescan. The watcher is the change source; the rescan
/// only catches what it missed, and costs a read of every file, so it's rare.
const SAFETY_SCAN_SECS: u64 = 120;
/// The safety-net interval: `RIFTPIPE_SAFETY_SCAN_SECS` (at least 5), default [`SAFETY_SCAN_SECS`].
fn safety_scan_interval() -> Duration {
    let secs = std::env::var("RIFTPIPE_SAFETY_SCAN_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(SAFETY_SCAN_SECS, |n| n.max(5));
    Duration::from_secs(secs)
}
fn record_path(records: &Path, rel: &str) -> PathBuf {
    records.join(format!("{}.rec", record_name(rel)))
}
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
/// Every decodable record directly in `records`, by path.
fn load_records(records: &Path) -> HashMap<String, DurablePath> {
    let mut out = HashMap::new();
    let Ok(entries) = std::fs::read_dir(records) else { return out };
    for e in entries.flatten() {
        let p = e.path();
        if p.extension().and_then(|e| e.to_str()) != Some("rec") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&p) else { continue };
        let Ok(rec) = postcard::from_bytes::<DurablePath>(&bytes) else { continue };
        if p == record_path(records, &rec.path) {
            out.insert(rec.path.clone(), rec);
        }
    }
    out
}

/// Whether `path` is a dot path below `root` (see [`hidden`]).
fn hidden_under(path: &Path, root: &Path) -> bool {
    path.strip_prefix(root)
        .is_ok_and(|rel| rel.components().any(|c| c.as_os_str().to_string_lossy().starts_with('.')))
}

fn rel_of(full: &Path, dir: &Path) -> Option<String> {
    let rel = full.strip_prefix(dir).ok()?.to_string_lossy().replace('\\', "/");
    if rel.is_empty() || hidden(&rel) {
        None
    } else {
        Some(rel)
    }
}

/// Remove now-empty directories from `removed`'s parent up to (not including) `root`.
fn prune_empty_dirs(removed: &Path, root: &Path) {
    let mut cur = removed.parent();
    while let Some(d) = cur {
        if d == root || !d.starts_with(root) || std::fs::remove_dir(d).is_err() {
            break;
        }
        cur = d.parent();
    }
}

/// Create the dir if needed and canonicalize it so it matches the
/// watcher's event paths (on macOS /var is a symlink to /private/var, which
/// would otherwise break `strip_prefix`).
pub fn prepare_dir(dir: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(dir).map_err(anyerr)?;
    std::fs::canonicalize(dir).map_err(anyerr)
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
    // --- device-linking auth (protocol v3) ---
    /// This device's signing identity. `None` = open mode (writes unsigned).
    identity: Option<DeviceKey>,
    /// The board's authorized device set, built from replicated trust entries.
    trust: TrustLog,
    /// Trust entries we hold, kept to catch a new neighbor up (gossip is
    /// ephemeral, so a late joiner must be re-sent the log).
    trust_entries: Vec<TrustEntry>,
    /// Entry ids already stored (blake3 of the postcard), so replays don't grow
    /// `trust_entries`.
    trust_seen: HashSet<[u8; 32]>,
    /// Started with --restricted/--access: treat the board as claimed before its trust log
    /// arrives (nothing goes out unsealed).
    claimed_hint: bool,
    /// The mode last acted on (see note_mode_change).
    last_mode: AccessMode,
    /// A view-only local edit was held once already (warned).
    warned_view_only: bool,
    // --- epoch-sealed content (protocol v4, restricted boards) ---
    /// Epoch keys, announces, and wrap targets. `Some` iff an identity is set.
    epochs: Option<EpochBook>,
    /// Our signed join request — the binding from device id to wrap-target key that
    /// an Admin needs to wrap us into the current epoch, plus our display name
    /// (`--name`, default `"cli"`). `Some` iff an identity is set.
    my_request: Option<JoinRequest>,
    /// Epochs already reported as "dropped content (no key)", so the breadcrumb
    /// fires once per epoch.
    no_key_reported: HashSet<u64>,
    /// An open peer received sealed content once already (warned to rejoin restricted).
    warned_restricted: bool,
    /// A local edit was held back because we hold no epoch key yet (warned once).
    warned_keyless: bool,
    /// Epochs already reported as "not the current sealable epoch — writes held".
    stale_epoch_reported: HashSet<u64>,
    /// Verified requests from devices that aren't authorized, one per device —
    /// the `riftpipe requests` list. Cleared per device when it's granted.
    requests: Vec<PendingRequest>,
    /// The request list hit [`REQUEST_INBOX_CAP`] once already (warned).
    warned_inbox_full: bool,
    /// A new device's request was dropped because the list was full (sticky for
    /// the session). The dropped request is invisible here, so its safety code
    /// could be matched by one ground for an entry that IS listed: the state file
    /// reports it as `inboxOverflow` and `riftpipe approve` then refuses codes.
    inbox_overflow: bool,
    /// A join request with a non-canonical name was dropped once already (warned).
    warned_bad_name: bool,
    /// Timestamp (ms since epoch) when each pending request was first received.
    request_received_ms: HashMap<[u8; 32], u64>,
    /// Server-mode pre-seed flag: `true` for normal clients; while `false` on a server
    /// pod, suppress outgoing `AuthComplete` and refuse fallback to `LinkEditor` on a
    /// claimed board until `TrustLog` has synced from an authoritative peer.
    server_auth_caught_up: bool,
    /// The mesh board (topic) this tree syncs, scoping its durable records — so
    /// a dir reused for another board never restores (and ships) the old
    /// board's history. `None` = link sync.
    board: Option<[u8; 32]>,
    binding: Option<BoardBinding>,
    /// (trust entries, epoch announces) counts last persisted to auth.state — skip unchanged saves.
    auth_saved: (usize, usize),
    /// The last auth.state save failed (reported once; retried on every `save_auth`).
    auth_save_failing: bool,
    /// Host only: every auth.state save also raises the high-water mark in
    /// `<dir>/.riftpipe-host` (see [`track_auth_mark`](Self::track_auth_mark)).
    auth_mark: bool,
    /// Admin: when to re-send our auth state to a wrapped member that still asks.
    auth_resend: AuthResend,
    /// When to re-send the winning `Access` entry to a member writing in another mode's format.
    access_resend: AccessResend,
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
    revoke_publication: Option<(usize, bool)>,
    #[cfg(test)]
    revoke_stop: Option<RevokeStop>,
    /// The board's compensator lock (`<records>/late.lock`, flock), held for the process's life.
    late_lock: Option<std::fs::File>,
    text: TextRecovery,
}

enum TextAdmissionBase {
    Observed(VisibleBase),
    EmptyOverTomb,
}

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
    swarm_keys: Vec<Option<String>>,
    /// How an applied Hello compared to our state (anti-entropy).
    pub(crate) hello: Option<HelloCmp>,
    /// Verified author of an admitted `SignedSync` (or `Sealed(SignedSync)`).
    pub(crate) author: Option<DeviceId>,
}

impl Outbound {
    fn swarm(swarm: Vec<MeshMsg>) -> Self {
        Outbound { swarm, swarm_keys: Vec::new(), hello: None, author: None }
    }
    /// Every swarm message with its coalescing key.
    pub(crate) fn keyed_swarm(self) -> impl Iterator<Item = (Option<String>, MeshMsg)> {
        let keys = self.swarm_keys.into_iter().chain(std::iter::repeat(None));
        keys.zip(self.swarm)
    }
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum RevokeStop {
    AfterIntent,
    AuthWrite,
    AfterAuth,
    AfterRefresh,
}

impl TreePeer {
    pub fn new() -> Self {
        TreePeer {
            syncer: Syncer::new(format!("n{:016x}", rand::random::<u64>())),
            rebirths: RebirthCounter::default(),
            seen: HashMap::new(),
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
            identity: None,
            trust: TrustLog::new(),
            trust_entries: Vec::new(),
            trust_seen: HashSet::new(),
            claimed_hint: false,
            last_mode: AccessMode::LinkEditor,
            warned_view_only: false,
            epochs: None,
            my_request: None,
            no_key_reported: HashSet::new(),
            warned_restricted: false,
            warned_keyless: false,
            stale_epoch_reported: HashSet::new(),
            requests: Vec::new(),
            warned_inbox_full: false,
            inbox_overflow: false,
            warned_bad_name: false,
            request_received_ms: HashMap::new(),
            server_auth_caught_up: true,
            board: None,
            binding: None,
            auth_saved: (0, 0),
            auth_save_failing: false,
            auth_mark: false,
            auth_resend: AuthResend::new(),
            access_resend: AccessResend::new(),
            undecodable: HashSet::new(),
            mesh_lock: None,
            recovery_auth_blocked: false,
            revoke_publication: None,
            #[cfg(test)]
            revoke_stop: None,
            late_lock: None,
            text: TextRecovery::default(),
        }
    }

    /// Enable device-linking auth: sign our writes with `key`, and — when
    /// `restricted` — gate the board: content is sealed under epoch keys only
    /// wrapped devices can open, and writes must be signed by an authorized
    /// device. Open mode (the default) leaves both off.
    pub fn set_identity(&mut self, key: DeviceKey, restricted: bool) {
        self.claimed_hint = restricted;
        self.epochs = Some(EpochBook::new(&key));
        self.my_request = Some(JoinRequest::create(&key, "cli"));
        self.syncer.set_agent(riftpipe_core::security::provenance::device_agent(&key.id(), rand::random::<u64>()));
        self.identity = Some(key);
    }

    /// How this peer gates reads/writes: the general-access dial (see
    /// `riftpipe_core::security::epoch::board_mode`).
    pub fn mode(&self) -> AccessMode {
        let mode = board_mode(&self.trust, self.claimed_hint);
        if !self.server_auth_caught_up
            && (self.claimed_hint || self.trust.founder().is_some())
            && mode == AccessMode::LinkEditor
        {
            return AccessMode::Restricted;
        }
        mode
    }

    /// Server-mode pre-seed catch-up flag. While `false`, outgoing `AuthComplete` is
    /// suppressed and a claimed board will not fall back to `LinkEditor`.
    pub fn set_auth_caught_up(&mut self, caught_up: bool) {
        self.server_auth_caught_up = caught_up;
    }

    /// Whether this peer's auth state is caught up enough to emit `AuthComplete`.
    pub fn is_auth_caught_up(&self) -> bool {
        self.server_auth_caught_up
    }

    /// Hint that this board is claimed before its `TrustLog` arrives.
    pub fn set_claimed_hint(&mut self, claimed: bool) {
        self.claimed_hint = claimed;
    }

    /// Allow dev/loopback server URLs in `TrustEntry::Server` (for hermetic tests).
    pub fn set_allow_dev_urls(&mut self, allow: bool) {
        self.trust.set_allow_dev_urls(allow);
    }

    /// Monotonic counter bumped on every `Syncer` state mutation (for wake settle quiet detection).
    pub fn syncer_generation(&self) -> u64 {
        self.syncer.generation()
    }

    /// Current verified `TrustLog`.
    pub fn trust_log(&self) -> &TrustLog {
        &self.trust
    }

    /// Applied `TrustEntry` list held for catch-up and bundle persistence.
    pub fn trust_entries(&self) -> &[TrustEntry] {
        &self.trust_entries
    }

    /// Accepted `EpochAnnounce` list held for catch-up and bundle persistence.
    pub fn epoch_announces(&self) -> &[EpochAnnounce] {
        self.epochs.as_ref().map_or(&[], EpochBook::announces)
    }

    /// Whether the join-request inbox has overflowed.
    pub fn inbox_overflow(&self) -> bool {
        self.inbox_overflow
    }

    /// Sign a `MeshMsg::InboxOverflow` notice for `board` when `inbox_overflow` is set
    /// and this peer holds a `DeviceKey`.
    pub fn make_inbox_overflow(&self, board: &[u8; 32]) -> Option<MeshMsg> {
        if !self.inbox_overflow || self.recovery_auth_blocked {
            return None;
        }
        let key = self.identity.as_ref()?;
        Some(sign_inbox_overflow(key, board))
    }

    /// Export durable `Syncer`, `TrustLog`, `EpochBook`, and pending `JoinRequest` state
    /// for `BoardBundleV1` persistence.
    pub fn export_bundle_state(&self) -> BundleSnapshot {
        let ts_fallback = now_ms();
        let pending_requests = self
            .requests
            .iter()
            .map(|p| {
                let ts = self
                    .request_received_ms
                    .get(&p.request.device_id)
                    .copied()
                    .unwrap_or(ts_fallback);
                (p.request.clone(), ts)
            })
            .collect();
        BundleSnapshot {
            claimed: self.claimed_hint || self.trust.founder().is_some(),
            auth_caught_up: self.server_auth_caught_up,
            inbox_overflow: self.inbox_overflow && !self.requests.is_empty(),
            durable_paths: self.syncer.all_durable(),
            files: self.syncer.materialize_files(),
            trust: self.trust_entries.clone(),
            epochs: self.epoch_announces().to_vec(),
            pending_requests,
        }
    }

    /// Restore `Syncer`, `TrustLog`, `EpochBook`, `requests`, and `inbox_overflow` from a
    /// validated `BoardBundleV1`.
    pub fn restore_bundle_state(&mut self, bundle: &crate::server::bundle::BoardBundleV1) {
        self.claimed_hint = bundle.claimed;
        self.server_auth_caught_up = bundle.auth_caught_up;
        for entry in &bundle.trust {
            self.add_trust(entry.clone());
        }
        if let Some(book) = self.epochs.as_mut() {
            for announce in &bundle.epochs {
                let _ = book.ingest(announce.clone(), &self.trust);
            }
            let _ = book.retry_pending(&self.trust);
        }

        let ts_now = now_ms();
        let file_map: HashMap<&str, &[u8]> = bundle
            .files
            .iter()
            .map(|(p, b)| (p.as_str(), b.as_slice()))
            .collect();
        for rec in &bundle.durable_paths {
            if matches!(
                rec.kind,
                DurableKind::Text { .. } | DurableKind::TextReborn { .. }
            ) {
                let _ = self.syncer.import_committed_text(rec);
            } else {
                let file = file_map.get(rec.path.as_str()).copied();
                self.syncer.restore(rec.clone(), file, ts_now);
            }
        }
        for (path, bytes) in &bundle.files {
            if is_wal_path(path) {
                self.syncer.wal_observe(path, &String::from_utf8_lossy(bytes));
            }
        }

        self.requests.clear();
        self.request_received_ms.clear();
        let me = self.device_id();
        for (req, ts) in &bundle.pending_requests {
            if !is_canonical_name(&req.name) || !req.verify() {
                continue;
            }
            if self.trust.is_authorized(&req.device_id) || Some(req.device_id) == me {
                continue;
            }
            if let Some(book) = self.epochs.as_mut() {
                let _ = book.learn_request(req);
            }
            if self.requests.iter().any(|r| r.request.device_id == req.device_id) {
                continue;
            }
            if self.requests.len() >= REQUEST_INBOX_CAP {
                self.inbox_overflow = true;
                break;
            }
            self.request_received_ms.insert(req.device_id, *ts);
            self.requests.push(PendingRequest {
                safety: req.safety_code(),
                request: req.clone(),
            });
        }
        self.inbox_overflow = if self.requests.is_empty() {
            false
        } else {
            self.inbox_overflow || bundle.inbox_overflow
        };
        self.last_mode = self.mode();
    }

    /// Materialize the currently restored `Syncer` state (durable records and checkout files)
    /// into a fresh scratch directory `dir` so text recovery (`hydrate_text`, `text_observation`)
    /// and non-text merge paths observe the committed state already loaded in memory.
    pub fn materialize_bundle_dir(&mut self, dir: &Path) -> std::io::Result<()> {
        let records = self.records_dir(dir);
        for rec in self.syncer.all_durable() {
            let path = rec.path.as_str();
            if escapes(path) || hidden(path) {
                continue;
            }
            if is_text_path(path) {
                if !valid_text_path(path) {
                    continue;
                }
                let encoded = postcard::to_allocvec(&rec)
                    .map_err(|e| recovery::storage_error(format!("encode durable record: {e}")))?;
                recovery::write_private(&record_path(&records, path), &encoded)?;
                match self.syncer.current_path_write(path).change {
                    Some(Change::Write { bytes, .. }) => {
                        let full = recovery::tree_path(dir, path)?;
                        if let Some(parent) = full.parent() {
                            std::fs::create_dir_all(parent)?;
                        }
                        std::fs::write(&full, &bytes)?;
                        self.note_installed(path, std::str::from_utf8(&bytes).ok());
                    }
                    _ => {
                        self.note_installed(path, None);
                    }
                }
            } else if !is_wal_path(path) {
                let encoded = postcard::to_allocvec(&rec)
                    .map_err(|e| recovery::storage_error(format!("encode durable record: {e}")))?;
                recovery::write_private(&record_path(&records, path), &encoded)?;
            }
        }
        for (path, bytes) in self.syncer.materialize_files() {
            if escapes(&path) || hidden(&path) || is_text_path(&path) {
                continue;
            }
            let full = dir.join(&path);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&full, &bytes)?;
            self.seen.insert(path, *blake3::hash(&bytes).as_bytes());
        }
        Ok(())
    }

    /// Seq of the latest epoch this peer has seen announced (held or not).
    pub fn epoch_known(&self) -> Option<u64> {
        self.epochs.as_ref()?.latest_known_seq()
    }

    /// Seq of the latest epoch this peer holds the key for.
    pub fn epoch_held(&self) -> Option<u64> {
        self.epochs.as_ref()?.latest_held_seq()
    }

    /// Bind this tree to mesh board `binding` (topic + optional creator): the trust log, so
    /// `BoundGenesis` and passkey links made for it verify ([`TrustLog::set_board`]), and the
    /// durable records (`<dir>/.riftpipe-sync/<hex board>/`). Call before [`seed`](Self::seed).
    pub fn set_board(&mut self, binding: BoardBinding) {
        self.binding = Some(binding);
        self.trust.set_board(binding);
        for e in self.trust.take_newly_applied() {
            self.store_trust(e);
        }
        self.board = Some(binding.topic);
    }

    /// Sign the appropriate genesis entry for this peer's bound board (`BoundGenesis` when
    /// creator-bound, `Genesis` when legacy). `None` if no identity or board binding is set.
    pub fn make_genesis(&self, delegation: Option<ClaimDelegation>) -> Option<TrustEntry> {
        let key = self.identity.as_ref()?;
        let binding = self.binding?;
        if binding.creator.is_some() {
            Some(key.bound_genesis(&binding.topic, delegation))
        } else {
            Some(key.genesis())
        }
    }

    /// This device's id, if an identity is set.
    pub fn device_id(&self) -> Option<[u8; 32]> {
        self.identity.as_ref().map(|k| k.id())
    }

    /// Re-sign our join request with display name `name` (`--name`; cleaned of
    /// control characters and capped). No-op without an identity.
    pub fn set_request_name(&mut self, name: &str) {
        if let Some(key) = &self.identity {
            self.my_request = Some(JoinRequest::create(key, clean_name(name)));
        }
    }

    /// Our signed join request (`Some` iff an identity is set).
    pub fn my_request(&self) -> Option<&JoinRequest> {
        self.my_request.as_ref()
    }

    /// Verified requests waiting for approval (one per not-yet-authorized device).
    pub fn pending_requests(&self) -> &[PendingRequest] {
        &self.requests
    }

    /// The board's authorized devices and their roles, sorted by id.
    pub fn members(&self) -> Vec<([u8; 32], Role)> {
        self.trust.devices()
    }

    /// The board's founder (the genesis signer), once the trust log has a genesis.
    pub fn founder(&self) -> Option<[u8; 32]> {
        self.trust.founder()
    }

    /// Restore this board's persisted trust log + accepted epoch announces
    /// (`auth_store`): trust entries first, then announces (accepted only once
    /// their signer is a known Admin), re-opening this device's own wraps. Call
    /// after [`set_identity`](Self::set_identity) and [`set_board`](Self::set_board),
    /// before `startup`.
    pub fn restore_auth(&mut self, dir: &Path) -> AuthRestore {
        let loaded = {
            let (Some(key), Some(board)) = (self.identity.as_ref(), self.board) else {
                return AuthRestore::Skipped;
            };
            let path = auth_store::auth_path(dir, &board);
            auth_store::load(&path, &board, key)
        };
        match loaded {
            auth_store::Loaded::Absent => AuthRestore::Absent,
            auth_store::Loaded::Corrupt(why) => AuthRestore::Rejected(why),
            auth_store::Loaded::Found(s) => {
                let (trust, epochs) = (s.trust.len(), s.epochs.len());
                for entry in s.trust {
                    self.add_trust(entry);
                }
                if let Some(book) = self.epochs.as_mut() {
                    for a in s.epochs {
                        let _ = book.ingest(a, &self.trust);
                    }
                    let _ = book.retry_pending(&self.trust);
                }
                self.auth_saved = self.auth_counts();
                AuthRestore::Restored { trust, epochs }
            }
        }
    }

    /// (trust entries, accepted epoch announces) held right now.
    fn auth_counts(&self) -> (usize, usize) {
        (self.trust_entries.len(), self.epochs.as_ref().map_or(0, |b| b.announces().len()))
    }

    /// Host only: after each auth.state save, raise the high-water mark kept in
    /// `<dir>/.riftpipe-host` to the saved item count, so a resume refuses an older
    /// copy of auth.state (`mesh::check_restricted_resume`).
    pub fn track_auth_mark(&mut self) {
        self.auth_mark = true;
    }

    /// Write our trust log (plus `extra`, not applied yet) and accepted announces to
    /// auth.state (read-union-write, see `auth_store`), then raise the host's
    /// high-water mark. `None` when this peer persists nothing (not restricted, no
    /// identity, or no board bound). A failed mark raise is only reported: the
    /// state itself is on disk.
    fn write_auth(&self, dir: &Path, extra: Option<&TrustEntry>) -> Option<std::io::Result<()>> {
        let (Some(key), Some(board), Some(book)) = (self.identity.as_ref(), self.board, self.epochs.as_ref()) else {
            return None;
        };
        let path = auth_store::auth_path(dir, &board);
        let trust: Vec<TrustEntry> = self.trust_entries.iter().chain(extra).cloned().collect();
        let saved = match auth_store::save(&path, &board, key, &trust, book.announces()) {
            Ok(n) => n,
            Err(e) => return Some(Err(e)),
        };
        if self.auth_mark {
            if let Err(e) = crate::sync::mesh::raise_auth_mark(dir, saved) {
                eprintln!("[auth] recording the auth.state high-water mark in {}/.riftpipe-host failed: {e}", dir.display());
            }
        }
        Some(Ok(()))
    }

    /// Persist the trust log + accepted epoch announces (read-union-write, see
    /// `auth_store`) when they changed since the last save. Restricted peers with
    /// an identity and a bound board only. A failure is reported once and retried
    /// on the next call (the mesh driver also calls this every second).
    pub fn save_auth(&mut self, dir: &Path) {
        if self.recovery_auth_blocked {
            return;
        }
        let now = self.auth_counts();
        if now == self.auth_saved {
            return;
        }
        match self.write_auth(dir, None) {
            None => {}
            Some(Ok(())) => {
                if self.late_lock.is_some() {
                    if let Err(e) = self.drop_regranted_cuts(dir) {
                        eprintln!("[provenance] recording durable re-grants under {}: {e} — retrying", dir.display());
                        return;
                    }
                }
                self.auth_saved = now;
                if std::mem::take(&mut self.auth_save_failing) {
                    eprintln!("[auth] the trust log + epochs are persisted again");
                }
            }
            Some(Err(e)) => {
                let first_failure = !self.auth_save_failing;
                self.auth_save_failing = true;
                if first_failure {
                    eprintln!(
                        "[auth] persisting the trust log + epochs under {} failed: {e} — changes since the last save \
                         would be lost on a restart; retrying",
                        dir.display()
                    );
                }
            }
        }
    }

    /// A founder's `--grant`: skipped when the log already knows the device, so a
    /// restart never re-authorizes a device revoked live (re-authorize it on the
    /// running board with `riftpipe grant`).
    pub fn grant_at_startup(&mut self, id: [u8; 32]) -> StartupGrant {
        if self.trust.is_revoked(&id) {
            return StartupGrant::Revoked;
        }
        if self.trust.is_authorized(&id) {
            return StartupGrant::AlreadyAuthorized;
        }
        let Some(key) = self.identity.as_ref() else { return StartupGrant::NoIdentity };
        let entry = key.grant(id, Role::Member, rand::random::<[u8; 16]>());
        self.add_trust(entry);
        StartupGrant::Granted
    }

    /// Is this device in the trust log?
    pub(crate) fn me_authorized(&self) -> bool {
        self.device_id().is_some_and(|id| self.trust.is_authorized(&id))
    }

    /// A link-holder on an Anyone-with-link Viewer board that isn't a member: it reads,
    /// but its writes are never sent (nobody would accept them).
    fn view_only(&self) -> bool {
        self.mode() == AccessMode::LinkViewer && !self.me_authorized()
    }

    /// Why this peer's local edits reach nobody right now, or `None` when they go out (as soon as
    /// a neighbor is up): `"view-only"` (a link viewer, not a member: `sign_local` drops them),
    /// `"not-approved"` (a board that takes only members' writes and this device isn't one: peers
    /// drop them), `"no-key"` (a sealed board whose current epoch key this device doesn't hold:
    /// `sign_local` holds them). Written to `.riftpipe-sync.json` as `blocked`.
    pub fn write_block(&self) -> Option<&'static str> {
        if self.recovery_auth_blocked {
            return Some("recovery-storage");
        }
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

    /// The dial moved since we last acted on it: log it once and return true.
    fn note_mode_change(&mut self) -> bool {
        let m = self.mode();
        if m == self.last_mode {
            return false;
        }
        self.last_mode = m;
        eprintln!("[access] board access is now {} ({})", m.as_str(), m.describe());
        true
    }

    /// Ingest a trust-log entry (idempotent) and remember it for neighbor
    /// catch-up once it applies (an entry still waiting for its signer is neither
    /// persisted nor re-sent — the log buffers it, capped, and it is stored when it
    /// applies); a now-authorized device leaves the request list. Returns whether
    /// the log now holds it.
    pub fn add_trust(&mut self, entry: TrustEntry) -> bool {
        // An equivalent of an entry already applied (a passkey link re-sent with the
        // other valid ECDSA signature) is nothing new: don't store or re-send it.
        if self.trust.holds(&entry) {
            return true;
        }
        let ok = self.trust.apply(entry.clone());
        if ok {
            self.store_trust(entry);
        }
        for e in self.trust.take_newly_applied() {
            self.store_trust(e);
        }
        let had_requests = !self.requests.is_empty();
        let trust = &self.trust;
        let received_ms = &mut self.request_received_ms;
        self.requests.retain(|r| {
            let keep = !trust.is_authorized(&r.request.device_id);
            if !keep {
                received_ms.remove(&r.request.device_id);
            }
            keep
        });
        if had_requests && self.requests.is_empty() {
            self.inbox_overflow = false;
        }
        ok
    }

    /// Remember an applied trust entry for catch-up and persistence (deduped).
    fn store_trust(&mut self, entry: TrustEntry) {
        let id = *blake3::hash(&postcard::to_allocvec(&entry).unwrap_or_default()).as_bytes();
        if self.trust_seen.insert(id) {
            self.trust_entries.push(entry);
        }
    }

    /// The access setting this board's trust log holds, if any `Access` entry won.
    pub fn access_setting(&self) -> Option<AccessMode> {
        self.trust.access()
    }

    /// `connect --accept --access <mode>`: move the dial only on a board with no stored
    /// setting — like `--restricted`, a startup flag never overrides one changed live
    /// (`riftpipe access <dir> <mode>`), so a restart can't silently reopen a board.
    pub fn access_at_startup(&mut self, mode: AccessMode, dir: &Path) -> StartupAccess {
        match self.trust.access() {
            Some(stored) if stored != mode => StartupAccess::Kept(stored),
            Some(_) => StartupAccess::Unchanged,
            None if self.mode() == mode => StartupAccess::Unchanged,
            None => {
                let _ = self.set_access(mode, dir); // goes out with the catch-up (trust log + announces)
                StartupAccess::Set
            }
        }
    }

    /// Repair for a member that missed an `Access` entry (see `AccessResend`): `signed`
    /// is content an authorized peer sent in another mode's format than ours (unsealed
    /// while we're Restricted, or sealed while we're not). Re-sends our winning entry.
    fn access_repair(&mut self, signed: &MeshMsg) -> Vec<MeshMsg> {
        let MeshMsg::SignedSync(sw) = signed else { return Vec::new() };
        let Some(author) = sw.author_verified() else { return Vec::new() };
        let me = self.device_id();
        match self.access_resend.due(&author, me, &self.trust, now_ms()) {
            Some(entry) => {
                eprintln!(
                    "[access] {} still writes in another access mode's format — re-sending the board's access setting",
                    hex32(&author)
                );
                vec![MeshMsg::Trust(entry)]
            }
            None => Vec::new(),
        }
    }

    /// The auth state to catch a new neighbor up (gossip is ephemeral, so a late
    /// joiner must be re-sent it): every trust entry, then every accepted epoch
    /// announce — trust first, so the announces' signers are known Admins.
    pub(crate) fn auth_catchup(&self) -> Vec<MeshMsg> {
        if self.recovery_auth_blocked {
            return Vec::new();
        }
        let trust = self.trust_entries.iter().cloned().map(MeshMsg::Trust);
        let epochs = self.epochs.iter().flat_map(|b| b.announces().iter().cloned().map(MeshMsg::Epoch));
        trust.chain(epochs).collect()
    }

    /// Admin repair for lost auth state (see `AuthResend`): a wrapped member that
    /// still asks gets our trust log and the latest epoch's announces again.
    pub(crate) fn auth_resend(&mut self, requester: [u8; 32]) -> Vec<MeshMsg> {
        let (Some(me), Some(book)) = (self.device_id(), self.epochs.as_ref()) else { return Vec::new() };
        if !self.auth_resend.due(&requester, &me, &self.trust, book, now_ms()) {
            return Vec::new();
        }
        eprintln!("[auth] re-sending the trust log + current epoch to {} (it still asks)", hex32(&requester));
        let trust = self.trust_entries.iter().cloned().map(MeshMsg::Trust);
        trust.chain(book.latest_announces().into_iter().map(MeshMsg::Epoch)).collect()
    }

    /// Our signed join request, while we can't read or write the board (a claimed board in a
    /// gated mode, and not holding the latest epoch key) — broadcast to the whole swarm so an
    /// Admin (maybe not a direct neighbor) can wrap us in once we're granted. On a Viewer board
    /// this is how a link-holder with an identity asks to edit.
    pub(crate) fn read_request(&self) -> Option<MeshMsg> {
        if self.recovery_auth_blocked {
            return None;
        }
        if self.mode() == AccessMode::LinkEditor || self.epochs.as_ref().is_some_and(|b| b.holds_latest()) {
            return None;
        }
        self.my_request.clone().map(MeshMsg::Request)
    }

    /// Session start (after `seed`): a restricted founder mints epoch 1. The
    /// announces stay in the book and reach peers via `auth_catchup`.
    pub(crate) fn startup(&mut self) -> Vec<MeshMsg> {
        self.last_mode = self.mode();
        self.maintenance()
    }

    /// Wrap an outgoing write for the mesh: a `SignedSync` if we have an
    /// identity, else a plain `Sync` (open mode) — then, on a restricted board,
    /// sealed under the current epoch. `None` when restricted and we hold no epoch
    /// key yet (the edit stays in the syncer and goes out with our full state once
    /// we're wrapped in), and for anything but a read request while view-only.
    pub(crate) fn sign_mesh(&self, msg: SyncMsg) -> Option<MeshMsg> {
        if self.recovery_auth_blocked {
            return None;
        }
        let msg = self.publishable(msg)?;
        if self.view_only() && !msg.is_read_request() {
            return None;
        }
        let signed = match &self.identity {
            Some(key) => {
                let payload = postcard::to_allocvec(&msg).unwrap_or_default();
                MeshMsg::SignedSync(key.sign_write(payload))
            }
            None => MeshMsg::Sync(msg),
        };
        if self.mode().seals_content() {
            self.epochs.as_ref()?.seal(&signed, &self.trust)
        } else {
            Some(signed)
        }
    }

    /// [`sign_mesh`](Self::sign_mesh) for a LOCAL edit: when it can't go out (restricted,
    /// and no epoch key yet, or the epoch we hold isn't the latest one / still wraps
    /// a revoked device — see `EpochBook::can_seal`), say
    /// so once — the edit stays in the syncer and goes out with our full state when
    /// a (new) epoch key arrives.
    pub(crate) fn sign_local(&mut self, msg: SyncMsg) -> Option<MeshMsg> {
        if self.view_only() {
            if !std::mem::replace(&mut self.warned_view_only, true) {
                eprintln!("[access] this board is view-only for this device (anyone with the link can view; only members edit) — local edits stay on this machine; ask an admin to approve this device to edit");
            }
            return None;
        }
        let out = self.sign_mesh(msg);
        if out.is_some() || !self.mode().seals_content() {
            return out;
        }
        if self.epoch_held().is_none() {
            if !self.warned_keyless {
                self.warned_keyless = true;
                eprintln!(
                    "[epoch] no read key yet — local edits are held until an admin wraps this device in (is the board --restricted?)"
                );
            }
        } else if self.stale_epoch_reported.insert(self.epoch_held().unwrap_or(0)) {
            eprintln!("[epoch] local edits are held until this device holds the current epoch key (a device was removed, or our wrap for a new epoch is still coming)");
        }
        out
    }

    /// Accept one content message (`Sync` / `SignedSync`, already opened if it
    /// arrived sealed) through the write gate (`AccessMode::admit`): a signed write
    /// whose signature doesn't verify is dropped; `Apply` applies + persists it;
    /// `ReadOnly` (a link-holder's read request on a Viewer board) is answered without
    /// trusting what it claims to hold; anything else is dropped. Returns replies
    /// already wrapped for the wire.
    fn apply_content(&mut self, msg: MeshMsg, dir: &Path) -> Outbound {
        let (inner, writer, author) = match msg {
            MeshMsg::Sync(s) => (s, Writer::Unsigned, None),
            MeshMsg::SignedSync(sw) => {
                let Some(author) = sw.author_verified() else { return Outbound::default() };
                let Ok(m) = postcard::from_bytes::<SyncMsg>(&sw.payload) else { return Outbound::default() };
                (m, Writer::Signed { authorized: self.trust.is_authorized(&author) }, Some(author))
            }
            _ => return Outbound::default(),
        };
        let defer = self.view_only();
        self.syncer.set_defer_conflicts(defer);
        match self.mode().admit(&inner, writer) {
            Admit::Drop => Outbound::default(),
            Admit::ReadOnly => {
                let Some(inner) = self.publishable(inner) else { return Outbound::default() };
                let view_only = self.view_only();
                let hello = self.syncer.compare_hello(&inner).and_then(|c| c.from_reader(view_only));
                let replies = match &inner {
                    SyncMsg::Resync { path } if valid_text_path(path) => self.syncer.current_path_reply(path),
                    _ => self.syncer.receive_untrusted_read(inner).replies,
                };
                let (swarm_keys, swarm) = replies
                    .into_iter()
                    .filter_map(|r| {
                        let key = riftpipe_core::sync::outqueue::coalesce_key(&r);
                        self.sign_mesh(r).map(|m| (key, m))
                    })
                    .unzip();
                Outbound { swarm, swarm_keys, hello, author }
            }
            Admit::Apply => {
                let mut ob = self.apply_admitted(inner, dir);
                ob.author = author;
                ob
            }
        }
    }

    /// Apply + persist one admitted content message; replies wrapped for the wire.
    fn apply_admitted(&mut self, inner: SyncMsg, dir: &Path) -> Outbound {
        let hello = match &inner {
            SyncMsg::Hello { versions, lww_versions } => self
                .publishable(SyncMsg::Hello { versions: versions.clone(), lww_versions: lww_versions.clone() })
                .and_then(|m| self.syncer.compare_hello(&m)),
            _ => None,
        };
        let (swarm_keys, swarm) = self
            .apply_and_persist(inner, dir)
            .into_iter()
            .filter_map(|r| {
                let key = riftpipe_core::sync::outqueue::coalesce_key(&r);
                self.sign_mesh(r).map(|m| (key, m))
            })
            .unzip();
        Outbound { swarm, swarm_keys, hello, author: None }
    }

    /// Auth-aware receive for every mesh message the driver doesn't handle itself
    /// (`Trust` / `Epoch` / `Request` / `Sealed` / `Sync` / `SignedSync`). On a
    /// restricted board, reads are epoch-gated: only `Sealed` content is accepted,
    /// and only if we hold its epoch key. Returns messages to broadcast, already
    /// wrapped for the wire. `Presence`/`Version`/`Chunk` are handled by the driver.
    /// Persists auth-state changes before returning (so before anything is broadcast).
    pub(crate) fn authorize_and_apply(&mut self, msg: MeshMsg, dir: &Path) -> Outbound {
        if self.recovery_auth_blocked {
            return Outbound::default(); // the control tick retries the exact durable revoke first
        }
        let out = self.route(msg, dir);
        self.save_auth(dir);
        out
    }

    /// [`authorize_and_apply`](Self::authorize_and_apply) without the persist step.
    fn route(&mut self, msg: MeshMsg, dir: &Path) -> Outbound {
        match msg {
            MeshMsg::Trust(e) => {
                let (was_authorized, was_held) = (self.me_authorized(), self.writes_held());
                self.add_trust(e);
                let mut out = self.after_trust_change(dir, was_held);
                // Just approved but keyless: announce ourselves so an Admin wraps us in
                // (mirrors the browser's `accept(Trust)`).
                if !was_authorized && self.me_authorized() {
                    let role = self.device_id().and_then(|id| self.trust.role(&id)).map_or("member", role_str);
                    eprintln!("[auth] this device is authorized ({role})");
                    out.extend(self.read_request());
                }
                Outbound::swarm(out)
            }
            MeshMsg::Epoch(a) => {
                let was_held = self.writes_held();
                let Some(book) = self.epochs.as_mut() else { return Outbound::default() };
                let ing = book.ingest(a, &self.trust);
                Outbound::swarm(self.epoch_followups(ing, dir, was_held))
            }
            MeshMsg::Request(req) => {
                let requester = req.verify().then_some(req.device_id);
                self.ingest_request(req, dir);
                let mut out = self.maintenance();
                if let Some(requester) = requester {
                    out.extend(self.auth_resend(requester));
                }
                Outbound::swarm(out)
            }
            MeshMsg::Sealed(s) => {
                // Sealed content opens in any mode, so writes sealed before a switch
                // away from Restricted still land.
                let Some(book) = self.epochs.as_mut() else {
                    if !self.warned_restricted {
                        self.warned_restricted = true;
                        eprintln!("[epoch] this board is restricted — rejoin with --restricted to request access");
                    }
                    return Outbound::default();
                };
                match book.open(s) {
                    Ok(inner) => {
                        // Sealed content on a board we think is open: its author missed
                        // the switch away from Restricted (or we missed one back to it).
                        let repair = if self.mode().seals_content() { Vec::new() } else { self.access_repair(&inner) };
                        let mut out = self.apply_content(inner, dir);
                        out.swarm.extend(repair);
                        out
                    }
                    Err(OpenError::NoKey { seq }) => {
                        if self.no_key_reported.insert(seq) {
                            eprintln!("[epoch] dropped content sealed under epoch {seq} (no key)");
                        }
                        Outbound::default()
                    }
                    Err(OpenError::Invalid) => Outbound::default(),
                }
            }
            // Restricted: content travels sealed only — an unsealed write is dropped. If an
            // authorized member sent it, it missed the switch to Restricted and is leaking
            // unsealed content to link-holders: re-send it the board's access setting.
            MeshMsg::Sync(_) | MeshMsg::SignedSync(_) if self.mode().seals_content() => {
                Outbound::swarm(self.access_repair(&msg))
            }
            MeshMsg::Sync(_) | MeshMsg::SignedSync(_) => self.apply_content(msg, dir),
            MeshMsg::InboxOverflow { by, sig } => {
                if let Some(board_topic) = self.board {
                    if verify_inbox_overflow(&board_topic, &by, &sig, &self.trust) {
                        self.inbox_overflow = true;
                    }
                }
                Outbound::default()
            }
            _ => Outbound::default(), // Presence/Version/Chunk not routed here
        }
    }

    /// A signed join request arrived: teach the epoch book the device's wrap key
    /// (an already-granted device gets wrapped in by `maintenance`), and — if the
    /// device isn't authorized yet — keep it in the request list (one entry per
    /// device, capped at [`REQUEST_INBOX_CAP`]) and report it.
    fn ingest_request(&mut self, req: JoinRequest, dir: &Path) {
        let Some(book) = self.epochs.as_mut() else { return };
        // Byte cap + canonical form first: an oversized name costs nothing, and
        // the displayed name is exactly the signed one (see `is_canonical_name`).
        if !is_canonical_name(&req.name) {
            if !self.warned_bad_name {
                self.warned_bad_name = true;
                eprintln!(
                    "[auth] ignoring a join request whose name isn't canonical (over {NAME_MAX_BYTES} bytes, \
                     untrimmed, or with control/format characters) — device {}",
                    hex32(&req.device_id)
                );
            }
            return;
        }
        if !book.learn_request(&req) {
            return;
        }
        if self.trust.is_authorized(&req.device_id) || Some(req.device_id) == self.device_id() {
            return;
        }
        let full = self.requests.len() >= REQUEST_INBOX_CAP;
        if let Some(i) = self.requests.iter().position(|r| r.request.device_id == req.device_id) {
            let old = &self.requests[i].request;
            // While full, an entry can't be re-signed either: that would let a
            // device already in a full list re-grind its safety code to match a
            // request that was dropped.
            if (old.name != req.name || old.enc_pub != req.enc_pub) && !full {
                let pending = PendingRequest { safety: req.safety_code(), request: req };
                self.report_request(&pending, dir);
                self.requests[i] = pending;
                self.request_received_ms.entry(self.requests[i].request.device_id).or_insert_with(now_ms);
            }
            return;
        }
        if full {
            self.inbox_overflow = true;
            if !self.warned_inbox_full {
                self.warned_inbox_full = true;
                eprintln!(
                    "[auth] request inbox full ({REQUEST_INBOX_CAP}) — ignoring new requests; \
                     approve by device id from now on (safety codes can't be trusted to pick one)"
                );
            }
            return;
        }
        let dev = req.device_id;
        let pending = PendingRequest { safety: req.safety_code(), request: req };
        self.report_request(&pending, dir);
        self.request_received_ms.insert(dev, now_ms());
        self.requests.push(pending);
    }

    /// Server-mode bounded `JoinRequest` deposit: enforces at most
    /// [`WAKE_DEPOSIT_CAP_PER_SESSION`] (4) new deposits per wake session and
    /// [`WAKE_DEPOSIT_CAP_PER_CALLER`] (1) per caller `EndpointId` per wake before
    /// delegating to [`ingest_request`](Self::ingest_request). Sets `inbox_overflow = true`
    /// on a full inbox and clears it only when `self.requests` becomes empty.
    pub fn ingest_request_limited(
        &mut self,
        req: JoinRequest,
        from_endpoint: [u8; 32],
        dir: &Path,
        wake_deposits: &mut HashMap<[u8; 32], usize>,
        total_deposits: &mut usize,
    ) {
        if self.epochs.is_none() || !is_canonical_name(&req.name) || !req.verify() {
            return;
        }
        // Authorized peers (or self) never consume an unapproved join-request deposit slot,
        // though we still let `ingest_request` teach the epoch book their wrap key.
        if self.trust.is_authorized(&req.device_id) || Some(req.device_id) == self.device_id() {
            self.ingest_request(req, dir);
            return;
        }
        if self.requests.iter().any(|r| r.request.device_id == req.device_id) {
            self.ingest_request(req, dir);
            return;
        }
        let caller_count = wake_deposits.get(&from_endpoint).copied().unwrap_or(0);
        if *total_deposits >= WAKE_DEPOSIT_CAP_PER_SESSION
            || caller_count >= WAKE_DEPOSIT_CAP_PER_CALLER
        {
            return;
        }
        let before_len = self.requests.len();
        let was_full = before_len >= REQUEST_INBOX_CAP;
        self.ingest_request(req, dir);
        if self.requests.len() > before_len || was_full {
            *total_deposits += 1;
            *wake_deposits.entry(from_endpoint).or_insert(0) += 1;
        }
        if self.requests.is_empty() {
            self.inbox_overflow = false;
        }
    }

    /// The `access-request` breadcrumb, plus how to approve it when we're an Admin.
    fn report_request(&self, pending: &PendingRequest, dir: &Path) {
        let (req, safety) = (&pending.request, &pending.safety);
        let name = serde_json::to_string(&clean_name(&req.name)).unwrap_or_default();
        eprintln!("[auth] access-request device={} safety={safety} name={name}", hex32(&req.device_id));
        let admin = self.device_id().is_some_and(|me| self.trust.role(&me) == Some(Role::Admin));
        if admin {
            eprintln!("[auth]   approve with: riftpipe approve {} {}", dir.display(), safety.replace(' ', ""));
            if self.mode() == AccessMode::LinkViewer {
                eprintln!("[auth]   (approving publishes any edits it made while view-only)");
            }
        }
    }

    /// The trust log changed: announces deferred for an unknown signer may now
    /// apply, an Admin may need to rotate (a revoke) or wrap (a grant), and the
    /// access dial may have moved.
    /// `was_held`: writes were held ([`writes_held`](Self::writes_held)) before the change.
    fn after_trust_change(&mut self, dir: &Path, was_held: bool) -> Vec<MeshMsg> {
        let changed = self.note_mode_change();
        let mut out = match self.epochs.as_mut() {
            Some(book) => {
                let ing = book.retry_pending(&self.trust);
                self.epoch_followups(ing, dir, was_held)
            }
            None => Vec::new(),
        };
        // The dial moved: our whole tree, wrapped for the new mode — newly admitted readers
        // catch up at once, and peers that missed the switch are repaired.
        if changed && !self.view_only() {
            out.extend(self.sealed_full_state());
        }
        out
    }

    /// Are our writes held back right now (restricted, and `EpochBook::can_seal`
    /// says no: no key, the epoch we hold isn't the latest, or it still wraps a
    /// revoked device — or view-only on a Viewer board)?
    fn writes_held(&self) -> bool {
        (self.mode().seals_content() && !self.epochs.as_ref().is_some_and(|b| b.can_seal(&self.trust))) || self.view_only()
    }

    /// Act on what accepting announce(s) changed: report an epoch we're not wrapped
    /// into, apply content that was parked for a newly-held key, broadcast our full
    /// state on any newly-held key (it carries edits held back while keyless or
    /// while our latest epoch still wrapped a revoked device), then run Admin
    /// maintenance.
    fn epoch_followups(&mut self, ing: Ingested, dir: &Path, was_held: bool) -> Vec<MeshMsg> {
        let mut out = Vec::new();
        if let Some(seq) = ing.unheld {
            eprintln!("[epoch] no key for epoch {seq} — this device is not wrapped in (revoked, or not yet approved)");
        }
        if let Some(seq) = ing.held {
            eprintln!("[epoch] holding epoch {seq} — new content is sealed under it");
        }
        for m in ing.released {
            out.extend(self.apply_content(m, dir).swarm);
        }
        if ing.gained_first_key {
            let n = self.epoch_held().unwrap_or(0);
            eprintln!("[epoch] read key acquired (epoch {n})");
        }
        // Writes held back go out once the hold lifts: a newly-held epoch (edits
        // made while keyless, or between a revoke and its rotation), or a trust
        // change without a new key (e.g. the revoked device was re-granted).
        if ing.held.is_some() || (was_held && !self.writes_held()) {
            out.extend(self.sealed_full_state());
        }
        out.extend(self.maintenance());
        out
    }

    /// Admin housekeeping on a claimed board, any access mode (see
    /// `EpochBook::maintain`): mint epoch 1 as founder, rotate away from a revoked
    /// device, add-wrap newly authorized devices. After an add-wrap our full state goes
    /// out (sealed on a restricted board), so the newcomer catches up.
    pub(crate) fn maintenance(&mut self) -> Vec<MeshMsg> {
        if self.recovery_auth_blocked || self.trust.founder().is_none() {
            return Vec::new();
        }
        let (Some(key), Some(book)) = (self.identity.as_ref(), self.epochs.as_mut()) else {
            return Vec::new();
        };
        let m = book.maintain(key, &self.trust);
        if let Some((seq, n)) = m.rotated {
            eprintln!("[epoch] rotated to epoch {seq} — {n} device(s) wrapped in");
        }
        if m.added > 0 {
            eprintln!("[epoch] wrapped the current epoch to {} more device(s)", m.added);
        }
        let mut out: Vec<MeshMsg> = m.announces.into_iter().map(MeshMsg::Epoch).collect();
        if m.added > 0 {
            out.extend(self.sealed_full_state());
        }
        out
    }

    /// Our whole tree, wrapped for the wire (sealed on a restricted board; nothing while view-only).
    fn sealed_full_state(&self) -> Vec<MeshMsg> {
        self.full_state().into_iter().filter_map(|s| self.sign_mesh(s)).collect()
    }

    /// Admin action on a live board: sign a `Revoke` for `id`, apply it, and run
    /// the follow-ups (on a restricted board: rotate to a new epoch the revoked
    /// device isn't wrapped into). Returns everything to broadcast.
    pub(crate) fn revoke_device(&mut self, id: [u8; 32], dir: &Path) -> Vec<MeshMsg> {
        if self.recovery_auth_blocked {
            return self.retry_revokes(dir); // do not sign a second entry after uncertain preparation
        }
        let entry = {
            let Some(key) = self.identity.as_ref() else {
                eprintln!("[auth] revoke ignored: no device identity (not --restricted)");
                return Vec::new();
            };
            if self.trust.role(&key.id()) != Some(Role::Admin) {
                eprintln!("[auth] revoke ignored: this device is not an Admin");
                return Vec::new();
            }
            if self.trust.founder() == Some(id) {
                eprintln!("[auth] revoke ignored: the founder can't be revoked");
                return Vec::new();
            }
            key.revoke(id, rand::random::<[u8; 16]>())
        };
        if let Err(e) = self.prepare_revoke(dir, RevokeIntent::new(entry, self.syncer.snapshot_revoked(id))) {
            eprintln!("[auth] revoke of {} not confirmed: {e} — nothing was sent", hex32(&id));
            return Vec::new();
        }
        #[cfg(test)]
        if self.stop_revoke_at(RevokeStop::AfterIntent) {
            return Vec::new();
        }
        self.retry_revokes(dir)
    }

    /// Claim an unclaimed board as its creator (`claim` / `claim --force`): signs
    /// `BoundGenesis { delegation: None }` (or legacy `Genesis`), enables high-water
    /// auth-mark tracking, mints epoch 1, and persists `auth.state` + `auth_mark`.
    pub fn claim_self(&mut self, dir: &Path) -> Vec<MeshMsg> {
        if self.recovery_auth_blocked || self.trust.founder().is_some() {
            return Vec::new();
        }
        let Some(genesis) = self.make_genesis(None) else {
            return Vec::new();
        };
        if !self.add_trust(genesis.clone()) {
            return Vec::new();
        }
        self.track_auth_mark();
        let mut out = vec![MeshMsg::Trust(genesis)];
        out.extend(self.startup());
        self.save_auth(dir);
        out
    }

    /// Hold the directory lock across auth restore, startup actions and the mesh loop.
    pub fn lock_mesh_tree(&mut self, dir: &Path) -> std::io::Result<()> {
        if self.mesh_lock.is_none() {
            self.mesh_lock = Some(super::control::lock_peer(dir)
                .ok_or_else(|| recovery::storage_error(format!("cannot lock mesh tree {}", dir.display())))?);
        }
        Ok(())
    }

    /// Open a checkout namespace under the shared writer lock, before reading or advertising it.
    pub fn lock_recovery_namespace(&mut self, dir: &Path) -> std::io::Result<()> {
        self.lock_mesh_tree(dir)?;
        recovery::check_other_namespaces(&dir.join(SYNC_DIR), Some(&self.records_dir(dir)))?;
        self.lock_late(dir)
    }

    pub(crate) fn mesh_status_lock(&self) -> std::io::Result<Option<std::fs::File>> {
        self.mesh_lock.as_ref().map(std::fs::File::try_clone).transpose()
    }

    fn load_recovery(&self, dir: &Path) -> std::io::Result<RecoveryState> {
        #[cfg(test)]
        self.text.journal_loads.set(self.text.journal_loads.get() + 1);
        recovery::load(&self.records_dir(dir), self.board.unwrap_or_default(), self.device_id().unwrap_or_default())
    }

    fn prepare_revoke(&mut self, dir: &Path, intent: RevokeIntent) -> std::io::Result<()> {
        let Some(binding) = self.binding else {
            return Err(recovery::storage_error("no board bound for revoke recovery"));
        };
        let board = binding.topic;
        self.lock_mesh_tree(dir)?;
        self.lock_late(dir)?;
        self.save_auth(dir);
        if self.auth_counts() != self.auth_saved {
            return Err(recovery::storage_error("could not confirm earlier trust changes before revoke"));
        }
        let key = self.identity.as_ref().ok_or_else(|| recovery::storage_error("no identity for revoke recovery"))?;
        let auth = match auth_store::load(&auth_store::auth_path(dir, &board), &board, key) {
            auth_store::Loaded::Found(auth) => auth,
            auth_store::Loaded::Absent => return Err(recovery::storage_error("authoritative auth state is missing")),
            auth_store::Loaded::Corrupt(e) => return Err(recovery::storage_error(e)),
        };
        let mut authoritative = TrustLog::new();
        authoritative.set_board(binding);
        for entry in auth.trust {
            authoritative.apply(entry);
        }
        if authoritative.role(&key.id()) != Some(Role::Admin) {
            return Err(recovery::storage_error("authoritative trust does not confirm the Admin"));
        }
        self.recovery_auth_blocked = true;
        let mut state = self.load_recovery(dir)?;
        state.prepare_revoke(intent, &authoritative).map_err(recovery::storage_error)?;
        recovery::save(&self.records_dir(dir), &state)
    }

    fn finish_revoke(&mut self, dir: &Path, state: &mut RecoveryState) -> std::io::Result<()> {
        let Some(intent) = state.prepared_revoke().cloned() else { return Ok(()) };
        self.recovery_auth_blocked = true;
        #[cfg(test)]
        if self.stop_revoke_at(RevokeStop::AuthWrite) {
            return Err(recovery::storage_error("injected auth write failure"));
        }
        let (Some(board), Some(key)) = (self.board, self.identity.as_ref()) else {
            return Err(recovery::storage_error("auth store is not bound"));
        };
        let auth_path = auth_store::auth_path(dir, &board);
        let auth_id = auth_store::trust_id(&intent.entry);
        let stored = match auth_store::load(&auth_path, &board, key) {
            auth_store::Loaded::Found(s) => s.trust.iter().any(|e| auth_store::trust_id(e) == auth_id),
            auth_store::Loaded::Corrupt(e) => return Err(recovery::storage_error(e)),
            auth_store::Loaded::Absent => false,
        };
        if !stored && self.trust.role(&key.id()) != Some(Role::Admin) {
            return Err(recovery::storage_error("cannot confirm the prepared revoke's Admin in auth state"));
        }
        // Repeat the checked write on an ambiguous result, using the same signed entry.
        self.write_auth(dir, Some(&intent.entry))
            .ok_or_else(|| recovery::storage_error("auth store is not bound"))??;
        if !matches!(auth_store::load(&auth_path, &board, key), auth_store::Loaded::Found(s)
            if s.trust.iter().any(|e| auth_store::trust_id(e) == auth_id))
        {
            return Err(recovery::storage_error("auth store did not confirm the exact revoke"));
        }
        #[cfg(test)]
        if self.stop_revoke_at(RevokeStop::AfterAuth) {
            return Err(recovery::storage_error("stopped after auth write"));
        }
        state.finish_revoke(intent.id).map_err(recovery::storage_error)?;
        recovery::save(&self.records_dir(dir), state)
    }

    /// Startup calls this before grants, access settings, maintenance or catch-up.
    pub fn recover_auth(&mut self, dir: &Path) -> std::io::Result<()> {
        self.lock_recovery_namespace(dir)?;
        if self.identity.is_none() || self.board.is_none() {
            return Ok(());
        }
        let was_blocked = self.recovery_auth_blocked;
        self.recovery_auth_blocked = true;
        let mut state = self.load_recovery(dir)?;
        let refresh = was_blocked || state.prepared_revoke().is_some();
        self.finish_revoke(dir, &mut state)?;
        if refresh {
            // Also confirms an ambiguous final journal replacement before resuming.
            recovery::sync_dir(&self.records_dir(dir))?;
        }
        if refresh {
            if let AuthRestore::Rejected(e) = self.restore_auth(dir) {
                return Err(recovery::storage_error(e));
            }
        }
        #[cfg(test)]
        if self.stop_revoke_at(RevokeStop::AfterRefresh) {
            return Err(recovery::storage_error("injected failure after auth refresh"));
        }
        self.drop_regranted_cuts(dir)?;
        self.recovery_auth_blocked = false;
        Ok(())
    }

    pub(crate) fn auth_recovery_blocked(&self) -> bool {
        self.recovery_auth_blocked
    }

    /// Hold auth as an unfinished revoke does, without one (tests of what a blocked peer sends).
    #[cfg(test)]
    pub(crate) fn block_auth_for_test(&mut self) {
        self.recovery_auth_blocked = true;
    }

    pub(crate) fn retry_revokes(&mut self, dir: &Path) -> Vec<MeshMsg> {
        if !self.recovery_auth_blocked {
            return Vec::new();
        }
        let current = (self.trust_entries.len(), self.writes_held());
        self.revoke_publication.get_or_insert(current);
        if let Err(e) = self.recover_auth(dir) {
            eprintln!("[auth] pending revoke under {}: {e} — withholding sends and retrying", dir.display());
            return Vec::new();
        }
        let (before, was_held) = self.revoke_publication.take().expect("saved publication position");
        if self.trust_entries.len() == before {
            return Vec::new();
        }
        let mut out: Vec<_> = self.trust_entries[before..].iter().cloned().map(MeshMsg::Trust).collect();
        out.extend(self.after_trust_change(dir, was_held));
        self.save_auth(dir);
        out
    }

    #[cfg(test)]
    fn stop_revoke_at(&mut self, stop: RevokeStop) -> bool {
        if self.revoke_stop == Some(stop) {
            self.revoke_stop = None;
            true
        } else {
            false
        }
    }

    /// Admin action on a live board: grant `id` as a Member and run the follow-ups
    /// (on a restricted board: wrap it into the current epoch once its request is
    /// known). Returns everything to broadcast.
    pub(crate) fn grant_device(&mut self, id: [u8; 32], dir: &Path) -> Vec<MeshMsg> {
        if self.recovery_auth_blocked {
            return Vec::new();
        }
        let entry = {
            let Some(key) = self.identity.as_ref() else {
                eprintln!("[auth] grant ignored: no device identity (not --restricted)");
                return Vec::new();
            };
            if self.trust.role(&key.id()) != Some(Role::Admin) {
                eprintln!("[auth] grant ignored: this device is not an Admin");
                return Vec::new();
            }
            if self.trust.founder() == Some(id) {
                eprintln!("[auth] grant ignored: the founder is already the owner");
                return Vec::new();
            }
            key.grant(id, Role::Member, rand::random::<[u8; 16]>())
        };
        let was_held = self.writes_held();
        self.add_trust(entry.clone());
        eprintln!("[auth] granted device {} (Member)", hex32(&id));
        let mut out = vec![MeshMsg::Trust(entry)];
        out.extend(self.after_trust_change(dir, was_held));
        self.save_auth(dir);
        out
    }

    /// Admin action (`riftpipe access <dir> <mode>`, `connect --accept --access`): sign an
    /// `Access` entry moving the general-access dial to `mode`, persist it before applying
    /// (like a revoke), apply it and run the follow-ups (full state for the new mode). Entering
    /// `Restricted` from a link mode also rotates the epoch key. Returns what to broadcast.
    pub fn set_access(&mut self, mode: AccessMode, dir: &Path) -> Vec<MeshMsg> {
        if self.recovery_auth_blocked {
            return Vec::new();
        }
        let entry = {
            let Some(key) = self.identity.as_ref() else {
                eprintln!("[access] change ignored: no device identity (start with --restricted or --access)");
                return Vec::new();
            };
            if self.trust.role(&key.id()) != Some(Role::Admin) {
                eprintln!("[access] change ignored: this device is not an Admin");
                return Vec::new();
            }
            if self.mode() == mode {
                eprintln!("[access] already {}", mode.as_str());
                return Vec::new();
            }
            let Some(clock) = self.trust.next_access_clock() else {
                eprintln!("[access] change ignored: the winning access setting's clock is exhausted — revoke the Admin that set it");
                return Vec::new();
            };
            key.set_access(mode, clock, rand::random::<[u8; 16]>())
        };
        if let Some(Err(e)) = self.write_auth(dir, Some(&entry)) {
            eprintln!(
                "[access] change to {} aborted: persisting it under {} failed ({e}) — nothing was applied or sent",
                mode.as_str(),
                dir.display()
            );
            return Vec::new();
        }
        let (was_held, old) = (self.writes_held(), self.mode());
        self.add_trust(entry.clone());
        let mut out = vec![MeshMsg::Trust(entry)];
        if old != AccessMode::Restricted && mode == AccessMode::Restricted {
            if let (Some(key), Some(book)) = (self.identity.as_ref(), self.epochs.as_mut()) {
                if let Some(a) = book.rotate(key, &self.trust) {
                    eprintln!(
                        "[epoch] rotated to epoch {} for the switch to restricted — {} device(s) wrapped in",
                        a.seq,
                        a.wraps.len()
                    );
                    out.push(MeshMsg::Epoch(a));
                }
            }
        }
        out.extend(self.after_trust_change(dir, was_held));
        self.save_auth(dir);
        out
    }

    /// Admin action (`riftpipe approve`): grant a device that has a request waiting.
    /// Unlike [`grant_device`](Self::grant_device) it refuses an id with no pending
    /// request, so a stale or mistyped approve can't authorize an arbitrary device.
    /// The wrap follows via maintenance — the request already taught the book the
    /// device's key.
    pub fn approve_request(&mut self, id: [u8; 32], dir: &Path) -> Vec<MeshMsg> {
        if !self.device_id().is_some_and(|me| self.trust.role(&me) == Some(Role::Admin)) {
            eprintln!("[auth] approve ignored: this device is not an Admin — run `riftpipe approve` on an Admin's dir");
            return Vec::new();
        }
        let Some(req) = self.requests.iter().find(|r| r.request.device_id == id).map(|r| &r.request) else {
            eprintln!(
                "[auth] approve ignored: no pending request from {} — `riftpipe grant {} <device-id>` authorizes a device by id",
                hex32(&id),
                dir.display()
            );
            return Vec::new();
        };
        let name = serde_json::to_string(&clean_name(&req.name)).unwrap_or_default();
        eprintln!("[auth] approving request from {name} device={}", hex32(&id));
        self.grant_device(id, dir)
    }

    /// Machine-local snapshot of this peer's auth state for `.riftpipe-auth.json`
    /// (ids, names, roles, safety codes — never keys). `None` without an identity.
    pub fn auth_state_json(&self) -> Option<serde_json::Value> {
        let me = self.device_id()?;
        let book = self.epochs.as_ref()?;
        let founder = self.trust.founder();
        let members: Vec<serde_json::Value> = self
            .trust
            .devices()
            .into_iter()
            .map(|(device, role)| {
                serde_json::json!({
                    "device": hex32(&device),
                    "role": role_str(role),
                    "founder": founder == Some(device),
                    "me": device == me,
                })
            })
            .collect();
        let requests: Vec<serde_json::Value> = self
            .requests
            .iter()
            .map(|r| {
                serde_json::json!({
                    "device": hex32(&r.request.device_id),
                    "name": clean_name(&r.request.name),
                    "safety": r.safety,
                })
            })
            .collect();
        let my_request = self
            .my_request
            .as_ref()
            .filter(|_| self.mode() != AccessMode::LinkEditor && !self.me_authorized())
            .map(|r| serde_json::json!({ "name": r.name, "safety": r.safety_code() }));
        Some(serde_json::json!({
            "version": 1,
            "device": hex32(&me),
            "restricted": self.mode().seals_content(),
            "access": self.mode().as_str(),
            "canWrite": self.mode() == AccessMode::LinkEditor || self.me_authorized(),
            "role": self.trust.role(&me).map(role_str),
            "founder": founder.map(|f| hex32(&f)),
            "epoch": self.epoch_held().unwrap_or(0),
            "canRead": !self.mode().seals_content() || book.holds_latest(),
            "members": members,
            "requests": requests,
            "inboxOverflow": self.inbox_overflow,
            "myRequest": my_request,
        }))
    }

    /// The push decision for one local file, shared by every driver (link +
    /// mesh): skip dot-paths, non-files, and content whose hash we've already
    /// pushed or persisted; otherwise record the hash and produce the outgoing
    /// message (`.wal` → its new frames, `.md` → text CRDT, `.png` → tile image, else LWW
    /// stamped with wall-clock ms). A `.wal` file with raw (unframed) lines is rewritten
    /// with them framed.
    pub(crate) fn local_change(&mut self, path: &Path, dir: &Path) -> Option<SyncMsg> {
        self.local_changes(path, dir).into_iter().next()
    }

    /// [`local_change`](Self::local_change) with every message it produces — a big image push
    /// is several patches. Drivers send all of them.
    pub(crate) fn local_changes(&mut self, path: &Path, dir: &Path) -> Vec<SyncMsg> {
        let Some(rel) = rel_of(path, dir) else { return Vec::new() };
        if self.held_checkout_alias(dir, &rel)
            || (self.text.unknown && !is_text_path(&rel) && self.text.blocks(&rel))
        {
            return Vec::new();
        }
        if is_text_path(&rel) {
            return if valid_text_path(&rel) { self.local_text_change(dir, &rel) } else { Vec::new() };
        }
        if !path.is_file() {
            return Vec::new();
        }
        let Ok(bytes) = std::fs::read(path) else { return Vec::new() };
        let hash = *blake3::hash(&bytes).as_bytes();
        // Same content we last pushed or persisted (remote-write echo / no-op event).
        if self.seen.get(&rel) == Some(&hash) {
            return Vec::new();
        }
        // A local edit of a file whose remote delete is still being retried: the edit wins, so
        // the retry must never remove it.
        self.failed_removes.remove(&rel);
        if is_wal_path(&rel) {
            if self.failed_writes.contains(&rel) {
                return self.write_wal_merged(dir, rel).into_iter().collect();
            }
            let Ok(text) = String::from_utf8(bytes) else {
                eprintln!("[tree] {rel}: a .wal log must be UTF-8 lines — ignored");
                self.seen.insert(rel, hash);
                return Vec::new();
            };
            let obs = self.syncer.wal_observe(&rel, &text);
            if obs.rejected > 0 {
                eprintln!(
                    "[tree] {rel}: dropped {} line(s) over {} bytes",
                    obs.rejected,
                    riftpipe_core::file_types::wal::WAL_MAX_PAYLOAD
                );
            }
            if obs.junk > 0 {
                eprintln!(
                    "[tree] {rel}: dropped {} malformed @ line(s) — escape a payload starting with @ as \\@",
                    obs.junk
                );
            }
            if obs.rewrite {
                self.write_wal_file(dir, &rel, obs.text);
            } else {
                self.seen.insert(rel.clone(), hash);
            }
            self.save_record(dir, &rel); // durable() is None for .wal: drops any pre-v7 record
            return obs.msg.into_iter().collect();
        }
        self.failed_writes.remove(&rel);
        let mut write_back = None;
        let msgs = if riftpipe_core::sync::is_image_path(&rel) {
            let out = self.syncer.local_image_outcome(&rel, &bytes);
            self.note_decodable(&rel, !(out.undecodable && !bytes.is_empty()));
            write_back = out.write_back;
            out.msgs
        } else {
            vec![self.syncer.local_lww(&rel, bytes, now_ms())]
        };
        self.seen.insert(rel.clone(), hash);
        self.save_record(dir, &rel);
        if let Some(merged) = write_back {
            // A stale copy (it predates tiles a peer's merge replaced): those tiles weren't taken
            // as edits — put the merged image back on disk.
            eprintln!("[tree] {rel}: kept tiles merged from peers over an older copy");
            self.write_merged(dir, rel.clone(), merged);
        }
        msgs
    }

    /// Track whether `rel`'s file is a decodable PNG, warning on each change.
    fn note_decodable(&mut self, rel: &str, decodable: bool) {
        if decodable {
            if self.undecodable.remove(rel) {
                eprintln!("[tree] {rel}: a decodable PNG again — syncing");
            }
        } else if self.undecodable.insert(rel.to_string()) {
            eprintln!(
                "[tree] {rel}: not a decodable PNG (≤16384 px a side, ≤16.7 MP, not animated) — not synced; \
                 peers' edits won't overwrite it until it decodes again"
            );
        }
    }

    /// Where this tree's durable records live under `dir`.
    fn records_dir(&self, dir: &Path) -> PathBuf {
        match &self.board {
            Some(t) => dir.join(SYNC_DIR).join(t.iter().map(|b| format!("{b:02x}")).collect::<String>()),
            None => dir.join(SYNC_DIR),
        }
    }

    fn lock_late(&mut self, dir: &Path) -> std::io::Result<()> {
        if self.late_lock.is_some() {
            return Ok(());
        }
        self.late_lock = Some(recovery::lock(&self.records_dir(dir))?);
        Ok(())
    }

    // Called only after authoritative auth was loaded or successfully persisted.
    fn drop_regranted_cuts(&mut self, dir: &Path) -> std::io::Result<()> {
        let mut state = self.load_recovery(dir)?;
        let granted: Vec<_> = state.cuts().iter().filter(|(d, _)| self.trust.is_authorized(d))
            .map(|(d, c)| (*d, c.revoke_id)).collect();
        if !granted.is_empty() {
            for (device, id) in granted {
                state.drop_cut(&device, id);
            }
            recovery::save(&self.records_dir(dir), &state)?;
        }
        Ok(())
    }

    fn text_state(&mut self, dir: &Path) -> std::io::Result<RecoveryState> {
        self.text.checkout_root.get_or_insert_with(|| dir.to_path_buf());
        if self.recovery_auth_blocked {
            self.request_rescan();
            return Err(recovery::storage_error("waiting for prepared revoke to resolve"));
        }
        let state = (|| {
            self.lock_late(dir)?;
            let state = self.load_recovery(dir)?;
            let holds = recovery::load_checkout_holds(&self.records_dir(dir))?;
            Ok::<_, std::io::Error>((state, holds))
        })();
        match state {
            Ok((state, holds)) => {
                if std::mem::take(&mut self.text.unknown) {
                    self.text.rescan_records = true;
                    self.request_rescan();
                    self.text.releases += 1;
                }
                self.text.reserved.extend(state.text_intents().keys().cloned());
                self.text.reserved.extend(holds.iter().cloned());
                self.text.checkout_holds = holds;
                Ok(state)
            }
            Err(e) => {
                if !std::mem::replace(&mut self.text.unknown, true) {
                    eprintln!("[recovery] {}: {e} — holding managed text", dir.display());
                }
                Err(e)
            }
        }
    }

    fn held_checkout_alias(&self, dir: &Path, path: &str) -> bool {
        !escapes(path) && !hidden(path) && self.text.blocks_alias(dir, path)
    }

    fn publishable(&self, msg: SyncMsg) -> Option<SyncMsg> {
        msg.without_blocked_paths(|path| self.text.blocks(path))
    }

    fn block_text(&mut self, path: &str, error: std::io::Error) {
        if self.text.blocked.insert(path.to_owned()) {
            eprintln!("[recovery] {path}: {error} — holding this path");
        }
    }

    fn release_text(&mut self, path: &str, mut replies: Vec<SyncMsg>) -> Vec<SyncMsg> {
        let reserved = self.text.reserved.remove(path);
        let blocked = self.text.blocked.remove(path);
        if reserved || blocked {
            self.text.releases += 1;
        }
        if self.text.deferred.remove(path) {
            replies.push(SyncMsg::Resync { path: path.into() });
        }
        replies
    }

    fn retry_text(&mut self, dir: &Path, path: &str, state: &mut RecoveryState) -> std::io::Result<Vec<SyncMsg>> {
        loop {
            if !self.install_text_intent(dir, path, state)? {
                return Ok(Vec::new());
            }
            if self.draft_confirmed_delete(path, state)? {
                continue;
            }
            let mut empty_over_tomb = false;
            if self.text.follow_up.contains(path) {
                // A metadata-only commit did not touch the file. Admit a recreation
                // as a separate intent, without releasing this path between commits.
                let (observed, base, differs) = self.text_observation(dir, path)?;
                empty_over_tomb = observed.as_deref() == Some("") && self.syncer.is_tombstoned(path);
                if differs && !empty_over_tomb {
                    let input = match observed.as_deref() {
                        Some(text) => DraftTextInput::SavedSnapshot(text),
                        None if self.text.confirmed_missing.contains(path) => DraftTextInput::SavedDelete,
                        None => return Err(recovery::storage_error("waiting for confirmed local removal")),
                    };
                    if let TextDraft::Planned(next) = self.plan_text(path, state, base, input)? {
                        self.text.follow_up.remove(path);
                        self.text.drafts.insert(path.into(), *next);
                        continue;
                    }
                }
                if !empty_over_tomb {
                    self.note_installed(path, observed.as_deref());
                }
                self.text.follow_up.remove(path);
            }
            // A revoke can snapshot the old committed view while this merge is
            // blocked. The durable hold survives until this checked scan finds
            // no compensation needed, even across another Finished -> Plan gap.
            if !state.cuts().is_empty() {
                let visible = self.syncer.committed_text_base(path);
                // The normal admission filter uses live trust. A re-grant does not
                // discharge this hold until its cut has been durably removed.
                let draft = self.syncer.draft_text_with_resync(
                    path, visible, DraftTextInput::StartupScan, state.cuts(), self.identity.is_some(), rand::random(),
                    &mut self.rebirths,
                ).map_err(recovery::storage_error)?;
                if let TextDraft::Planned(next) = draft {
                    self.text.drafts.insert(path.into(), *next);
                    continue;
                }
            }
            let records = self.records_dir(dir);
            self.text.complete_checkout_hold(&records, path)?;
            if empty_over_tomb {
                // The intent is durably finished, but the empty file is not a save.
                // Keep publication held without preventing a later valid Restore.
                self.text.reserved.remove(path);
                self.block_text(path, recovery::storage_error("empty checkout over an active tomb"));
                return Ok(Vec::new());
            }
            return Ok(self.release_text(path, self.syncer.current_path_reply(path)));
        }
    }

    fn install_text_intent(&mut self, dir: &Path, path: &str, state: &mut RecoveryState) -> std::io::Result<bool> {
        let records = self.records_dir(dir);
        let record = record_path(&records, path);
        let full = recovery::tree_path(dir, path)?;
        if state.text_intents().contains_key(path) {
            self.text.drafts.remove(path); // the previous intent write may have completed
        } else if let Some(draft) = self.text.drafts.get(path) {
            if draft.cut_updates().iter().any(|(d, u)| state.cuts().get(d).is_none_or(|c| c.revoke_id != u.revoke_id)) {
                self.text.drafts.remove(path);
                self.text.deferred.insert(path.into());
                self.text.follow_up.insert(path.into());
                return Ok(false);
            }
            state.plan(draft.clone()).map_err(recovery::storage_error)?;
            self.text.checkpoint(path, Barrier::WriteIntent)?;
            recovery::save(&records, state)?;
            self.text.drafts.remove(path);
            self.text.reserved.insert(path.into());
            self.text.checkpoint(path, Barrier::Planned)?;
        }
        let was_reserved = self.text.reserved.contains(path);
        let guard = self.late_lock.as_ref().ok_or_else(|| recovery::storage_error("recovery lock not held"))?;
        let fence = ReadyFence::new(guard);
        let committed = self.text.resume(&records, &record, &full, path, state, self.syncer.agent(), &fence)?;
        if let Some(done) = committed {
            self.syncer.import_committed_text(&done.record).map_err(recovery::storage_error)?;
            if let Some(installed) = done.projection {
                self.note_installed(path, installed.text.as_deref());
                if installed.observe_again {
                    self.text.follow_up.insert(path.into());
                }
                if installed.text.is_some() {
                    println!("SYNCED:{path}");
                } else {
                    if !installed.observe_again {
                        prune_empty_dirs(&full, dir);
                    }
                    println!("DELETED:{path}");
                }
            } else {
                self.note_installed(path, None);
                self.text.follow_up.insert(path.into());
            }
        } else if was_reserved {
            // Finish may have replaced the journal but returned an ambiguous sync result.
            recovery::sync_dir(&records)?;
            self.hydrate_text(dir, path, true)?;
            self.text.follow_up.insert(path.into());
        }
        Ok(true)
    }

    fn note_installed(&mut self, path: &str, text: Option<&str>) {
        self.failed_writes.remove(path);
        self.failed_removes.remove(path);
        self.text.confirmed_missing.remove(path);
        if let Some(text) = text {
            self.missing.remove(path);
            self.seen.insert(path.into(), *blake3::hash(text.as_bytes()).as_bytes());
        } else {
            self.seen.remove(path);
        }
    }

    fn hydrate_text(&mut self, dir: &Path, path: &str, finishing: bool) -> std::io::Result<()> {
        match recovery::read_record(&record_path(&self.records_dir(dir), path), path) {
            Lookup::Found(rec) => {
                if !finishing && self.syncer.durable(path).is_some_and(|live| live != rec) {
                    return Err(recovery::storage_error("canonical record contradicts committed history"));
                }
                self.syncer.import_committed_text(&rec).map_err(recovery::storage_error)
            }
            Lookup::Missing if !finishing && self.syncer.durable(path).is_none() => Ok(()),
            Lookup::Missing => Err(recovery::storage_error("committed text record disappeared")),
            Lookup::Unreadable(e) => Err(recovery::storage_error(e)),
        }
    }

    fn plan_text(
        &mut self, path: &str, state: &RecoveryState, visible: VisibleBase, input: DraftTextInput<'_>,
    ) -> std::io::Result<TextDraft> {
        // A live re-grant suppresses new plans immediately; the persisted cut is only dropped
        // after the authoritative auth write. Already durable intents still run to completion.
        let mut cuts = state.cuts().clone();
        cuts.retain(|device, _| !self.trust.is_authorized(device));
        self.syncer.draft_text_with_resync(
            path, visible, input, &cuts, self.identity.is_some(), rand::random(), &mut self.rebirths,
        ).map_err(recovery::storage_error)
    }

    fn draft_text(
        &mut self, dir: &Path, path: &str, state: &mut RecoveryState, visible: VisibleBase, input: DraftTextInput<'_>,
    ) -> std::io::Result<Vec<SyncMsg>> {
        let inbound = matches!(input, DraftTextInput::Admitted(_));
        let delete = matches!(input, DraftTextInput::Admitted(SyncMsg::Delete { .. }));
        match self.plan_text(path, state, visible, input)? {
            TextDraft::Planned(intent) => {
                // An accepted Delete doesn't echo, but a live result reasserts the
                // surviving document after recording the foreign deletion it overruled.
                let may_echo = delete && !matches!(intent.initial().kind, DurableKind::Deleted { .. });
                let ordinary_merge = (inbound && !may_echo && intent.undo().is_empty() && intent.cut_updates().is_empty())
                    .then(|| intent.initial().clone());
                self.text.drafts.insert(path.into(), *intent);
                let replies = self.retry_text(dir, path, state)?;
                if ordinary_merge.is_some() && self.syncer.durable(path) == ordinary_merge {
                    return Ok(replies.into_iter().filter(SyncMsg::is_read_request).collect());
                }
                Ok(replies)
            }
            TextDraft::Unchanged { replies } => Ok(self.release_text(path, replies)),
            TextDraft::CreateUntrackedEmpty | TextDraft::RemoveUntrackedEmpty => {
                Err(recovery::storage_error("native saves are already visible"))
            }
        }
    }

    fn text_observation(&self, dir: &Path, path: &str) -> std::io::Result<(Option<String>, VisibleBase, bool)> {
        let full = recovery::tree_path(dir, path)?;
        let observed = recovery::observed_text(recovery::read_text(&full))?;
        let current = self.syncer.current_path_write(path).change;
        let checkout = match &current {
            Some(Change::Write { bytes, .. }) => Some(bytes.as_slice()),
            _ => None,
        };
        let base = self.syncer.committed_text_base(path);
        if base == VisibleBase::Missing && observed.as_deref() == Some("")
            && self.syncer.durable(path).is_none_or(|record| {
                matches!(record.kind, DurableKind::TextReborn { ops, .. } if ops.is_empty())
            })
        {
            return Ok((observed, VisibleBase::EmptyUntracked, false));
        }
        let differs = observed.as_deref().map(str::as_bytes) != checkout;
        Ok((observed, base, differs))
    }

    fn draft_confirmed_delete(&mut self, path: &str, state: &RecoveryState) -> std::io::Result<bool> {
        if !self.text.confirmed_deletes.contains(path) { return Ok(false); }
        // Exact redo is imported first; use that committed base, not a recreation
        // that may already be visible after the second missing stat.
        let base = self.syncer.committed_text_base(path);
        let draft = self.plan_text(path, state, base, DraftTextInput::SavedDelete)?;
        self.text.confirmed_deletes.remove(path);
        if let TextDraft::Planned(intent) = draft {
            self.text.drafts.insert(path.into(), *intent);
            return Ok(true);
        }
        Ok(false)
    }

    // Observe the user's saved checkout before an inbound mutation, including unreported saves.
    fn observe_text(
        &mut self, dir: &Path, path: &str, state: &mut RecoveryState, startup: bool, incoming_restore: bool,
    ) -> std::io::Result<(Vec<SyncMsg>, TextAdmissionBase)> {
        self.hydrate_text(dir, path, false)?;
        let mut replies = Vec::new();
        if self.draft_confirmed_delete(path, state)? {
            replies.extend(self.retry_text(dir, path, state)?);
        }
        let (observed, mut base, differs) = self.text_observation(dir, path)?;
        if incoming_restore && observed.as_deref() == Some("") && self.syncer.is_tombstoned(path) {
            // Don't submit an empty saved edit over an active tomb. Only a checked
            // metadata Restore can pass; it commits the absence before reobservation.
            return Ok((replies, TextAdmissionBase::EmptyOverTomb));
        }
        let untracked_empty = base == VisibleBase::EmptyUntracked;
        let observed_replies;
        match observed.as_deref() {
            Some(text) if differs => {
                observed_replies = self.draft_text(dir, path, state, base.clone(), DraftTextInput::SavedSnapshot(text))?;
                base = self.syncer.committed_text_base(path);
            }
            None if differs => {
                if !startup && !self.text.confirmed_missing.contains(path) {
                    return Err(recovery::storage_error("waiting for confirmed local removal"));
                }
                observed_replies = self.draft_text(dir, path, state, base, DraftTextInput::SavedDelete)?;
                base = self.syncer.committed_text_base(path);
            }
            _ if startup || self.text.blocked.contains(path) => {
                self.note_installed(path, observed.as_deref());
                observed_replies = self.draft_text(dir, path, state, base.clone(), DraftTextInput::StartupScan)?;
                base = self.syncer.committed_text_base(path);
                if base == VisibleBase::Missing && untracked_empty {
                    base = VisibleBase::EmptyUntracked;
                }
            }
            _ => {
                self.note_installed(path, observed.as_deref());
                observed_replies = self.release_text(path, Vec::new());
            }
        }
        replies.extend(observed_replies);
        Ok((replies, TextAdmissionBase::Observed(base)))
    }

    fn restore_over_empty(
        &mut self, dir: &Path, path: &str, state: &mut RecoveryState, msg: SyncMsg,
    ) -> std::io::Result<Vec<SyncMsg>> {
        let draft = self.plan_text(path, state, VisibleBase::Missing, DraftTextInput::Admitted(msg))?;
        if let TextDraft::Planned(intent) = draft {
            if matches!(&intent.initial().kind, DurableKind::TextReborn { ops, .. } if ops.is_empty()) {
                self.text.drafts.insert(path.into(), *intent);
                return self.retry_text(dir, path, state);
            }
        }
        Err(recovery::storage_error("empty checkout over an active tomb; waiting for a Restore covering the tomb"))
    }

    fn text_busy(&self, path: &str) -> bool {
        self.text.reserved.contains(path) || self.text.drafts.contains_key(path)
    }

    fn local_text_change(&mut self, dir: &Path, path: &str) -> Vec<SyncMsg> {
        self.retry_or_observe_text(dir, path, false)
    }

    fn retry_or_observe_text(&mut self, dir: &Path, path: &str, startup: bool) -> Vec<SyncMsg> {
        let Ok(mut state) = self.text_state(dir) else { return Vec::new() };
        match self.retry_or_observe_text_with_state(dir, path, startup, &mut state) {
            Ok(msgs) => msgs,
            Err(e) => {
                self.block_text(path, e);
                Vec::new()
            }
        }
    }

    fn retry_or_observe_text_with_state(
        &mut self, dir: &Path, path: &str, startup: bool, state: &mut RecoveryState,
    ) -> std::io::Result<Vec<SyncMsg>> {
        if self.text_busy(path) {
            self.retry_text(dir, path, state)
        } else {
            self.text.follow_up.remove(path);
            self.observe_text(dir, path, state, startup, false).map(|(msgs, _)| msgs)
        }
    }

    fn seed_text(&mut self, dir: &Path, path: &str, journal: &mut Option<RecoveryState>) {
        if journal.is_none() {
            *journal = self.text_state(dir).ok();
        }
        if let Some(state) = journal {
            if let Err(e) = self.retry_or_observe_text_with_state(dir, path, true, state) {
                // A failed transition may leave the snapshot ahead of disk, or the replace
                // may have landed despite the error. Reload both journal and holds next time.
                *journal = None;
                self.block_text(path, e);
            }
        }
    }

    fn apply_text(&mut self, dir: &Path, path: &str, msg: SyncMsg) -> Vec<SyncMsg> {
        let Ok(mut state) = self.text_state(dir) else {
            self.text.deferred.insert(path.into());
            return Vec::new();
        };
        let incoming_restore = matches!(msg, SyncMsg::Restore { .. });
        let mut replies = Vec::new();
        if self.text_busy(path) {
            self.text.deferred.insert(path.into());
            replies = self.retry_or_observe_text(dir, path, false);
            if !incoming_restore || self.text_busy(path)
                || !self.text.blocked.contains(path) || !self.syncer.is_tombstoned(path)
            {
                return replies;
            }
            // A finished delete may still be holding an untracked empty checkout.
            // Re-open the latest journal before admitting the Restore that can unblock it.
            let Ok(current) = self.text_state(dir) else { return replies };
            state = current;
        }
        let base = match self.observe_text(dir, path, &mut state, false, incoming_restore) {
            Ok((observed, base)) => { replies.extend(observed); base }
            Err(e) => {
                self.block_text(path, e);
                self.text.deferred.insert(path.into());
                return replies;
            }
        };
        let empty_over_tomb = matches!(base, TextAdmissionBase::EmptyOverTomb);
        let admitted = match base {
            TextAdmissionBase::Observed(base) => self.draft_text(dir, path, &mut state, base, DraftTextInput::Admitted(msg)),
            TextAdmissionBase::EmptyOverTomb => self.restore_over_empty(dir, path, &mut state, msg),
        };
        match admitted {
            Ok(msgs) => replies.extend(msgs),
            Err(e) => {
                if self.text_busy(path) || empty_over_tomb {
                    self.block_text(path, e);
                } else {
                    eprintln!("[recovery] ignored text mutation for {path}: {e}");
                }
            }
        }
        replies
    }


    /// Write `rel`'s durable sync record under [`records_dir`](Self::records_dir), replacing any
    /// existing one for that path (tmp file + rename, so a crash never leaves a
    /// half-written record), or remove it when `rel` no longer has durable state (a
    /// `Deleted` record with no tombstone doc is still a record — only a dropped
    /// tombstone, which can't happen here, has none). Call after every local change or
    /// persisted merge.
    fn save_record(&mut self, dir: &Path, rel: &str) {
        debug_assert!(!is_text_path(rel), "managed text records go through recovery");
        let records = self.records_dir(dir);
        let path = record_path(&records, rel);
        let Some(rec) = self.syncer.durable(rel) else {
            let _ = std::fs::remove_file(&path);
            return;
        };
        if let Err(e) = recovery::write_private(&path, &postcard::to_allocvec(&rec).expect("encode durable record")) {
            eprintln!("[tree] saving {rel}'s record: {e}");
        }
    }

    /// Apply one remote message: merge, report any newly-parked paths, and land the result on
    /// disk under `dir` (refusing escaping paths AND dot-paths from the wire — `.site` and friends
    /// are machine-local and must not be touched). Prints `SYNCED:{path}` on a persisted write and
    /// `DELETED:{path}` on a persisted remove. A failed write or remove is retried before every
    /// later apply. Returns the replies to send back out.
    pub(crate) fn apply_and_persist(&mut self, msg: SyncMsg, dir: &Path) -> Vec<SyncMsg> {
        let target = msg.path().map(str::to_owned);
        // Check before retrying: a successful redo could release the original name
        // during this call, but this alias was not a separate checkout on arrival.
        let alias = target.as_deref().is_some_and(|p| self.held_checkout_alias(dir, p));
        let mut replies = self.retry_tick(dir, target.as_deref().filter(|p| is_text_path(p)));
        if alias || target.as_deref().is_some_and(|p| self.held_checkout_alias(dir, p)) {
            return replies;
        }
        if let Some(path) = target.as_deref().filter(|p| is_text_path(p)) {
            if valid_text_path(path) {
                match msg {
                    SyncMsg::TextDelta { .. } | SyncMsg::Delete { .. } | SyncMsg::Restore { .. } => {
                        replies.extend(self.apply_text(dir, path, msg));
                    }
                    SyncMsg::Resync { .. } if self.text_busy(path) => replies.extend(self.local_text_change(dir, path)),
                    SyncMsg::Resync { .. } => replies.extend(self.syncer.current_path_reply(path)),
                    _ => {}
                }
            }
            self.report_parked();
            return replies.into_iter().filter_map(|m| self.publishable(m)).collect();
        }
        if matches!(msg, SyncMsg::TextDelta { .. }) {
            return replies;
        }
        let Some(msg) = self.publishable(msg) else { return replies };
        // A delete of a file we've edited but not pushed yet: record that edit FIRST, so it lands in
        // the same doc (a `local_change` after the delete would start a re-created doc under a new
        // origin, and the origin rule would then drop one side's concurrent edits). The delete
        // then finds a concurrent edit and loses to it. Likewise before an image tile merge: its
        // write-back would otherwise overwrite the unscanned edit.
        let pre = match &msg {
            SyncMsg::Delete { path, .. } => Some(path.clone()),
            SyncMsg::StratDelta { path, .. } if riftpipe_core::sync::is_image_path(path) => Some(path.clone()),
            _ => None,
        };
        if let Some(path) = &pre {
            let full = dir.join(path);
            if !escapes(path) && !hidden(path) && self.seen.contains_key(path) {
                let on_disk = std::fs::read(&full).ok().map(|b| *blake3::hash(&b).as_bytes());
                if on_disk.is_some() && on_disk.as_ref() != self.seen.get(path) {
                    replies.extend(self.local_changes(&full, dir));
                }
            }
        }
        // Likewise a row (`Record`) arriving for a `row.toml` edited on disk but not reported yet:
        // record that edit first, so the per-field merge keeps it instead of the merged write
        // overwriting it (its fields then also reach the sender, as a reply).
        if let SyncMsg::Record { path, .. } = &msg {
            let full = dir.join(path);
            if is_record_path(path) && !escapes(path) && !hidden(path) {
                let on_disk = std::fs::read(&full).ok().map(|b| *blake3::hash(&b).as_bytes());
                if on_disk.is_some() && on_disk.as_ref() != self.seen.get(path) {
                    replies.extend(self.local_change(&full, dir));
                }
            }
        }
        let Applied { change, replies: merged, save } =
            self.syncer.receive_with_blocked_paths(msg, |path| self.text.blocks(path));
        replies.extend(merged);
        self.report_parked();
        let mut saved_by_change = None;
        match change {
            Some(Change::Write { path, .. }) if self.undecodable.contains(&path) => {
                // The user's file there isn't a decodable PNG: keep it; the merged image lands
                // once a decodable version is saved (its observe merges with this state).
                eprintln!("[tree] {path}: not overwriting the undecodable file with a peer's merge");
            }
            Some(Change::Write { path, bytes }) if !escapes(&path) && !hidden(&path) => {
                self.failed_removes.remove(&path);
                saved_by_change = Some(path.clone());
                if is_wal_path(&path) {
                    replies.extend(self.write_wal_merged(dir, path));
                } else {
                    self.write_merged(dir, path, bytes); // saves the record only on success
                }
            }
            Some(Change::Remove { path }) if !escapes(&path) && !hidden(&path) => {
                saved_by_change = Some(path.clone());
                if let Some(r) = self.remove_merged_or_recreate(dir, path) {
                    replies.extend(r);
                }
            }
            _ => {}
        }
        if let Some(p) = save.filter(|p| !escapes(p) && !hidden(p) && saved_by_change.as_ref() != Some(p)) {
            self.save_record(dir, &p);
        }
        replies.into_iter().filter_map(|m| self.publishable(m)).collect()
    }

    fn retry_tick(&mut self, dir: &Path, except_text: Option<&str>) -> Vec<SyncMsg> {
        let mut out = Vec::new();
        if (self.text.unknown || !self.text.reserved.is_empty() || !self.text.blocked.is_empty()
            || !self.text.drafts.is_empty() || !self.text.follow_up.is_empty() || !self.text.deferred.is_empty()
            || !self.text.confirmed_deletes.is_empty())
            && self.text_state(dir).is_ok()
        {
            for path in self.text_retry_paths() {
                if Some(path.as_str()) != except_text {
                    out.extend(self.retry_or_observe_text(dir, &path, false));
                }
            }
        }
        let retry: HashSet<_> = self.failed_writes.iter().chain(self.failed_removes.iter()).cloned().collect();
        for path in retry {
            if !is_text_path(&path) && !self.held_checkout_alias(dir, &path)
                && !(self.text.unknown && self.text.blocks(&path))
            {
                self.failed_writes.remove(&path);
                self.failed_removes.remove(&path);
                out.extend(self.retry_current_write(dir, path));
            }
        }
        out.into_iter().filter_map(|m| self.publishable(m)).collect()
    }

    fn text_retry_paths(&self) -> HashSet<String> {
        self.text.reserved.iter().chain(self.text.blocked.iter()).chain(self.text.drafts.keys())
            .chain(self.text.follow_up.iter()).chain(self.text.deferred.iter())
            .chain(self.text.confirmed_deletes.iter()).cloned().collect()
    }

    fn retry_current_write(&mut self, dir: &Path, path: String) -> Vec<SyncMsg> {
        if is_wal_path(&path) {
            return self.write_wal_merged(dir, path).into_iter().collect();
        }
        let mut replies = Vec::new();
        if is_record_path(&path) || riftpipe_core::sync::is_image_path(&path) {
            let file = dir.join(&path);
            if std::fs::read(&file).ok().map(|b| *blake3::hash(&b).as_bytes()).as_ref() != self.seen.get(&path) {
                replies.extend(self.local_changes(&file, dir));
            }
        }
        match self.syncer.current_path_write(&path).change {
            Some(Change::Write { bytes, .. }) if !self.undecodable.contains(&path) => self.write_merged(dir, path, bytes),
            Some(Change::Remove { .. }) => replies.extend(self.remove_merged_or_recreate(dir, path).unwrap_or_default()),
            _ => {}
        }
        replies
    }

    /// Apply an ordinary non-text merge; its retry contains only the path.
    fn write_merged(&mut self, dir: &Path, path: String, bytes: Vec<u8>) {
        debug_assert!(!is_text_path(&path), "managed text is always journaled");
        let full = dir.join(&path);
        let result = (|| {
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&full, &bytes)
        })();
        match result {
            Ok(()) => {
                self.failed_writes.remove(&path);
                self.failed_removes.remove(&path);
                self.seen.insert(path.clone(), *blake3::hash(&bytes).as_bytes());
                self.save_record(dir, &path);
                println!("SYNCED:{path}");
            }
            Err(e) => {
                eprintln!("[sync] writing {path} failed: {e} — retrying");
                self.failed_writes.insert(path);
            }
        }
    }

    /// Write a `.wal` log's full text: tmp + rename so an appender or reader never sees a
    /// half-written log; the dot-named tmp never syncs. On failure the text waits in
    /// `failed_writes` for a retry (`write_wal_merged`).
    fn write_wal_file(&mut self, dir: &Path, rel: &str, text: String) -> bool {
        let full = dir.join(rel);
        if let Some(parent) = full.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let name = full.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let tmp = full.with_file_name(format!(".{name}.riftpipe-tmp"));
        match std::fs::write(&tmp, text.as_bytes()).and_then(|_| std::fs::rename(&tmp, &full)) {
            Ok(()) => {
                self.seen.insert(rel.to_string(), *blake3::hash(text.as_bytes()).as_bytes());
                self.failed_writes.remove(rel);
                true
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                eprintln!("[sync] writing {rel} failed: {e} — retrying on the next message");
                self.failed_writes.insert(rel.to_string());
                false
            }
        }
    }

    /// Rewrite `path`'s `.wal` file from the syncer's frames, first observing the file as it
    /// is now so raw lines appended but not yet reported are framed (and returned to send)
    /// rather than overwritten. Prints `SYNCED:{path}` on success.
    fn write_wal_merged(&mut self, dir: &Path, path: String) -> Option<SyncMsg> {
        let current = std::fs::read(dir.join(&path)).ok().and_then(|b| String::from_utf8(b).ok());
        let (msg, text) = match current {
            Some(text) => {
                let obs = self.syncer.wal_observe(&path, &text);
                (obs.msg, obs.text)
            }
            None => (None, self.syncer.wal_text(&path).unwrap_or_default()),
        };
        if self.write_wal_file(dir, &path, text) {
            println!("SYNCED:{path}");
        }
        msg
    }

    /// A remote `Remove`: if the file on disk differs from what we last synced, it holds an
    /// unpushed local edit — that edit wins, so re-create it through `local_change` (which saves
    /// its own record) and return its message as a reply. Otherwise delete it. `None` unless a
    /// reply is produced.
    fn remove_merged_or_recreate(&mut self, dir: &Path, path: String) -> Option<Vec<SyncMsg>> {
        let full = dir.join(&path);
        let on_disk = std::fs::read(&full).ok().map(|b| *blake3::hash(&b).as_bytes());
        if on_disk.is_some() && on_disk.as_ref() != self.seen.get(&path) {
            // Edited locally but not pushed yet: that edit beats the delete — re-create it.
            self.seen.remove(&path);
            return Some(self.local_changes(&full, dir));
        }
        self.remove_merged(dir, path);
        None
    }

    /// Delete `path`'s file, prune emptied parent directories, and save its now-`Deleted` record.
    /// Any remove failure except `NotFound` is retried before every later apply instead (D10):
    /// `seen` and the old record are kept, so the retry can't be mistaken for a re-creation.
    fn remove_merged(&mut self, dir: &Path, path: String) -> bool {
        self.failed_writes.remove(&path);
        let full = dir.join(&path);
        match std::fs::remove_file(&full) {
            Ok(()) => {
                self.seen.remove(&path);
                prune_empty_dirs(&full, dir);
                println!("DELETED:{path}");
                self.save_record(dir, &path);
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.seen.remove(&path);
                self.save_record(dir, &path);
                true
            }
            Err(e) => {
                eprintln!("[tree] could not delete {path} (a peer deleted it): {e} — retrying");
                self.failed_removes.insert(path);
                false
            }
        }
    }

    /// The whole tree as self-contained messages — how a mesh driver catches a
    /// new neighbor up (the link driver's `hello()` handshake does it lazily).
    pub(crate) fn full_state(&self) -> Vec<SyncMsg> {
        self.syncer.full_state().into_iter().filter_map(|m| self.publishable(m)).flat_map(|msg| match &msg {
            SyncMsg::TextDelta { path, .. } if self.syncer.durable(path).is_some_and(|r| {
                matches!(r.kind, riftpipe_core::sync::DurableKind::TextReborn { .. })
            }) => self.syncer.current_path_reply(path),
            _ => vec![msg],
        }).collect()
    }

    /// Version vectors + LWW inventory, no bodies — sent on `NeighborUp` so a
    /// one-sided reconnect becomes bidirectional (the peer replies with
    /// exactly what we lack).
    pub(crate) fn hello(&self) -> SyncMsg {
        self.publishable(self.syncer.hello()).expect("filtering Hello keeps the envelope")
    }

    /// The syncer's change counter — the mesh driver feeds it to `AntiEntropy::poll`.
    pub(crate) fn generation(&self) -> u64 {
        self.syncer.generation().wrapping_add(self.text.releases)
    }

    /// Local deletes, full check: every memo path is stat'ed. The poll fallback (no watcher) calls
    /// this once a second; with a watcher, [`periodic`](Self::periodic) stats only what changed.
    pub(crate) fn detect_missing(&mut self, dir: &Path) -> Vec<SyncMsg> {
        self.housekeeping(dir, true)
    }

    /// One path from the watcher: what to push for it, and remember it so the next
    /// [`periodic`](Self::periodic) delete check stats it. A file is diffed as before. A directory
    /// (created, or moved in) has its files diffed too: inotify adds the new dir's watch only after
    /// the event, so files written into it first are never reported. The watch root itself means
    /// "events were lost" ([`watch`] sends it for an overflow or a watch error) and asks for a
    /// full rescan.
    pub(crate) fn watch_event(&mut self, path: &Path, dir: &Path) -> Vec<SyncMsg> {
        if path == dir {
            self.request_rescan();
            return Vec::new();
        }
        let Some(rel) = rel_of(path, dir) else { return Vec::new() };
        self.touched.insert(rel);
        if !path.is_dir() {
            return self.local_changes(path, dir);
        }
        let mut files = Vec::new();
        scan_files(path, &mut files);
        self.scanned_files += files.len() as u64;
        files.iter().flat_map(|f| self.local_changes(f, dir)).collect()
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

    /// The once-a-second housekeeping tick when a watcher feeds [`watch_event`](Self::watch_event).
    /// Idle, it touches the disk not at all: the delete check stats only paths a watcher event
    /// named since the last tick, plus last tick's missing ones (a delete needs two misses). A full
    /// rescan — every file's content against `seen`, then every memo path's existence — runs when
    /// [`request_rescan`](Self::request_rescan) asked for one (lost events) and every
    /// `safety_scan` as a safety net. Returns the messages to send: edits, then deletes.
    pub(crate) fn periodic(&mut self, dir: &Path) -> Vec<SyncMsg> {
        self.housekeeping(dir, false)
    }

    fn housekeeping(&mut self, dir: &Path, poll: bool) -> Vec<SyncMsg> {
        let mut tried = self.text_retry_paths();
        let mut out = self.retry_tick(dir, None);
        tried.extend(self.text_retry_paths());
        let full = self.rescan_requested || (!poll && self.last_full.elapsed() >= self.safety_scan);
        if full {
            self.rescan_requested = false;
            self.last_full = std::time::Instant::now();
            let mut files = Vec::new();
            scan_files(dir, &mut files);
            self.scanned_files += files.len() as u64;
            for p in files {
                if rel_of(&p, dir).is_some_and(|rel| !tried.contains(&rel)) {
                    out.extend(self.local_changes(&p, dir));
                }
            }
            if self.text.rescan_records && !self.text.unknown {
                // An earlier scan could not read the journal. Files absent from the tree
                // also need their previously committed checkout restored.
                let records = load_records(&self.records_dir(dir));
                if self.text_state(dir).is_ok() {
                    self.text.rescan_records = false;
                    for p in records.into_keys().filter(|p| valid_text_path(p) && !tried.contains(p)) {
                        if recovery::file_missing(&dir.join(&p)) {
                            let startup = self.syncer.durable(&p).is_none();
                            out.extend(self.retry_or_observe_text(dir, &p, startup));
                        }
                    }
                }
            }
            if !out.is_empty() {
                eprintln!("[tree] rescan: {} change(s) the watcher didn't report", out.len());
            }
        }
        out.extend(self.detect_missing_in(dir, full || poll));
        out
    }

    /// Local deletes: memo paths missing on disk on TWO consecutive calls (an editor's atomic save
    /// briefly removes a file) become tombstones; returns the `Delete`s to send. With `full` every
    /// memo path is checked; otherwise only last call's missing ones and the `touched` ones (a
    /// touched directory covers every memo path under it).
    fn detect_missing_in(&mut self, dir: &Path, full: bool) -> Vec<SyncMsg> {
        let touched = std::mem::take(&mut self.touched);
        let mut candidates: HashSet<String> = if full {
            self.seen.keys().cloned().collect()
        } else {
            let mut c: HashSet<String> =
                self.missing.iter().filter(|r| self.seen.contains_key(*r)).cloned().collect();
            for t in touched {
                if self.seen.contains_key(&t) {
                    c.insert(t);
                } else {
                    let under = format!("{t}/");
                    c.extend(self.seen.keys().filter(|r| r.starts_with(&under)).cloned());
                }
            }
            c
        };
        candidates.extend(self.text.blocked.iter().chain(self.text.reserved.iter()).cloned());
        self.stat_checks += candidates.len() as u64;
        let now: HashSet<String> = candidates.into_iter().filter(|r| {
            if is_text_path(r) {
                recovery::tree_path(dir, r).is_ok_and(|p| recovery::file_missing(&p))
            } else {
                !dir.join(r).exists()
            }
        }).collect();
        self.text.confirmed_missing.retain(|p| now.contains(p));
        let mut confirmed: Vec<String> = now.intersection(&self.missing).cloned().collect();
        confirmed.sort();
        self.missing = now.difference(&confirmed.iter().cloned().collect()).cloned().collect();
        let mut out = Vec::new();
        for rel in confirmed {
            if is_text_path(&rel) {
                out.extend(self.confirm_text_removal(dir, &rel));
                continue;
            }
            if is_wal_path(&rel) {
                self.seen.remove(&rel);
                if let Some(t) = self.syncer.wal_text(&rel) {
                    if self.write_wal_file(dir, &rel, t) {
                        eprintln!("[tree] {rel}: a .wal log is append-only — rewrote it from the synced frames");
                    }
                }
                continue;
            }
            self.seen.remove(&rel);
            self.failed_writes.remove(&rel);
            if let Some(m) = self.syncer.local_delete(&rel) {
                self.save_record(dir, &rel);
                out.push(m);
            }
        }
        out
    }

    fn confirm_text_removal(&mut self, dir: &Path, path: &str) -> Vec<SyncMsg> {
        self.text.confirmed_missing.insert(path.to_owned());
        // A first create may not be in the committed view yet. Only its checked
        // install (not merely a staged candidate) proves there was a checkout.
        if !self.seen.contains_key(path)
            && !matches!(self.syncer.committed_text_base(path), VisibleBase::Present { .. })
        {
            let installed = (|| {
                let state = self.text_state(dir)?;
                let Some(intent) = state.text_intents().get(path) else { return Ok(false) };
                recovery::installed_text_checkout(&recovery::tree_path(dir, path)?, intent)
            })();
            if !installed.unwrap_or(false) {
                return Vec::new();
            }
        }
        self.text.confirmed_deletes.insert(path.to_owned());
        if self.text_busy(path) {
            Vec::new()
        } else {
            self.local_text_change(dir, path)
        }
    }

    /// Load every file already on disk into the syncer — the native mirror of
    /// the browser's `opfs::prime_all`. Restores durable records first, so
    /// history and LWW versions survive a restart; files changed while down
    /// become local edits. Without this, files that predate the session are
    /// invisible: the watcher only reports NEW events, so `hello()` would
    /// advertise nothing and a mesh `full_state()` would be empty. The
    /// produced messages are discarded — the handshake (link) or the
    /// `NeighborUp` catch-up (mesh) does the actual transfer.
    pub(crate) fn seed(&mut self, dir: &Path) {
        // `text_state` checks the journal and holds under the exclusive namespace lock.
        // This scan is synchronous: only its confirmed transitions can change them.
        let mut journal = self.text_state(dir).ok();
        let text_available = journal.is_some();
        let reserved = self.text.reserved.clone();
        if text_available {
            for path in &reserved {
                self.seed_text(dir, path, &mut journal);
                if self.text.follow_up.contains(path) {
                    self.seed_text(dir, path, &mut journal);
                }
            }
        }
        self.last_full = std::time::Instant::now(); // the startup full scan
        let records = self.records_dir(dir);
        let mut recs = load_records(&records);
        let mut files = Vec::new();
        scan_files(dir, &mut files);
        let now = now_ms();
        for p in files {
            let Some(rel) = rel_of(&p, dir) else { continue };
            if reserved.iter().any(|held| recovery::checkout_alias(dir, &rel, held))
                || self.held_checkout_alias(dir, &rel)
                || (self.text.unknown && self.text.blocks(&rel))
            {
                recs.remove(&rel);
                continue;
            }
            if is_text_path(&rel) {
                recs.remove(&rel);
                if text_available && valid_text_path(&rel) && !reserved.contains(&rel) {
                    self.seed_text(dir, &rel, &mut journal);
                }
                continue;
            }
            if is_wal_path(&rel) {
                // `.wal` files carry their own state: drop any pre-v7 record, frame the file.
                if recs.remove(&rel).is_some() {
                    let _ = std::fs::remove_file(record_path(&records, &rel));
                }
                let _ = self.local_change(&p, dir);
                continue;
            }
            let Ok(bytes) = std::fs::read(&p) else { continue };
            let hash = *blake3::hash(&bytes).as_bytes();
            match recs.remove(&rel).map(|r| self.syncer.restore(r, Some(&bytes), now)) {
                Some(Restored::Clean) => {
                    self.seen.insert(rel, hash);
                }
                Some(Restored::Changed(_)) | Some(Restored::Deleted(_)) => {
                    self.seen.insert(rel.clone(), hash);
                    self.save_record(dir, &rel);
                }
                Some(Restored::Unusable) | None => {
                    let _ = self.local_change(&p, dir);
                }
            }
        }
        let mut rest: Vec<(String, DurablePath)> = recs.into_iter().collect();
        rest.sort_by(|a, b| a.0.cmp(&b.0));
        for (rel, rec) in rest {
            if reserved.iter().any(|held| recovery::checkout_alias(dir, &rel, held))
                || self.held_checkout_alias(dir, &rel)
                || (self.text.unknown && self.text.blocks(&rel))
            {
                continue;
            }
            if is_text_path(&rel) {
                if text_available && valid_text_path(&rel) && !reserved.contains(&rel) {
                    self.seed_text(dir, &rel, &mut journal);
                }
                continue;
            }
            if is_wal_path(&rel) {
                let _ = std::fs::remove_file(record_path(&records, &rel));
                continue;
            }
            if dir.join(&rel).exists() {
                continue; // on disk but unreadable: not a delete — keep the record
            }
            match self.syncer.restore(rec, None, now) {
                Restored::Deleted(_) => {
                    eprintln!("[tree] {rel}: deleted while offline — the delete will sync");
                    self.save_record(dir, &rel);
                }
                Restored::Changed(_) => self.save_record(dir, &rel),
                Restored::Clean => {} // a tombstone record: still deleted
                Restored::Unusable => {
                    let _ = std::fs::remove_file(record_path(&records, &rel));
                }
            }
        }
    }

    /// Core is no-I/O, so IT records parked paths and WE print them: eprintln
    /// for every newly-parked path, and forget recovered ones so a re-park is
    /// reported again.
    fn report_parked(&mut self) {
        let now: HashSet<String> = self.syncer.parked_paths().into_iter().collect();
        for p in &now {
            if !self.parked_reported.contains(p) {
                eprintln!(
                    "[tree] {p}: full resync failed repeatedly — parked (holding local copy; \
                     will recover when a mergeable state arrives)"
                );
            }
        }
        self.parked_reported = now;
    }
}

impl Default for TreePeer {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether a watcher event reports a content/namespace change. Read-only
/// access events (`Open`, `Read`, `Close(Read|Execute|Any)`, ...) are noise —
/// and feedback: re-reading a file to diff it fires `IN_OPEN` for that same
/// path, which would queue it again forever. `Any`/`Other` stay true (they can
/// mean "rescan"); only `Access(Close(Write))` counts among access kinds.
pub(crate) fn is_change(kind: &notify::EventKind) -> bool {
    use notify::event::{AccessKind, AccessMode};
    match kind {
        notify::EventKind::Access(AccessKind::Close(AccessMode::Write)) => true,
        notify::EventKind::Access(_) => false,
        _ => true,
    }
}

/// Start a recursive watcher on `dir`, feeding event paths into the returned
/// channel. If the watcher can't start, warn and return `(None, rx)` — the
/// caller passes `poll = watcher.is_none()` to [`run`] so the session degrades
/// to the fallback poll instead of aborting (folder mode does the same).
pub fn watch(dir: &Path) -> (Option<RecommendedWatcher>, UnboundedReceiver<PathBuf>) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let root = dir.to_path_buf();
    let mut watcher = match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        match res {
            Ok(ev) => {
                // Lost events (inotify IN_Q_OVERFLOW, FSEvents MustScanSubDirs) ask for a full
                // rescan, sent as the watch root itself (see `TreePeer::watch_event`).
                if ev.need_rescan() {
                    let _ = tx.send(root.clone());
                }
                if !is_change(&ev.kind) {
                    return;
                }
                // Dot paths never sync: riftpipe's own control and state files (`.riftpipe-*`,
                // their `.tmp` siblings, `.riftpipe-sync/`) must not even wake the loop.
                for p in ev.paths.into_iter().filter(|p| !hidden_under(p, &root)) {
                    let _ = tx.send(p);
                }
            }
            // A watch error (a watch that couldn't be added or was lost): rescan everything.
            Err(_) => {
                let _ = tx.send(root.clone());
            }
        }
    }) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("[tree] watcher unavailable ({e}); falling back to poll");
            return (None, rx);
        }
    };
    if let Err(e) = watcher.watch(dir, RecursiveMode::Recursive) {
        eprintln!("[tree] watch failed ({e}); falling back to poll");
        return (None, rx);
    }
    (Some(watcher), rx)
}

/// Send the still-publishable messages over the raw link, in order. Collecting
/// a batch can encounter a journal error after collecting an earlier reply.
async fn send_all(peer: &mut TreePeer, msgs: Vec<SyncMsg>, sink: &mut dyn Sink) -> Result<()> {
    for msg in msgs {
        let Some(msg) = peer.publishable(msg) else { continue };
        if let Ok(b) = postcard::to_allocvec(&msg) {
            sink.send(b).await?;
        }
    }
    Ok(())
}

/// Collect every regular file under `dir`, skipping any dot-component (manual
/// recursion — the tree is small and this avoids a walkdir dependency).
pub(crate) fn scan_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        if e.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let p = e.path();
        if p.is_dir() {
            scan_files(&p, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

/// Sync the tree at `dir` both ways over an established link: one `select!`
/// loop over watcher events (`rx`), incoming messages, a once-a-second delete check, and — when
/// `poll` is set because the watcher failed, or once its channel closes — a slow rescan. Returns
/// when the link closes (`source.recv()` yields `Ok(None)` or an error is unrecoverable).
pub async fn run(
    peer: &mut TreePeer,
    rx: &mut UnboundedReceiver<PathBuf>,
    mut poll: bool,
    sink: &mut dyn Sink,
    source: &mut dyn Source,
    dir: &Path,
) -> Result<()> {
    let mut rescan = interval(Duration::from_secs(2));
    rescan.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut delete_tick = interval(DELETE_CHECK);
    delete_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut rx_open = true;

    // Files that predate the session must be in the syncer BEFORE the
    // handshake, or the hello advertises an empty tree. Share both writer
    // fences with mesh; the unbound journal has its own board-local lock.
    peer.lock_recovery_namespace(dir)?;
    peer.seed(dir);

    // Announce our protocol version, then the handshake: advertise our
    // version vectors so the peer sends what we lack.
    if let Ok(b) =
        postcard::to_allocvec(&SyncMsg::Version { proto: riftpipe_core::sync::PROTOCOL_VERSION })
    {
        sink.send(b).await?;
    }
    let hello = peer.hello();
    send_all(peer, vec![hello], sink).await?;

    loop {
        tokio::select! {
            // Native local edits → push (the watcher feeds paths into `rx`).
            ev = rx.recv(), if rx_open => {
                let Some(first) = ev else {
                    // Watcher gone (e.g. it failed after creation): fall back to the poll —
                    // never abort the session over it.
                    rx_open = false;
                    poll = true;
                    continue;
                };
                // Coalesce a burst of events into a de-duplicated batch.
                let mut batch = HashSet::new();
                batch.insert(first);
                while let Ok(p) = rx.try_recv() {
                    batch.insert(p);
                }
                for p in batch {
                    let msgs = peer.watch_event(&p, dir);
                    send_all(peer, msgs, sink).await?;
                }
            }
            // Fallback poll: rescan for files whose content drifted from `seen`.
            _ = rescan.tick(), if poll => {
                let mut files = Vec::new();
                scan_files(dir, &mut files);
                for p in files {
                    let msgs = peer.local_changes(&p, dir);
                    send_all(peer, msgs, sink).await?;
                }
            }
            // Local deletes (a path missing on two consecutive checks), and with a watcher the
            // rare full rescan.
            _ = delete_tick.tick() => {
                let msgs = if poll { peer.detect_missing(dir) } else { peer.periodic(dir) };
                send_all(peer, msgs, sink).await?;
            }
            // Remote edits → disk (+ any handshake replies go back out).
            msg = source.recv() => {
                let bytes = match msg {
                    Err(_) | Ok(None) => return Ok(()),
                    Ok(Some(b)) => b,
                };
                let Ok(msg) = postcard::from_bytes::<SyncMsg>(&bytes) else { continue };
                if let SyncMsg::Version { proto } = msg {
                    if proto != riftpipe_core::sync::PROTOCOL_VERSION {
                        eprintln!(
                            "[tree] protocol-mismatch theirs={proto} ours={} — \
                             sync may be incomplete",
                            riftpipe_core::sync::PROTOCOL_VERSION,
                        );
                    }
                    continue;
                }
                let replies = peer.apply_and_persist(msg, dir);
                send_all(peer, replies, sink).await?;
            }
        }
    }
}

/// The common session entry over any established link: prepare `dir`, start
/// the watcher (degrading to the poll fallback if it can't — never aborts),
/// and drive [`run`] until the link closes. Both the WebRTC-via-signaling path
/// and the native iroh ticket/accept paths end up here.
pub async fn run_over(sink: &mut dyn Sink, source: &mut dyn Source, dir: &str) -> Result<()> {
    let dir = prepare_dir(Path::new(dir))?;
    let (watcher, mut rx) = watch(&dir);
    let mut peer = TreePeer::new();
    run(&mut peer, &mut rx, watcher.is_none(), sink, source, &dir).await
}

/// Dial a peer's room over WebRTC (via the signaling server) and sync `dir`
/// both ways — the native end of browser↔native collaboration. Blocks until
/// the link drops. `counters` tracks the session's bytes for the caller to
/// report (a signaling session has no iroh `Endpoint`, so the tmux metrics
/// side-car can't run here — the caller prints totals instead).
pub async fn connect(
    signal: &str,
    room: &str,
    dir: &str,
    counters: std::sync::Arc<crate::net::Counters>,
) -> Result<()> {
    let link = crate::net::webrtc::connect_via_signaling(signal, room).await?;
    let (mut sink, mut source) = link.into_halves(counters);
    // Not the room: a link that didn't decode as a mesh ticket (one truncated in a copy) lands
    // here, and its text still starts with the board secret.
    eprintln!("[riftpipe] connected to the signaling room (WebRTC); syncing {dir}");
    run_over(&mut sink, &mut source, dir).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::mock_pair;
    use notify::event::{AccessKind, AccessMode as NAccessMode, CreateKind, ModifyKind, RemoveKind};
    use notify::EventKind;

    #[test]
    fn is_change_filters_read_only_access() {
        assert!(!is_change(&EventKind::Access(AccessKind::Open(NAccessMode::Read))));
        assert!(!is_change(&EventKind::Access(AccessKind::Open(NAccessMode::Any))));
        assert!(!is_change(&EventKind::Access(AccessKind::Read)));
        assert!(!is_change(&EventKind::Access(AccessKind::Close(NAccessMode::Read))));
        assert!(!is_change(&EventKind::Access(AccessKind::Close(NAccessMode::Execute))));
        assert!(!is_change(&EventKind::Access(AccessKind::Close(NAccessMode::Any))));
        assert!(!is_change(&EventKind::Access(AccessKind::Any)));
        assert!(is_change(&EventKind::Access(AccessKind::Close(NAccessMode::Write))));
        assert!(is_change(&EventKind::Create(CreateKind::File)));
        assert!(is_change(&EventKind::Modify(ModifyKind::Any)));
        assert!(is_change(&EventKind::Remove(RemoveKind::File)));
        assert!(is_change(&EventKind::Any));
        assert!(is_change(&EventKind::Other));
    }

    /// A board of `tickets` tickets, each `tickets/tk_<i>/{row.toml,card.md,comments/<ts>__a.md}`.
    fn ticket_board(tag: &str, tickets: usize) -> PathBuf {
        let d = dir(tag);
        for i in 0..tickets {
            let t = d.join(format!("tickets/tk_{i}"));
            std::fs::create_dir_all(t.join("comments")).unwrap();
            std::fs::write(t.join("row.toml"), format!("column = \"Todo\"\nposition = {i}\n")).unwrap();
            std::fs::write(t.join("card.md"), format!("# card {i}\n")).unwrap();
            std::fs::write(t.join("comments/1700000000000__a.md"), "looks good\n").unwrap();
        }
        d
    }

    /// An idle, already-synced board costs nothing between safety-net rescans.
    /// At either size, only the full check stats every path. First-time journaling
    /// of a local checkout is not part of the idle workload.
    #[test]
    fn idle_board_ticks_dont_scale_with_tickets() {
        for n in [10usize, 1000] {
            let d = ticket_board(&format!("idle-scale-{n}"), n);
            let mut p = TreePeer::new();
            let records = p.records_dir(&d);
            std::fs::create_dir_all(&records).unwrap();
            let mut committed = Syncer::new("idle-board-fixture");
            let mut files = Vec::new();
            scan_files(&d, &mut files);
            for file in files {
                let path = rel_of(&file, &d).unwrap();
                if is_text_path(&path) {
                    let text = std::fs::read_to_string(file).unwrap();
                    committed.local_text(&path, &text).unwrap();
                    let record = committed.durable(&path).unwrap();
                    std::fs::write(record_path(&records, &path), postcard::to_allocvec(&record).unwrap()).unwrap();
                }
            }
            p.seed(&d);
            assert_eq!(p.text.checkout_writes, 0, "the board starts with committed text");
            for _ in 0..30 {
                assert!(p.periodic(&d).is_empty());
            }
            assert_eq!((p.stat_checks(), p.scanned_files()), (0, 0), "{n} tickets, 30 idle ticks");
            assert!(p.detect_missing(&d).is_empty());
            assert_eq!(p.stat_checks(), 3 * n as u64, "the full check stats every file");
            std::fs::remove_dir_all(&d).ok();
        }
    }

    #[test]
    fn recovery_native_first_import_has_bounded_writes_and_idle_ticks() {
        let n = 10;
        let d = ticket_board("raw-idle", n);
        let mut peer = TreePeer::new();
        assert!(!peer.records_dir(&d).exists());
        recovery::PRIVATE_WRITES.with(|count| count.set(0));
        peer.seed(&d);
        let writes = recovery::PRIVATE_WRITES.with(|count| count.get());
        // Five journal replaces, one canonical record and one checkout hold per text path;
        // one canonical record per row. The native rename witness counts separately, once per text path.
        assert!(writes <= 7 * 2 * n + n, "{writes} durable replaces for {} text files", 2 * n);
        assert_eq!(peer.text.checkout_writes, 2 * n);
        assert_eq!(peer.full_state().iter().filter(|msg| matches!(msg, SyncMsg::TextDelta { .. })).count(), 2 * n);
        let journal_loads = peer.text.journal_loads.get();
        peer.last_full = std::time::Instant::now();
        for _ in 0..30 {
            assert!(peer.retry_revokes(&d).is_empty());
            assert!(peer.periodic(&d).is_empty());
        }
        assert_eq!((peer.stat_checks(), peer.scanned_files()), (0, 0));
        assert_eq!(peer.text.journal_loads.get(), journal_loads);
        assert_eq!(recovery::PRIVATE_WRITES.with(|count| count.get()), writes);
        std::fs::remove_dir_all(d).unwrap();
    }
    #[test]
    fn recovery_native_clean_startup_reuses_journal_and_idle_ticks_do_not_read_it() {
        let d = ticket_board("clean-startup", 10);
        let mut peer = TreePeer::new();
        peer.seed(&d);
        drop(peer);

        let mut restarted = TreePeer::new();
        restarted.seed(&d);
        let startup_reads = restarted.text.journal_loads.get();
        assert_eq!(restarted.text.checkout_writes, 0, "an unchanged restart must not project checkouts");
        for _ in 0..30 {
            assert!(restarted.retry_revokes(&d).is_empty());
            assert!(restarted.periodic(&d).is_empty());
        }
        assert_eq!(restarted.text.journal_loads.get(), startup_reads, "idle ticks must not load recovery state");
        assert_eq!(startup_reads, 1, "one checked journal read covers the locked startup scan");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn recovery_native_startup_reloads_journal_after_failed_plan() {
        for barrier in [Barrier::WriteIntent, Barrier::Planned] {
            let d = dir(&format!("failed-startup-plan-{barrier:?}"));
            std::fs::write(d.join("a.md"), "held text\n").unwrap();
            std::fs::write(d.join("b.md"), "independent text\n").unwrap();
            let mut peer = TreePeer::new();
            let mut journal = Some(peer.text_state(&d).unwrap());
            peer.text.faults.insert(("a.md".into(), barrier));

            peer.seed_text(&d, "a.md", &mut journal);
            assert!(journal.is_none(), "a failed plan invalidates the cache");
            peer.seed_text(&d, "b.md", &mut journal);
            let confirmed = journal.as_ref().expect("the independent checkout committed");
            assert_eq!(peer.text.journal_loads.get(), 2);
            assert_eq!(confirmed.text_intents().contains_key("a.md"), barrier == Barrier::Planned);
            let published = peer.full_state();
            assert!(text_origin(&published, "b.md").is_some());
            assert!(published.iter().all(|m| m.path() != Some("a.md")));
            std::fs::remove_dir_all(d).unwrap();
        }
    }

    /// A safety-net rescan is one burst of about the file count, then quiet again. The interval
    /// passing is simulated by backdating `last_full`, not slept: on a loaded machine seeding the
    /// 150 files alone can outlast a short real interval, so the clock starts after `seed`, not
    /// during it.
    #[test]
    fn safety_net_rescan_runs_once_per_interval() {
        let d = ticket_board("safety-net", 50);
        let mut p = TreePeer::new();
        p.seed(&d);
        p.safety_scan = Duration::from_secs(SAFETY_SCAN_SECS);
        p.last_full = std::time::Instant::now(); // start the clock after setup, not during it
        assert!(p.periodic(&d).is_empty());
        assert_eq!(p.scanned_files(), 0);
        std::fs::write(d.join("tickets/tk_0/card.md"), "# missed by the watcher\n").unwrap();
        p.last_full = std::time::Instant::now().checked_sub(p.safety_scan).expect("two minutes of uptime");
        let found = p.periodic(&d);
        assert!(text_origin(&found, "tickets/tk_0/card.md").is_some(), "the rescan finds the edit");
        assert_eq!((p.scanned_files(), p.stat_checks()), (150, 150), "one read and one stat per file");
        assert!(p.periodic(&d).is_empty());
        assert_eq!((p.scanned_files(), p.stat_checks()), (150, 150), "not again until the next interval");
        std::fs::remove_dir_all(&d).ok();
    }

    /// A delete is found (on the second tick) by stat'ing only the paths the watcher named; a
    /// removed directory covers the files that were under it.
    #[test]
    fn watched_delete_stats_only_the_named_paths() {
        let d = ticket_board("watched-delete", 100);
        let mut p = TreePeer::new();
        p.seed(&d);
        std::fs::remove_file(d.join("tickets/tk_7/card.md")).unwrap();
        std::fs::remove_dir_all(d.join("tickets/tk_8")).unwrap();
        assert!(p.watch_event(&d.join("tickets/tk_7/card.md"), &d).is_empty());
        assert!(p.watch_event(&d.join("tickets/tk_8"), &d).is_empty());
        assert!(p.periodic(&d).is_empty(), "the first miss only notes it");
        let mut deleted: Vec<String> = p
            .periodic(&d)
            .into_iter()
            .filter_map(|m| match m {
                SyncMsg::Delete { path, .. } => Some(path),
                _ => None,
            })
            .collect();
        deleted.sort();
        assert_eq!(
            deleted,
            ["tickets/tk_7/card.md", "tickets/tk_8/card.md", "tickets/tk_8/comments/1700000000000__a.md", "tickets/tk_8/row.toml"]
        );
        assert!(p.periodic(&d).is_empty());
        assert_eq!(p.stat_checks(), 4 + 4, "4 paths on each of the two checks, then none");
        assert_eq!(p.scanned_files(), 0);
        std::fs::remove_dir_all(&d).ok();
    }

    /// A directory moved (or created) into the tree is reported as the directory alone — its files
    /// were never watched — so `watch_event` reads the files under it. The rename's old path
    /// becomes a delete.
    #[test]
    fn watched_directory_rename_pushes_its_files_and_deletes_the_old_ones() {
        let d = ticket_board("watched-rename", 20);
        let mut p = TreePeer::new();
        p.seed(&d);
        std::fs::rename(d.join("tickets/tk_3"), d.join("tickets/tk_99")).unwrap();
        assert!(p.watch_event(&d.join("tickets/tk_3"), &d).is_empty());
        let pushed = p.watch_event(&d.join("tickets/tk_99"), &d);
        assert!(text_origin(&pushed, "tickets/tk_99/card.md").is_some());
        assert!(text_origin(&pushed, "tickets/tk_99/comments/1700000000000__a.md").is_some());
        assert_eq!(pushed.len(), 3, "card.md, the comment and row.toml");
        assert_eq!(p.scanned_files(), 3, "only the moved directory is read");
        assert!(p.periodic(&d).is_empty());
        let deletes = p.periodic(&d).into_iter().filter(|m| matches!(m, SyncMsg::Delete { .. })).count();
        assert_eq!(deletes, 3, "tk_3's three files");
        std::fs::remove_dir_all(&d).ok();
    }

    /// Lost events (an overflow, sent by `watch` as the watch root) force a full rescan that
    /// finds the edit, create and delete the watcher never reported.
    #[test]
    fn lost_events_force_a_full_rescan_and_nothing_is_missed() {
        let d = dir("overflow");
        std::fs::write(d.join("edit.md"), "one\n").unwrap();
        std::fs::write(d.join("gone.md"), "bye\n").unwrap();
        let mut p = TreePeer::new();
        p.seed(&d);
        assert!(p.periodic(&d).is_empty());
        // No events for any of these: the queue overflowed.
        std::fs::write(d.join("edit.md"), "two\n").unwrap();
        std::fs::write(d.join("new.md"), "new\n").unwrap();
        std::fs::remove_file(d.join("gone.md")).unwrap();
        assert!(p.periodic(&d).is_empty(), "invisible without a rescan");
        assert!(p.watch_event(&d, &d).is_empty());
        let first = p.periodic(&d);
        assert!(text_origin(&first, "edit.md").is_some() && text_origin(&first, "new.md").is_some());
        let second = p.periodic(&d);
        assert!(
            second.iter().any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == "gone.md")),
            "the delete is confirmed on the next tick"
        );
        assert_eq!(p.scanned_files(), 2);
        std::fs::remove_dir_all(&d).ok();
    }

    #[tokio::test]
    async fn watch_ignores_reads_but_sees_writes() {
        let d = dir("watch-reads");
        let f = d.join("a.txt");
        std::fs::write(&f, "one").unwrap();
        let (w, mut rx) = watch(&d);
        let _w = w.expect("watcher starts");
        // Drain startup/creation events.
        sleep(Duration::from_millis(300)).await;
        while rx.try_recv().is_ok() {}

        #[cfg(target_os = "linux")]
        {
            for _ in 0..20 {
                let _ = std::fs::read_to_string(&f).unwrap();
            }
            assert!(
                timeout(Duration::from_millis(500), rx.recv()).await.is_err(),
                "read-only access must not produce events"
            );
        }

        std::fs::write(&f, "two").unwrap();
        let got = timeout(Duration::from_secs(5), async {
            while let Some(p) = rx.recv().await {
                if p.file_name() == f.file_name() {
                    return Some(p);
                }
            }
            None
        })
        .await;
        assert!(matches!(got, Ok(Some(_))), "write must produce an event");
    }

    /// riftpipe's own dot files (the auth snapshot and its `.tmp` + rename, the peer lock, the
    /// durable records) don't even reach the loop; a real file still does.
    #[tokio::test]
    async fn watch_drops_dot_paths() {
        let d = dir("watch-dots");
        let (w, mut rx) = watch(&d);
        let _w = w.expect("watcher starts");
        sleep(Duration::from_millis(300)).await;
        while rx.try_recv().is_ok() {}

        crate::sync::control::write_state(&d, "{}").unwrap();
        crate::sync::control::write_state(&d, "{\"a\":1}").unwrap();
        let _lock = crate::sync::control::lock_peer(&d).unwrap();
        std::fs::create_dir_all(d.join(SYNC_DIR)).unwrap();
        std::fs::write(d.join(SYNC_DIR).join("x.rec"), "r").unwrap();
        std::fs::write(d.join("a.md"), "a\n").unwrap();
        let first = timeout(Duration::from_secs(5), rx.recv()).await.expect("an event").unwrap();
        assert_eq!(first, d.join("a.md"), "no dot path came first");
        sleep(Duration::from_millis(300)).await;
        while let Ok(p) = rx.try_recv() {
            assert_eq!(p, d.join("a.md"), "only a.md's events");
        }
        std::fs::remove_dir_all(&d).ok();
    }

    use riftpipe_core::security::identity::DeviceKey;
    use riftpipe_core::sync::DurableKind;
    use tokio::time::{sleep, timeout};

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("riftpipe-tree-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::canonicalize(&d).unwrap()
    }

    /// The origin carried by `path`'s `TextDelta` in `msgs`.
    fn text_origin(msgs: &[SyncMsg], path: &str) -> Option<(String, usize)> {
        msgs.iter()
            .find_map(|m| match m {
                SyncMsg::TextDelta { path: p, origin, .. } if p == path => Some(origin.clone()),
                _ => None,
            })
            .expect("a TextDelta for the path")
    }

    /// The version carried by `path`'s `Lww` in `msgs`.
    fn lww_version(msgs: &[SyncMsg], path: &str) -> u64 {
        msgs.iter()
            .find_map(|m| match m {
                SyncMsg::Lww { path: p, version, .. } if p == path => Some(*version),
                _ => None,
            })
            .expect("an Lww for the path")
    }

    /// A restricted-mode peer (`--restricted`) with the device key from `seed`.
    fn restricted_peer(seed: u8) -> TreePeer {
        let mut p = TreePeer::new();
        p.set_identity(DeviceKey::from_seed(&[seed; 32]), true);
        p.set_board(BoardBinding::legacy(BOARD));
        p
    }

    /// What the mesh does when `joiner` meets `founder`: the keyless joiner's
    /// signed request reaches the founder (who add-wraps it if granted), then the
    /// founder's catch-up (trust log + epoch announces) reaches the joiner.
    fn join(founder: &mut TreePeer, df: &Path, joiner: &mut TreePeer, dj: &Path) {
        let req = joiner.read_request().expect("keyless restricted joiner announces itself");
        founder.authorize_and_apply(req, df);
        for m in founder.auth_catchup() {
            joiner.authorize_and_apply(m, dj);
        }
    }

    fn lww(path: &str, bytes: &[u8]) -> SyncMsg {
        SyncMsg::Lww { path: path.into(), version: 1000, bytes: bytes.to_vec() }
    }

    /// Founder (seed 1) of a restricted board with Members seed 2 and seed 3,
    /// both joined and wrapped into epoch 1.
    fn restricted_board(tag: &str) -> (TreePeer, PathBuf, TreePeer, PathBuf, TreePeer, PathBuf) {
        use riftpipe_core::security::identity::Role;
        let founder_key = DeviceKey::from_seed(&[1u8; 32]);
        let (df, dm, dc) = (dir(&format!("{tag}-f")), dir(&format!("{tag}-m")), dir(&format!("{tag}-c")));
        let mut founder = restricted_peer(1);
        founder.set_board(BoardBinding::legacy(BOARD));
        founder.add_trust(founder_key.genesis());
        founder.add_trust(founder_key.grant(DeviceKey::from_seed(&[2u8; 32]).id(), Role::Member, [7u8; 16]));
        founder.add_trust(founder_key.grant(DeviceKey::from_seed(&[3u8; 32]).id(), Role::Member, [8u8; 16]));
        founder.startup();
        assert_eq!(founder.epoch_held(), Some(1), "the founder mints epoch 1 at startup");

        let (mut member, mut revokee) = (restricted_peer(2), restricted_peer(3));
        join(&mut founder, &df, &mut member, &dm);
        join(&mut founder, &df, &mut revokee, &dc);
        assert_eq!(member.epoch_held(), Some(1));
        assert_eq!(revokee.epoch_held(), Some(1));
        assert!(member.read_request().is_none(), "a wrapped peer stops asking");
        (founder, df, member, dm, revokee, dc)
    }

    /// Restricted-mode enforcement (`authorize_and_apply`, no network — what the
    /// mesh driver calls per incoming message): content is accepted only sealed
    /// under an epoch AND signed by an authorized device; unsealed or unsigned
    /// writes are dropped, and a revoked device's sealed write is rejected.
    #[test]
    fn restricted_mode_requires_sealed_authorized_writes() {
        let (mut founder, df, member, dm, revokee, dc) = restricted_board("auth");

        let sealed = member.sign_mesh(lww("state.bin", b"ok")).expect("a wrapped member seals");
        assert!(matches!(sealed, MeshMsg::Sealed(_)));
        founder.authorize_and_apply(sealed, &df);
        assert_eq!(std::fs::read(df.join("state.bin")).unwrap(), b"ok", "sealed authorized write persisted");

        let member_key = DeviceKey::from_seed(&[2u8; 32]);
        let unsealed =
            MeshMsg::SignedSync(member_key.sign_write(postcard::to_allocvec(&lww("unsealed.bin", b"x")).unwrap()));
        founder.authorize_and_apply(unsealed, &df);
        assert!(!df.join("unsealed.bin").exists(), "unsealed write dropped on a restricted board");

        founder.authorize_and_apply(MeshMsg::Sync(lww("unsigned.bin", b"y")), &df);
        assert!(!df.join("unsigned.bin").exists(), "unsigned write dropped on a restricted board");

        let out = founder.revoke_device(DeviceKey::from_seed(&[3u8; 32]).id(), &df);
        assert!(out.iter().any(|m| matches!(m, MeshMsg::Epoch(_))), "revoke rotates the epoch");

        let evil = revokee.sign_mesh(lww("evil.bin", b"z")).expect("still holds epoch 1");
        founder.authorize_and_apply(evil, &df);
        assert!(!df.join("evil.bin").exists(), "a revoked device's sealed write is rejected");

        for d in [&df, &dm, &dc] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// Read revocation: after the founder revokes a member, new content is sealed
    /// under an epoch the revoked member isn't wrapped into — the remaining member
    /// reads it, the revoked one doesn't.
    #[test]
    fn rotation_blinds_the_revoked_member() {
        let (mut founder, df, mut member, dm, mut revokee, dc) = restricted_board("rot");
        for m in founder.revoke_device(DeviceKey::from_seed(&[3u8; 32]).id(), &df) {
            let copy: MeshMsg = postcard::from_bytes(&postcard::to_allocvec(&m).unwrap()).unwrap();
            member.authorize_and_apply(copy, &dm);
            revokee.authorize_and_apply(m, &dc);
        }

        let after = founder.sign_mesh(lww("after.bin", b"epoch two")).unwrap();
        let copy: MeshMsg = postcard::from_bytes(&postcard::to_allocvec(&after).unwrap()).unwrap();
        member.authorize_and_apply(copy, &dm);
        revokee.authorize_and_apply(after, &dc);
        assert_eq!(std::fs::read(dm.join("after.bin")).unwrap(), b"epoch two");
        assert!(!dc.join("after.bin").exists(), "the revoked member can't open epoch 2");

        assert_eq!(member.epoch_held(), Some(2));
        assert_eq!(revokee.epoch_held(), Some(1));
        assert_eq!(revokee.epoch_known(), Some(2));

        for d in [&df, &dm, &dc] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// A member that has applied a revoke but not yet the rotation holds its writes
    /// (sealing under the old epoch would reach the removed device), then sends
    /// them sealed under the new epoch the moment it arrives.
    #[test]
    fn member_holds_writes_between_revoke_and_rotation() {
        let (mut founder, df, mut member, dm, _revokee, dc) = restricted_board("gap");
        // The swarm relays every announce: the member learns the revokee's wrap.
        for m in founder.auth_catchup() {
            member.authorize_and_apply(m, &dm);
        }
        std::fs::write(dm.join("gap.bin"), b"held").unwrap();
        let edit = member.local_change(&dm.join("gap.bin"), &dm).expect("a local edit");
        let out = founder.revoke_device(DeviceKey::from_seed(&[3u8; 32]).id(), &df);
        let (trust, epochs): (Vec<MeshMsg>, Vec<MeshMsg>) = out.into_iter().partition(|m| matches!(m, MeshMsg::Trust(_)));
        for m in trust {
            member.authorize_and_apply(m, &dm);
        }
        assert!(member.sign_local(edit).is_none(), "epoch 1 still wraps the revoked device");
        let mut released = Vec::new();
        for m in epochs {
            released.extend(member.authorize_and_apply(m, &dm).swarm);
        }
        assert!(
            released.iter().any(|m| matches!(m, MeshMsg::Sealed(s) if s.seq == 2)),
            "the held state goes out sealed under epoch 2"
        );
        for d in [&df, &dm, &dc] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// A hold that lifts without a new key (the revoked device is re-granted
    /// before the rotation reaches us) still sends the held writes.
    #[test]
    fn regrant_lifts_the_hold_and_resends() {
        let (mut founder, df, mut member, dm, _revokee, dc) = restricted_board("regrant");
        for m in founder.auth_catchup() {
            member.authorize_and_apply(m, &dm);
        }
        std::fs::write(dm.join("held.bin"), b"held").unwrap();
        let edit = member.local_change(&dm.join("held.bin"), &dm).expect("a local edit");
        let c_id = DeviceKey::from_seed(&[3u8; 32]).id();
        let revoke = founder.revoke_device(c_id, &df).into_iter().find(|m| matches!(m, MeshMsg::Trust(_))).unwrap();
        member.authorize_and_apply(revoke, &dm);
        assert!(member.sign_local(edit).is_none(), "held: epoch 1 wraps the revoked device");

        let regrant = founder.grant_device(c_id, &df).into_iter().find(|m| matches!(m, MeshMsg::Trust(_))).unwrap();
        let out = member.authorize_and_apply(regrant, &dm).swarm;
        assert!(
            out.iter().any(|m| matches!(m, MeshMsg::Sealed(s) if s.seq == 1)),
            "the hold lifted (no new key): held state goes out sealed"
        );
        for d in [&df, &dm, &dc] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// A tree delete is content, so it is gated like any write: a revoked device's sealed delete
    /// is rejected, an unsealed signed delete is rejected, and an authorized member's sealed delete
    /// (once it holds the current epoch key) lands.
    #[test]
    fn restricted_board_gates_deletes() {
        let (mut founder, df, mut member, dm, mut revokee, dc) = restricted_board("del");
        std::fs::write(df.join("x.bin"), b"v1").unwrap();
        let msg = founder.local_change(&df.join("x.bin"), &df).unwrap();
        let sealed = founder.sign_mesh(msg).unwrap();
        for (p, d) in [(&mut member, &dm), (&mut revokee, &dc)] {
            let copy: MeshMsg = postcard::from_bytes(&postcard::to_allocvec(&sealed).unwrap()).unwrap();
            p.authorize_and_apply(copy, d);
        }
        assert!(dm.join("x.bin").exists());
        assert!(dc.join("x.bin").exists());

        // The revokee removes x.bin and seals its delete under epoch 1 while still a member...
        std::fs::remove_file(dc.join("x.bin")).unwrap();
        assert!(revokee.detect_missing(&dc).is_empty());
        let del = revokee.detect_missing(&dc).remove(0);
        let del_bytes = postcard::to_allocvec(&del).unwrap();
        let sealed_old = revokee.sign_mesh(del).expect("still a member: it seals");
        assert!(matches!(&sealed_old, MeshMsg::Sealed(s) if s.seq == 1));

        // ...then is revoked (epoch 2 excludes it).
        let c_id = DeviceKey::from_seed(&[3u8; 32]).id();
        for m in founder.revoke_device(c_id, &df) {
            let copy: MeshMsg = postcard::from_bytes(&postcard::to_allocvec(&m).unwrap()).unwrap();
            member.authorize_and_apply(copy, &dm);
            revokee.authorize_and_apply(m, &dc);
        }
        // Post-rotation it can't seal at all: its delete is held, never sent.
        assert!(revokee.sign_mesh(postcard::from_bytes(&del_bytes).unwrap()).is_none(), "held: no epoch-2 key");
        // And the delete it sealed under epoch 1 is rejected on the trust-log author check.
        founder.authorize_and_apply(sealed_old, &df);
        assert!(df.join("x.bin").exists(), "a revoked device's delete never lands");

        // An unsealed signed Delete (no epoch wrapper at all) is rejected too.
        let member_key = DeviceKey::from_seed(&[2u8; 32]);
        let unsealed = MeshMsg::SignedSync(member_key.sign_write(del_bytes));
        founder.authorize_and_apply(unsealed, &df);
        assert!(df.join("x.bin").exists(), "an unsealed signed Delete is rejected on a restricted board");

        // The member removes x.bin; its delete is sealed under epoch 2 and lands.
        std::fs::remove_file(dm.join("x.bin")).unwrap();
        assert!(member.detect_missing(&dm).is_empty());
        let del_m = member.detect_missing(&dm).remove(0);
        let sealed_m = member.sign_local(del_m).expect("the member still holds epoch 2");
        assert!(matches!(&sealed_m, MeshMsg::Sealed(s) if s.seq == 2));
        founder.authorize_and_apply(sealed_m, &df);
        assert!(!df.join("x.bin").exists(), "the member's delete lands");

        for d in [&df, &dm, &dc] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// An open peer (no identity) can't read a restricted board's sealed content:
    /// it is dropped, nothing persists.
    #[test]
    fn keyless_restricted_peer_holds_local_edits_and_warns_once() {
        let mut keyless = restricted_peer(9);
        assert!(keyless.sign_local(lww("a.bin", b"1")).is_none(), "no key: nothing goes out");
        assert!(keyless.warned_keyless, "the held edit is reported");
        assert!(keyless.sign_local(lww("b.bin", b"2")).is_none());
    }

    /// The founder (seed 1) of a restricted board, holding epoch 1, no other members.
    fn founder_peer() -> TreePeer {
        let mut f = restricted_peer(1);
        f.add_trust(DeviceKey::from_seed(&[1u8; 32]).genesis());
        f.startup();
        f
    }

    fn request_from(seed: &[u8; 32], name: &str) -> MeshMsg {
        MeshMsg::Request(JoinRequest::create(&DeviceKey::from_seed(seed), name))
    }

    /// Request-to-join on the native peer: the joiner's signed request lands in the
    /// founder's list (once per device), and `approve_request` grants it AND wraps
    /// the current epoch to it, so the joiner can read.
    /// A wrapped member whose auth catch-up got lost keeps asking: the founder
    /// re-sends its trust log + the current epoch (once per `AUTH_RESEND_MIN_MS`),
    /// and the member can read again.
    #[test]
    fn a_wrapped_members_repeated_request_draws_the_auth_state_again() {
        let (df, dj) = (dir("resend-f"), dir("resend-j"));
        let mut founder = founder_peer();
        let joiner = restricted_peer(5);
        let jid = joiner.device_id().unwrap();
        founder.authorize_and_apply(joiner.read_request().unwrap(), &df);
        founder.approve_request(jid, &df);

        // The member never got the approval nor the wrap.
        let mut lost = restricted_peer(5);
        let out = founder.authorize_and_apply(lost.read_request().unwrap(), &df);
        assert!(out.swarm.iter().any(|m| matches!(m, MeshMsg::Trust(_))), "trust log re-sent");
        assert!(out.swarm.iter().any(|m| matches!(m, MeshMsg::Epoch(_))), "current epoch re-sent");
        for m in out.swarm {
            lost.authorize_and_apply(m, &dj);
        }
        assert_eq!(lost.epoch_held(), Some(1), "the member reads again");

        let again = founder.authorize_and_apply(restricted_peer(5).read_request().unwrap(), &df);
        assert!(again.swarm.is_empty(), "rate-limited: nothing within the window");
        for d in [&df, &dj] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    #[test]
    fn a_join_request_lands_in_the_inbox_and_approve_wraps_it_in() {
        let (df, dj) = (dir("inbox-f"), dir("inbox-j"));
        let mut founder = founder_peer();
        let mut joiner = restricted_peer(5);
        joiner.set_request_name("Bob");
        let jid = joiner.device_id().unwrap();

        founder.authorize_and_apply(joiner.read_request().expect("a keyless joiner asks"), &df);
        assert_eq!(founder.pending_requests().len(), 1);
        assert_eq!(founder.pending_requests()[0].request.name, "Bob");
        founder.authorize_and_apply(joiner.read_request().unwrap(), &df);
        assert_eq!(founder.pending_requests().len(), 1, "a repeated request keeps one entry");

        for m in founder.auth_catchup() {
            joiner.authorize_and_apply(m, &dj);
        }
        assert_eq!(joiner.epoch_held(), None, "not approved yet: no read key");

        let out = founder.approve_request(jid, &df);
        assert!(out.iter().any(|m| matches!(m, MeshMsg::Trust(_))), "approve grants");
        assert!(out.iter().any(|m| matches!(m, MeshMsg::Epoch(_))), "approve wraps the current epoch");
        assert!(founder.pending_requests().is_empty(), "a granted device leaves the list");
        assert!(founder.members().contains(&(jid, Role::Member)));

        for m in out {
            joiner.authorize_and_apply(m, &dj);
        }
        assert_eq!(joiner.epoch_held(), Some(1), "the approved joiner holds the read key");
        for d in [&df, &dj] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// Forged requests, our own request, and requests from already-authorized
    /// devices never enter the list; a grant by id clears a waiting entry.
    #[test]
    fn bad_or_already_authorized_requests_stay_out() {
        let df = dir("inbox-bad");
        let mut founder = founder_peer();

        let mut forged = JoinRequest::create(&DeviceKey::from_seed(&[5u8; 32]), "Mallory");
        forged.sig[0] ^= 1;
        founder.authorize_and_apply(MeshMsg::Request(forged), &df);

        let own = founder.my_request().unwrap().clone();
        founder.authorize_and_apply(MeshMsg::Request(own), &df);

        founder.grant_device(DeviceKey::from_seed(&[6u8; 32]).id(), &df);
        founder.authorize_and_apply(request_from(&[6u8; 32], "granted"), &df);
        assert!(founder.pending_requests().is_empty());

        founder.authorize_and_apply(request_from(&[7u8; 32], "later granted"), &df);
        assert_eq!(founder.pending_requests().len(), 1);
        founder.grant_device(DeviceKey::from_seed(&[7u8; 32]).id(), &df);
        assert!(founder.pending_requests().is_empty(), "grant by id clears the waiting entry");
        std::fs::remove_dir_all(&df).ok();
    }

    #[test]
    fn approve_without_a_pending_request_is_ignored() {
        let df = dir("approve-none");
        let mut founder = founder_peer();
        assert!(founder.approve_request([9u8; 32], &df).is_empty());
        assert_eq!(founder.members().len(), 1, "only the founder");
        std::fs::remove_dir_all(&df).ok();
    }

    /// A Member keeps the request list too (and shows it), but can't approve:
    /// approve refuses up front instead of announcing an approval that fails.
    #[test]
    fn approve_on_a_non_admin_peer_is_refused() {
        let (df, dm) = (dir("approve-member-f"), dir("approve-member-m"));
        let mut founder = founder_peer();
        let mut member = restricted_peer(5);
        let mid = member.device_id().unwrap();
        founder.authorize_and_apply(member.read_request().unwrap(), &df);
        for m in founder.auth_catchup().into_iter().chain(founder.approve_request(mid, &df)) {
            member.authorize_and_apply(m, &dm);
        }
        assert_eq!(member.members().len(), 2, "the member knows both devices");

        member.authorize_and_apply(request_from(&[8u8; 32], "Carol"), &dm);
        assert_eq!(member.pending_requests().len(), 1, "a Member sees the request");
        let carol = DeviceKey::from_seed(&[8u8; 32]).id();
        assert!(member.approve_request(carol, &dm).is_empty());
        assert_eq!(member.members().len(), 2, "nothing granted");
        assert_eq!(member.pending_requests().len(), 1, "the request stays for an Admin");
        for d in [&df, &dm] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    #[test]
    fn inbox_is_capped() {
        let df = dir("inbox-cap");
        let mut founder = founder_peer();
        for i in 0..REQUEST_INBOX_CAP + 5 {
            let mut s = [0u8; 32];
            s[0] = i as u8;
            s[1] = 0xAA;
            founder.authorize_and_apply(request_from(&s, "x"), &df);
        }
        assert_eq!(founder.pending_requests().len(), REQUEST_INBOX_CAP);
        assert!(founder.warned_inbox_full);
        std::fs::remove_dir_all(&df).ok();
    }

    /// The safety-code hijack: fill the list, let the victim's request drop, then
    /// re-sign a listed entry so its code matches the victim's. A full list refuses
    /// the re-sign, and once anything was dropped the state reports
    /// `inboxOverflow`, which makes approve-by-code refuse (approve by id still works).
    #[test]
    fn a_full_inbox_refuses_renames_and_disables_approve_by_code() {
        use crate::sync::control::resolve_approve_target;
        let df = dir("inbox-overflow");
        let mut founder = founder_peer();
        let seed = |i: usize| {
            let mut s = [0u8; 32];
            s[0] = i as u8;
            s[1] = 0xBB;
            s
        };
        for i in 0..REQUEST_INBOX_CAP {
            founder.authorize_and_apply(request_from(&seed(i), "junk"), &df);
        }
        assert_eq!(founder.pending_requests().len(), REQUEST_INBOX_CAP);
        assert_eq!(founder.auth_state_json().unwrap()["inboxOverflow"], false, "full, but nothing dropped yet");

        founder.authorize_and_apply(request_from(&seed(0), "renamed"), &df);
        assert_eq!(founder.pending_requests()[0].request.name, "junk", "a full list refuses re-signs");

        founder.authorize_and_apply(request_from(&[0xEEu8; 32], "victim"), &df);
        assert_eq!(founder.pending_requests().len(), REQUEST_INBOX_CAP, "the new request is dropped");
        let state = founder.auth_state_json().unwrap();
        assert_eq!(state["inboxOverflow"], true);

        let listed = &founder.pending_requests()[3];
        let code = listed.safety.clone();
        assert_eq!(code, listed.request.safety_code(), "the cached code is the real one");
        let listed = &listed.request;
        let err = resolve_approve_target(Some(&state), &code).unwrap_err();
        assert!(err.contains("overflowed"), "{err}");
        let by_id = resolve_approve_target(Some(&state), &hex32(&listed.device_id)).unwrap();
        assert_eq!(by_id.0, listed.device_id, "approve by device id still works");

        // Sticky: freeing a slot doesn't make codes trustworthy again.
        let first = founder.pending_requests()[0].request.device_id;
        founder.approve_request(first, &df);
        assert_eq!(founder.auth_state_json().unwrap()["inboxOverflow"], true);
        std::fs::remove_dir_all(&df).ok();
    }

    #[test]
    fn a_renamed_request_replaces_the_old_one() {
        let df = dir("inbox-rename");
        let mut founder = founder_peer();
        founder.authorize_and_apply(request_from(&[5u8; 32], "A"), &df);
        founder.authorize_and_apply(request_from(&[5u8; 32], "B"), &df);
        assert_eq!(founder.pending_requests().len(), 1);
        assert_eq!(founder.pending_requests()[0].request.name, "B");
        std::fs::remove_dir_all(&df).ok();
    }

    /// Granted by id before an Admin knew our wrap key: the Trust entry that
    /// authorizes us makes us re-announce our request, so the Admin can wrap us in.
    #[test]
    fn being_granted_prompts_a_keyless_device_to_re_announce() {
        let (df, dj) = (dir("regrant-f"), dir("regrant-j"));
        let mut founder = founder_peer();
        let mut joiner = restricted_peer(5);
        for m in founder.auth_catchup() {
            joiner.authorize_and_apply(m, &dj);
        }
        let jid = joiner.device_id().unwrap();
        let trust = founder.grant_device(jid, &df).into_iter().find(|m| matches!(m, MeshMsg::Trust(_))).unwrap();
        let out = joiner.authorize_and_apply(trust, &dj);
        assert!(out.swarm.iter().any(|m| matches!(m, MeshMsg::Request(_))), "the newly authorized device re-announces");
        for d in [&df, &dj] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    #[test]
    fn auth_state_json_reports_members_requests_and_my_request() {
        let df = dir("state-json");
        let mut founder = founder_peer();
        let mut joiner = restricted_peer(5);
        joiner.set_request_name("Bob");
        let req = joiner.my_request().unwrap().clone();
        founder.authorize_and_apply(MeshMsg::Request(req.clone()), &df);

        let f = founder.auth_state_json().unwrap();
        assert_eq!(f["role"], "admin");
        assert_eq!(f["epoch"], 1);
        assert_eq!(f["canRead"], true);
        assert_eq!(f["requests"][0]["safety"], req.safety_code());
        assert_eq!(f["requests"][0]["name"], "Bob");
        assert_eq!(f["members"][0]["founder"], true);
        assert_eq!(f["members"][0]["me"], true);
        assert!(f["myRequest"].is_null(), "an authorized device isn't asking");
        assert_eq!(f["access"], "restricted");
        assert_eq!(f["canWrite"], true);

        let j = joiner.auth_state_json().unwrap();
        assert!(j["role"].is_null());
        assert_eq!(j["canWrite"], false);
        assert_eq!(j["myRequest"]["name"], "Bob");
        assert_eq!(j["myRequest"]["safety"], req.safety_code());
        assert_eq!(j["canRead"], false);

        assert!(TreePeer::new().auth_state_json().is_none());
        std::fs::remove_dir_all(&df).ok();
    }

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
        l.set_board(BoardBinding::legacy(BOARD));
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

    /// Pins `.riftpipe-auth.json`'s exact keys (top level, members, requests,
    /// myRequest), so no key material — `enc_pub`, a seed, a wrapped key — can
    /// slip into the machine-local snapshot unnoticed.
    #[test]
    fn auth_state_json_has_exactly_the_documented_keys() {
        fn keys(v: &serde_json::Value) -> Vec<&str> {
            let mut k: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
            k.sort_unstable();
            k
        }
        let df = dir("state-keys");
        let mut founder = founder_peer();
        let mut joiner = restricted_peer(5);
        joiner.set_request_name("Bob");
        founder.authorize_and_apply(joiner.read_request().unwrap(), &df);

        let f = founder.auth_state_json().unwrap();
        assert_eq!(
            keys(&f),
            [
                "access",
                "canRead",
                "canWrite",
                "device",
                "epoch",
                "founder",
                "inboxOverflow",
                "members",
                "myRequest",
                "requests",
                "restricted",
                "role",
                "version"
            ]
        );
        assert_eq!(keys(&f["members"][0]), ["device", "founder", "me", "role"]);
        assert_eq!(keys(&f["requests"][0]), ["device", "name", "safety"]);
        let j = joiner.auth_state_json().unwrap();
        assert_eq!(keys(&j), keys(&f));
        assert_eq!(keys(&j["myRequest"]), ["name", "safety"]);
        std::fs::remove_dir_all(&df).ok();
    }

    #[test]
    fn request_name_is_cleaned() {
        let mut p = restricted_peer(5);
        p.set_request_name("  Bob\u{7} ");
        let req = p.my_request().unwrap();
        assert_eq!(req.name, "Bob?");
        assert!(req.verify(), "re-signed over the cleaned name");
    }

    /// The safety code hashes the signed name while Admins see the cleaned one,
    /// so only requests whose signed name is already canonical (and small) get in:
    /// no invisible suffix to grind a chosen code with, no megabyte names held.
    #[test]
    fn requests_with_non_canonical_names_stay_out() {
        let df = dir("inbox-canon");
        let mut founder = founder_peer();
        let huge = "x".repeat(1_000_000);
        for (i, name) in ["Bob ", "Bob\u{3000}", "Bob\u{200B}", "Bob\u{202E}", "\u{7}Bob", huge.as_str()]
            .into_iter()
            .enumerate()
        {
            founder.authorize_and_apply(request_from(&[20 + i as u8; 32], name), &df);
        }
        assert!(founder.pending_requests().is_empty());
        assert!(founder.warned_bad_name);

        founder.authorize_and_apply(request_from(&[30u8; 32], ""), &df);
        founder.authorize_and_apply(request_from(&[31u8; 32], "Bob"), &df);
        assert_eq!(founder.pending_requests().len(), 2, "browser (\"\") and cleaned CLI names get in");
        std::fs::remove_dir_all(&df).ok();
    }

    /// A Hello's replies go to the whole swarm, like a Resync answer: a
    /// neighbors-only reply can miss an asker that plumtree holds as lazy (see
    /// `Outbound`) — the restricted CLI host-restart e2e lost gap edits that way.
    #[test]
    fn hello_replies_go_to_the_whole_swarm() {
        let d = dir("hello-scope");
        std::fs::write(d.join("a.md"), "# a\n").unwrap();
        let mut peer = TreePeer::new();
        peer.seed(&d);
        let out = peer.authorize_and_apply(MeshMsg::Sync(SyncMsg::Hello { versions: vec![], lww_versions: vec![] }), &d);
        assert!(
            out.swarm.iter().any(|m| matches!(m, MeshMsg::Sync(SyncMsg::TextDelta { path, .. }) if path == "a.md")),
            "the asker's missing doc goes swarm-wide"
        );
        let out = peer.authorize_and_apply(MeshMsg::Sync(SyncMsg::Resync { path: "a.md".into() }), &d);
        assert!(!out.swarm.is_empty(), "a Resync answer reaches whoever asked, anywhere in the swarm");
        std::fs::remove_dir_all(&d).ok();
    }

    /// A `Hello` naming a tombstoned path draws its `Delete` back, like any other reply: swarm-wide,
    /// keyed so several neighbors' Hellos collapse to one re-assert in the outbound queue.
    #[test]
    fn hello_naming_a_tombstone_gets_the_delete_swarm_wide() {
        let d = dir("hello-tomb");
        std::fs::write(d.join("a.md"), "# a\n").unwrap();
        let mut peer = TreePeer::new();
        peer.seed(&d);
        std::fs::remove_file(d.join("a.md")).unwrap();
        assert!(peer.detect_missing(&d).is_empty(), "needs two checks");
        assert_eq!(peer.detect_missing(&d).len(), 1);

        let out = peer.authorize_and_apply(
            MeshMsg::Sync(SyncMsg::Hello { versions: vec![("a.md".into(), vec![])], lww_versions: vec![] }),
            &d,
        );
        assert_eq!(out.hello, Some(HelloCmp { we_ahead: true, they_ahead: false }));
        let (key, msg) = out.keyed_swarm().next().expect("a reply");
        match msg {
            MeshMsg::Sync(SyncMsg::Delete { path, .. }) => assert_eq!(path, "a.md"),
            _ => panic!("expected a Delete"),
        }
        assert!(key.unwrap().starts_with("del:a.md:"));
        std::fs::remove_dir_all(&d).ok();
    }

    /// Anti-entropy input: an applied Hello reports which side is ahead, and the
    /// reply carries a write the other side never received.
    #[test]
    fn ae_hello_reports_divergence_and_pulls_the_missing_write() {
        let (da, db) = (dir("ae-open-a"), dir("ae-open-b"));
        let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
        std::fs::write(da.join("x.toml"), "v1").unwrap();
        a.local_change(&da.join("x.toml"), &da).expect("a local write"); // never delivered

        let out = a.authorize_and_apply(b.sign_mesh(b.hello()).unwrap(), &da);
        assert_eq!(out.hello, Some(HelloCmp { we_ahead: true, they_ahead: false }));
        assert_eq!(out.swarm.len(), 1, "a answers b's Hello with the missed write");

        let at_b = b.authorize_and_apply(a.sign_mesh(a.hello()).unwrap(), &db);
        assert_eq!(at_b.hello, Some(HelloCmp { we_ahead: false, they_ahead: true }));

        let generation = b.generation();
        for m in out.swarm {
            b.authorize_and_apply(m, &db);
        }
        assert_eq!(std::fs::read(db.join("x.toml")).unwrap(), b"v1");
        assert!(b.generation() > generation, "the repaired write moves b's generation");
        let again = b.authorize_and_apply(a.sign_mesh(a.hello()).unwrap(), &db);
        assert!(again.hello.expect("a Hello is compared").consistent());

        for d in [&da, &db] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// A merged file whose disk write failed is written on a later message, even
    /// a duplicate that merges nothing (and so persists nothing by itself).
    #[test]
    fn failed_merge_write_is_retried_on_a_later_message() {
        let (da, db) = (dir("wfail-a"), dir("wfail-b"));
        let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
        std::fs::write(da.join("x.toml"), "v1").unwrap();
        let msg = a.local_change(&da.join("x.toml"), &da).expect("a local write");
        let bytes = postcard::to_allocvec(&msg).unwrap();
        std::fs::create_dir_all(db.join("x.toml")).unwrap(); // a dir in the way: the write fails
        b.apply_and_persist(postcard::from_bytes(&bytes).unwrap(), &db);
        assert!(db.join("x.toml").is_dir(), "the write failed");
        std::fs::remove_dir_all(db.join("x.toml")).unwrap();
        b.apply_and_persist(postcard::from_bytes(&bytes).unwrap(), &db); // a duplicate: merges nothing
        assert_eq!(std::fs::read(db.join("x.toml")).unwrap(), b"v1", "the failed write was retried");
        for d in [&da, &db] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// A `remove_file` failure (anything but `NotFound`) is retried before every later apply,
    /// mirroring a failed merge write (D10): `seen` and the old (not yet `Deleted`) record are kept
    /// in the meantime, so the still-present file is never mistaken for a local re-creation.
    #[test]
    #[cfg(unix)]
    fn failed_remove_is_retried_and_never_recreates() {
        use std::os::unix::fs::PermissionsExt;
        let (da, db) = (dir("rmfail-a"), dir("rmfail-b"));
        let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
        std::fs::create_dir_all(da.join("sub")).unwrap();
        std::fs::write(da.join("sub/x.toml"), "v1").unwrap();
        let msg = a.local_change(&da.join("sub/x.toml"), &da).expect("a local write");
        assert!(b.apply_and_persist(msg, &db).is_empty());
        assert!(db.join("sub/x.toml").exists());

        std::fs::remove_file(da.join("sub/x.toml")).unwrap();
        assert!(a.detect_missing(&da).is_empty());
        let del = a.detect_missing(&da).remove(0);

        std::fs::set_permissions(db.join("sub"), std::fs::Permissions::from_mode(0o555)).unwrap();
        let del_bytes = postcard::to_allocvec(&del).unwrap();
        b.apply_and_persist(del, &db);
        assert!(db.join("sub/x.toml").exists(), "the remove failed (no write permission on the parent dir)");
        let rec = std::fs::read(record_path(&db.join(SYNC_DIR), "sub/x.toml")).unwrap();
        let decoded: DurablePath = postcard::from_bytes(&rec).unwrap();
        assert!(matches!(decoded.kind, DurableKind::Lww { .. }), "the record is kept, not Deleted");
        assert!(
            b.local_change(&db.join("sub/x.toml"), &db).is_none(),
            "seen was kept, so the still-present file doesn't look recreated"
        );

        std::fs::set_permissions(db.join("sub"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let dup: SyncMsg = postcard::from_bytes(&del_bytes).unwrap(); // a duplicate Delete: a no-op by itself
        b.apply_and_persist(dup, &db);
        assert!(!db.join("sub/x.toml").exists(), "the retry removed the file");
        assert!(!db.join("sub").exists(), "pruned");
        let rec = std::fs::read(record_path(&db.join(SYNC_DIR), "sub/x.toml")).unwrap();
        let decoded: DurablePath = postcard::from_bytes(&rec).unwrap();
        assert!(matches!(decoded.kind, DurableKind::Deleted { .. }));

        for d in [&da, &db] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// A delete that failed to remove its file and waits for a retry never removes the file once
    /// the user edits it (the edit re-creates it): the retry is dropped.
    #[test]
    #[cfg(unix)]
    fn failed_remove_retry_never_deletes_a_recreated_file() {
        use std::os::unix::fs::PermissionsExt;
        let (da, db) = (dir("rmfail-recreate-a"), dir("rmfail-recreate-b"));
        let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
        std::fs::create_dir_all(da.join("sub")).unwrap();
        std::fs::write(da.join("sub/x.toml"), "v1").unwrap();
        let msg = a.local_change(&da.join("sub/x.toml"), &da).expect("a local write");
        assert!(b.apply_and_persist(msg, &db).is_empty());
        std::fs::remove_file(da.join("sub/x.toml")).unwrap();
        assert!(a.detect_missing(&da).is_empty());
        let del = a.detect_missing(&da).remove(0);
        let del_bytes = postcard::to_allocvec(&del).unwrap();

        std::fs::set_permissions(db.join("sub"), std::fs::Permissions::from_mode(0o555)).unwrap();
        b.apply_and_persist(del, &db);
        assert!(db.join("sub/x.toml").exists(), "the remove failed and waits for a retry");
        std::fs::write(db.join("sub/x.toml"), "v2 by b").unwrap(); // the file itself stays writable
        assert!(b.local_change(&db.join("sub/x.toml"), &db).is_some(), "the edit re-creates it");
        std::fs::set_permissions(db.join("sub"), std::fs::Permissions::from_mode(0o755)).unwrap();

        b.apply_and_persist(postcard::from_bytes(&del_bytes).unwrap(), &db); // any later message
        assert_eq!(std::fs::read(db.join("sub/x.toml")).unwrap(), b"v2 by b", "the retry never ran");
        assert!(!b.syncer.is_tombstoned("sub/x.toml"));
        for d in [&da, &db] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// A failed remove's retry spares an edit saved since that the watcher hasn't reported yet:
    /// the changed file is re-created (and pushed), not removed.
    #[test]
    #[cfg(unix)]
    fn failed_remove_retry_spares_an_unreported_edit() {
        use std::os::unix::fs::PermissionsExt;
        let (da, db) = (dir("rmfail-unreported-a"), dir("rmfail-unreported-b"));
        let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
        std::fs::create_dir_all(da.join("sub")).unwrap();
        std::fs::write(da.join("sub/x.toml"), "v1").unwrap();
        let msg = a.local_change(&da.join("sub/x.toml"), &da).expect("a local write");
        assert!(b.apply_and_persist(msg, &db).is_empty());
        std::fs::remove_file(da.join("sub/x.toml")).unwrap();
        assert!(a.detect_missing(&da).is_empty());
        let del = a.detect_missing(&da).remove(0);
        let del_bytes = postcard::to_allocvec(&del).unwrap();

        std::fs::set_permissions(db.join("sub"), std::fs::Permissions::from_mode(0o555)).unwrap();
        b.apply_and_persist(del, &db);
        assert!(db.join("sub/x.toml").exists(), "the remove failed and waits for a retry");
        std::fs::write(db.join("sub/x.toml"), "v2 by b").unwrap(); // saved; no watcher event yet
        std::fs::set_permissions(db.join("sub"), std::fs::Permissions::from_mode(0o755)).unwrap();

        let replies = b.apply_and_persist(postcard::from_bytes(&del_bytes).unwrap(), &db);
        assert_eq!(std::fs::read(db.join("sub/x.toml")).unwrap(), b"v2 by b", "the edit survives the retry");
        assert!(!b.syncer.is_tombstoned("sub/x.toml"));
        assert!(
            replies.iter().any(|m| matches!(m, SyncMsg::Lww { path, .. } if path == "sub/x.toml")),
            "the re-creation is pushed"
        );
        for d in [&da, &db] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// A 128×128 white PNG with `tiles` (tile coords) filled in their colours.
    fn png_with(tiles: &[((u32, u32), [u8; 4])]) -> Vec<u8> {
        let mut px = [255u8; 4].repeat(128 * 128);
        for &((tx, ty), c) in tiles {
            for y in ty * 64..(ty + 1) * 64 {
                for x in tx * 64..(tx + 1) * 64 {
                    let i = ((y * 128 + x) * 4) as usize;
                    px[i..i + 4].copy_from_slice(&c);
                }
            }
        }
        riftpipe_core::file_types::binary::image::encode_rgba(128, 128, &px)
    }

    fn pixel_at(path: &Path, x: u32, y: u32) -> [u8; 4] {
        let img = riftpipe_core::file_types::binary::image::decode_rgba(&std::fs::read(path).unwrap()).expect("a decodable PNG");
        let i = ((y * img.w + x) * 4) as usize;
        [img.px[i], img.px[i + 1], img.px[i + 2], img.px[i + 3]]
    }

    /// A `.png` change ships as a tile patch on the strategy channel, and the receiver writes the
    /// merged image as a canonical PNG plus its durable record.
    #[test]
    fn image_change_ships_tiles_and_merge_writes_canonical_png() {
        let (da, db) = (dir("img-ship-a"), dir("img-ship-b"));
        let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
        std::fs::write(da.join("pic.png"), png_with(&[((0, 0), [255, 0, 0, 255])])).unwrap();
        let msg = a.local_change(&da.join("pic.png"), &da).expect("a local image write");
        assert!(matches!(&msg, SyncMsg::StratDelta { path, .. } if path == "pic.png"));
        assert!(b.apply_and_persist(msg, &db).is_empty());
        assert_eq!(pixel_at(&db.join("pic.png"), 10, 10), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&db.join("pic.png"), 70, 70), [255, 255, 255, 255]);
        assert!(record_path(&b.records_dir(&db), "pic.png").exists(), "the record is saved");
        assert!(matches!(b.syncer.durable("pic.png").unwrap().kind, DurableKind::Image { .. }));
        // Undecodable bytes ship nothing.
        std::fs::write(da.join("junk.png"), b"not a png").unwrap();
        assert!(a.local_change(&da.join("junk.png"), &da).is_none());
        for d in [&da, &db] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// An image edit saved on B but not yet scanned survives an arriving tile patch: B observes
    /// its disk before merging, so both tiles land and B's edit goes back out.
    #[test]
    fn unscanned_image_edit_survives_an_arriving_tile_delta() {
        let (da, db) = (dir("img-unscanned-a"), dir("img-unscanned-b"));
        let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
        std::fs::write(da.join("pic.png"), png_with(&[])).unwrap();
        let base = a.local_change(&da.join("pic.png"), &da).unwrap();
        b.apply_and_persist(base, &db);
        std::fs::write(db.join("pic.png"), png_with(&[((1, 1), [0, 0, 255, 255])])).unwrap(); // no scan yet
        std::fs::write(da.join("pic.png"), png_with(&[((0, 0), [255, 0, 0, 255])])).unwrap();
        let red = a.local_change(&da.join("pic.png"), &da).unwrap();
        let replies = b.apply_and_persist(red, &db);
        assert_eq!(pixel_at(&db.join("pic.png"), 10, 10), [255, 0, 0, 255]);
        assert_eq!(pixel_at(&db.join("pic.png"), 70, 70), [0, 0, 255, 255], "B's unscanned edit survives");
        assert!(
            replies.iter().any(|m| matches!(m, SyncMsg::StratDelta { path, .. } if path == "pic.png")),
            "B's edit is pushed"
        );
        for d in [&da, &db] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// An undecodable file saved over a synced PNG is kept: a peer's merge doesn't overwrite
    /// it. Once a decodable (but older-based) copy is saved again, the peer's merged tile is
    /// kept rather than reverted, and the merged image is written back to disk.
    #[test]
    fn undecodable_overwrite_is_kept_then_a_stale_save_keeps_merged_tiles() {
        let (da, db) = (dir("img-undecodable-a"), dir("img-undecodable-b"));
        let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
        std::fs::write(da.join("pic.png"), png_with(&[])).unwrap();
        let base = a.local_change(&da.join("pic.png"), &da).unwrap();
        b.apply_and_persist(base, &db);
        std::fs::write(db.join("pic.png"), b"GIF89a not a png").unwrap(); // unscanned
        std::fs::write(da.join("pic.png"), png_with(&[((0, 0), [255, 0, 0, 255])])).unwrap();
        let red = a.local_change(&da.join("pic.png"), &da).unwrap();
        b.apply_and_persist(red, &db);
        assert_eq!(std::fs::read(db.join("pic.png")).unwrap(), b"GIF89a not a png", "the user's file is kept");
        // B saves its old (pre-red) copy plus its own blue tile.
        std::fs::write(db.join("pic.png"), png_with(&[((1, 1), [0, 0, 255, 255])])).unwrap();
        let pushed = b.local_changes(&db.join("pic.png"), &db);
        assert_eq!(pushed.len(), 1, "B's blue tile ships");
        assert_eq!(pixel_at(&db.join("pic.png"), 10, 10), [255, 0, 0, 255], "the merged red tile is written back");
        assert_eq!(pixel_at(&db.join("pic.png"), 70, 70), [0, 0, 255, 255]);
        a.apply_and_persist(pushed.into_iter().next().unwrap(), &da);
        assert_eq!(std::fs::read(da.join("pic.png")).unwrap(), std::fs::read(db.join("pic.png")).unwrap());
        for d in [&da, &db] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// A Hello's `Lww` reply carries its path's coalescing key, so the same reply
    /// to several neighbors' Hellos collapses in the outbound queue.
    #[test]
    fn hello_lww_replies_carry_their_coalescing_key() {
        let (da, db) = (dir("ae-key-a"), dir("ae-key-b"));
        let (mut a, b) = (TreePeer::new(), TreePeer::new());
        std::fs::write(da.join("x.toml"), "v1").unwrap();
        a.local_change(&da.join("x.toml"), &da).expect("a local write");
        std::fs::write(da.join("n.md"), "# n\n").unwrap();
        a.local_change(&da.join("n.md"), &da).expect("a local text write");
        let out = a.authorize_and_apply(b.sign_mesh(b.hello()).unwrap(), &da);
        let keys: Vec<Option<String>> = out.keyed_swarm().map(|(k, _)| k).collect();
        assert_eq!(keys.len(), 2, "both files go back");
        assert!(keys.contains(&Some("lww:x.toml".into())), "the LWW reply is keyed: {keys:?}");
        assert!(keys.contains(&None), "a text delta stays unkeyed: {keys:?}");

        let mut q = riftpipe_core::sync::outqueue::OutQueue::new();
        for _ in 0..3 {
            let out = a.authorize_and_apply(b.sign_mesh(b.hello()).unwrap(), &da);
            for (key, m) in out.keyed_swarm() {
                q.push(riftpipe_core::sync::outqueue::Scope::Swarm, key, &m);
            }
        }
        assert_eq!(q.coalesced(), 2, "three identical LWW replies leave one queued");
        for d in [&da, &db] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// On a restricted board the Hello travels sealed and is still compared; the
    /// sealed reply repairs the missed write; an unsealed Hello is never compared.
    #[test]
    fn ae_hello_is_sealed_and_compared_on_a_restricted_board() {
        let (mut founder, df, mut member, dm, _revokee, dc) = restricted_board("ae");
        std::fs::write(dm.join("m.bin"), "v1").unwrap();
        member.local_change(&dm.join("m.bin"), &dm).expect("a local write");
        std::fs::write(dm.join("m.bin"), "v2").unwrap();
        member.local_change(&dm.join("m.bin"), &dm).expect("a local change"); // the founder misses both

        let member_hello = member.sign_mesh(member.hello()).expect("a wrapped member seals");
        assert!(matches!(member_hello, MeshMsg::Sealed(_)));
        let at_founder = founder.authorize_and_apply(member_hello, &df);
        assert!(at_founder.hello.expect("a sealed Hello is compared").they_ahead);

        let founder_hello = founder.sign_mesh(founder.hello()).expect("the founder seals");
        let at_member = member.authorize_and_apply(founder_hello, &dm);
        assert!(at_member.hello.expect("a sealed Hello is compared").we_ahead);
        assert!(at_member.swarm.iter().any(|m| matches!(m, MeshMsg::Sealed(_))), "the repair goes out sealed");

        for m in at_member.swarm {
            founder.authorize_and_apply(m, &df);
        }
        assert_eq!(std::fs::read(df.join("m.bin")).unwrap(), b"v2", "the missed write reaches the founder");

        let member_key = DeviceKey::from_seed(&[2u8; 32]);
        let unsealed = MeshMsg::SignedSync(member_key.sign_write(postcard::to_allocvec(&member.hello()).unwrap()));
        assert_eq!(founder.authorize_and_apply(unsealed, &df).hello, None, "an unsealed Hello is dropped unread");

        for d in [&df, &dm, &dc] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    #[test]
    fn open_peer_ignores_sealed_content() {
        use riftpipe_core::security::epoch::SealedMsg;
        let d = dir("open-sealed");
        let mut peer = TreePeer::new();
        let out = peer.authorize_and_apply(MeshMsg::Sealed(SealedMsg { seq: 1, id: [0; 8], body: vec![1] }), &d);
        assert!(out.swarm.is_empty());
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0, "nothing persisted");
        std::fs::remove_dir_all(&d).ok();
    }

    /// Open mode (the default — no identity, `LinkEditor`) is unchanged:
    /// plain unsigned writes still apply, so the shipped kanban flow keeps working.
    #[test]
    fn open_mode_still_accepts_unsigned_writes() {
        let d = dir("open");
        let mut peer = TreePeer::new(); // no identity
        let plain = MeshMsg::Sync(SyncMsg::Lww { path: "open.bin".into(), version: 1000, bytes: b"z".to_vec() });
        peer.authorize_and_apply(plain, &d);
        assert_eq!(std::fs::read(d.join("open.bin")).unwrap(), b"z", "open mode applies unsigned writes");
        std::fs::remove_dir_all(&d).ok();
    }

    /// Drive two crossed TreePeers over a mock link: feed `feed` (paths
    /// relative to `da`) to A as watcher events, run both sessions until
    /// `settled()` holds, keep pumping briefly so in-flight messages land, then
    /// tear down by dropping A's send half — B's `source.recv()` sees the
    /// close and its `run()` returns (the session-end path under test).
    async fn converge(da: &Path, db: &Path, feed: &[&str], settled: impl Fn() -> bool) {
        let (la, lb) = mock_pair();
        let (mut sink_a, mut source_a) = la.into_halves();
        let (mut sink_b, mut source_b) = lb.into_halves();

        let (tx_a, mut rx_a) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
        let (_tx_b, mut rx_b) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
        for f in feed {
            tx_a.send(da.join(f)).unwrap();
        }

        let db_owned = db.to_path_buf();
        let b_task = tokio::spawn(async move {
            let mut pb = TreePeer::new();
            run(&mut pb, &mut rx_b, false, &mut sink_b, &mut source_b, &db_owned)
                .await
                .expect("B's session ends cleanly when A hangs up");
        });

        {
            let mut pa = TreePeer::new();
            let run_a = run(&mut pa, &mut rx_a, false, &mut sink_a, &mut source_a, da);
            tokio::pin!(run_a);
            loop {
                tokio::select! {
                    r = &mut run_a => panic!("A's session ended early: {r:?}"),
                    _ = sleep(Duration::from_millis(20)) => {
                        if settled() {
                            break;
                        }
                    }
                }
            }
            // Settled — keep both sides pumping a little longer so anything
            // still in flight (e.g. a wrongly-pushed dotfile) would land and
            // be caught by the assertions.
            tokio::select! {
                r = &mut run_a => panic!("A's session ended early: {r:?}"),
                _ = sleep(Duration::from_millis(300)) => {}
            }
        } // run_a dropped here, releasing the borrow on sink_a
        drop(sink_a); // close B's source → B's run() returns
        b_task.await.unwrap();
    }

    fn at_lines(text: &str) -> usize {
        text.lines().filter(|l| l.starts_with('@')).count()
    }

    /// Session agents (also the WAL writer ids, which stay in a log forever) are 64-bit random:
    /// a collision between two sessions' ids would be an accidental equivocation.
    #[test]
    fn session_writer_ids_are_64_bit() {
        let mut p = TreePeer::new();
        let Some(SyncMsg::WalFrames { frames, .. }) = p.syncer.local_wal("x.wal", &["a"]) else {
            panic!("expected WalFrames")
        };
        let w = &frames[0].writer;
        assert_eq!(w.len(), 17, "n + 16 hex digits: {w}");
        assert!(w.starts_with('n') && w[1..].bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn wal_raw_lines_are_framed_and_rewritten() {
        let d = dir("wal-raw");
        let f = d.join("log.wal");
        std::fs::write(&f, "a\nb\n").unwrap();
        let mut p = TreePeer::new();
        let Some(SyncMsg::WalFrames { frames, .. }) = p.local_change(&f, &d) else {
            panic!("expected WalFrames")
        };
        assert_eq!(frames.len(), 2);
        let text = std::fs::read_to_string(&f).unwrap();
        assert_eq!(at_lines(&text), 2, "both raw lines framed: {text:?}");
        assert!(text.lines().all(|l| l.starts_with('@')), "no raw line left: {text:?}");
        assert!(p.local_change(&f, &d).is_none(), "the rewrite is not a new local change");
        assert!(!record_path(&d.join(SYNC_DIR), "log.wal").exists(), "a .wal log keeps no record");
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn wal_merge_keeps_unreported_local_appends() {
        let (da, db) = (dir("wal-merge-a"), dir("wal-merge-b"));
        std::fs::write(da.join("log.wal"), "x\n").unwrap();
        let mut a = TreePeer::new();
        let a_msg = a.local_change(&da.join("log.wal"), &da).expect("A frames x");

        let mut b = TreePeer::new();
        b.seed(&db);
        std::fs::write(db.join("log.wal"), "y\n").unwrap(); // appended, not yet reported
        let replies = b.apply_and_persist(a_msg, &db);
        let sent_y = replies.iter().any(|m| match m {
            SyncMsg::WalFrames { frames, .. } => frames.iter().any(|f| f.payload == b"y"),
            _ => false,
        });
        assert!(sent_y, "the unreported append is framed and sent, not overwritten");
        let text = std::fs::read_to_string(db.join("log.wal")).unwrap();
        assert_eq!(at_lines(&text), 2, "x and y: {text:?}");
        assert!(text.lines().any(|l| l.ends_with(" x")) && text.lines().any(|l| l.ends_with(" y")));
        std::fs::remove_dir_all(&da).ok();
        std::fs::remove_dir_all(&db).ok();
    }

    #[test]
    fn wal_file_deleted_is_rewritten_not_tombstoned() {
        let d = dir("wal-del");
        let f = d.join("log.wal");
        std::fs::write(&f, "one\n").unwrap();
        let mut p = TreePeer::new();
        p.seed(&d);
        std::fs::remove_file(&f).unwrap();
        assert!(p.detect_missing(&d).is_empty());
        assert!(p.detect_missing(&d).is_empty(), "no Delete for a .wal log");
        let text = std::fs::read_to_string(&f).expect("rewritten from the synced frames");
        assert_eq!(at_lines(&text), 1);
        assert!(!p.syncer.is_tombstoned("log.wal"));
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn wal_seed_drops_old_records() {
        let d = dir("wal-rec");
        let records = d.join(SYNC_DIR);
        std::fs::create_dir_all(&records).unwrap();
        let rec = DurablePath { path: "log.wal".into(), kind: DurableKind::Lww { version: 1 }, disk: [0; 32] };
        let rp = record_path(&records, "log.wal");
        std::fs::write(&rp, postcard::to_allocvec(&rec).unwrap()).unwrap();
        std::fs::write(d.join("log.wal"), "z\n").unwrap();
        let mut p = TreePeer::new();
        p.seed(&d);
        assert!(!rp.exists(), "a pre-v7 record for a .wal path is dropped");
        assert_eq!(p.syncer.wal_entries("log.wal").len(), 1);
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn restricted_board_seals_wal_frames() {
        let (mut founder, df, member, dm, revokee, dc) = restricted_board("walauth");
        let mut author = Syncer::new("m");
        let msg = author.local_wal("log.wal", &["v"]).unwrap();
        let sealed = member.sign_mesh(msg).expect("a wrapped member seals");
        assert!(matches!(sealed, MeshMsg::Sealed(_)));
        founder.authorize_and_apply(sealed, &df);
        let text = std::fs::read_to_string(df.join("log.wal")).expect("sealed WAL frames persisted");
        assert!(text.lines().any(|l| l.ends_with(" v")), "{text:?}");

        let other = author.local_wal("other.wal", &["w"]).unwrap();
        let other_bytes = postcard::to_allocvec(&other).unwrap();
        let member_key = DeviceKey::from_seed(&[2u8; 32]);
        founder.authorize_and_apply(MeshMsg::SignedSync(member_key.sign_write(other_bytes)), &df);
        founder.authorize_and_apply(MeshMsg::Sync(other), &df);
        assert!(!df.join("other.wal").exists(), "unsealed or unsigned WAL frames dropped on a restricted board");

        let out = founder.revoke_device(DeviceKey::from_seed(&[3u8; 32]).id(), &df);
        assert!(out.iter().any(|m| matches!(m, MeshMsg::Epoch(_))), "revoke rotates the epoch");
        let evil = author.local_wal("evil.wal", &["z"]).unwrap();
        let evil = revokee.sign_mesh(evil).expect("still holds epoch 1");
        founder.authorize_and_apply(evil, &df);
        assert!(!df.join("evil.wal").exists(), "a revoked member's sealed WAL frames are rejected");
        for d in [&df, &dm, &dc] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    #[tokio::test]
    async fn two_peers_converge_wal() {
        let da = dir("conv-wal-a");
        let db = dir("conv-wal-b");
        std::fs::write(da.join("log.wal"), "from a\n").unwrap();
        std::fs::write(db.join("log.wal"), "from b\n").unwrap();
        let (fa, fb) = (da.join("log.wal"), db.join("log.wal"));
        let settled = || {
            let (Ok(a), Ok(b)) = (std::fs::read_to_string(&fa), std::fs::read_to_string(&fb)) else {
                return false;
            };
            a == b && at_lines(&a) == 2 && a.lines().all(|l| l.starts_with('@'))
        };
        timeout(Duration::from_secs(15), converge(&da, &db, &["log.wal"], settled))
            .await
            .expect("WAL sync timed out");
        std::fs::remove_dir_all(&da).ok();
        std::fs::remove_dir_all(&db).ok();
    }

    #[tokio::test]
    async fn two_peers_converge_text_and_lww() {
        let da = dir("conv-a");
        let db = dir("conv-b");
        std::fs::create_dir_all(da.join("tickets/tk_1")).unwrap();
        std::fs::write(da.join("tickets/tk_1/card.md"), "# card one\n\nbody\n").unwrap();
        std::fs::write(da.join("tickets/tk_1/meta.toml"), "column = \"Todo\"\nposition = 0\n").unwrap();

        let (cb, mb) = (db.join("tickets/tk_1/card.md"), db.join("tickets/tk_1/meta.toml"));
        timeout(
            Duration::from_secs(15),
            converge(
                &da,
                &db,
                &["tickets/tk_1/card.md", "tickets/tk_1/meta.toml"],
                || cb.is_file() && mb.is_file(),
            ),
        )
        .await
        .expect("tree sync timed out");

        assert_eq!(
            std::fs::read(db.join("tickets/tk_1/card.md")).unwrap(),
            b"# card one\n\nbody\n",
            "text file arrives byte-identical via the CRDT path",
        );
        assert_eq!(
            std::fs::read(db.join("tickets/tk_1/meta.toml")).unwrap(),
            b"column = \"Todo\"\nposition = 0\n",
            "structural file arrives via LWW",
        );
        std::fs::remove_dir_all(&da).ok();
        std::fs::remove_dir_all(&db).ok();
    }

    /// A local delete detected by the 1 s tick in `run` (stat'ing the path the watcher named)
    /// propagates over the link: the file is removed, the emptied directory pruned, and nothing
    /// comes back.
    #[tokio::test]
    async fn delete_propagates_over_a_link() {
        let da = dir("delete-link-a");
        let db = dir("delete-link-b");
        std::fs::create_dir_all(da.join("tickets/tk_1")).unwrap();
        std::fs::write(da.join("tickets/tk_1/card.md"), "# doomed\n").unwrap();
        std::fs::write(da.join("tickets/tk_1/meta.toml"), "column = \"Todo\"\n").unwrap();
        std::fs::write(da.join("keep.md"), "# keep\n").unwrap();

        let (la, lb) = mock_pair();
        let (mut sink_a, mut source_a) = la.into_halves();
        let (mut sink_b, mut source_b) = lb.into_halves();
        let (tx_a, mut rx_a) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
        for f in ["tickets/tk_1/card.md", "tickets/tk_1/meta.toml", "keep.md"] {
            tx_a.send(da.join(f)).unwrap();
        }
        let (_tx_b, mut rx_b) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();

        let db_owned = db.to_path_buf();
        let b_task = tokio::spawn(async move {
            let mut pb = TreePeer::new();
            run(&mut pb, &mut rx_b, false, &mut sink_b, &mut source_b, &db_owned)
                .await
                .expect("B's session ends cleanly when A hangs up");
        });

        let (cb, mb, kb) = (db.join("tickets/tk_1/card.md"), db.join("tickets/tk_1/meta.toml"), db.join("keep.md"));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        {
            let mut pa = TreePeer::new();
            let run_a = run(&mut pa, &mut rx_a, false, &mut sink_a, &mut source_a, &da);
            tokio::pin!(run_a);
            loop {
                assert!(tokio::time::Instant::now() < deadline, "tree sync timed out waiting for the files");
                tokio::select! {
                    r = &mut run_a => panic!("A's session ended early: {r:?}"),
                    _ = sleep(Duration::from_millis(20)) => {
                        if cb.is_file() && mb.is_file() && kb.is_file() {
                            break;
                        }
                    }
                }
            }
            std::fs::remove_dir_all(da.join("tickets/tk_1")).unwrap();
            tx_a.send(da.join("tickets/tk_1")).unwrap(); // what the watcher reports for a removed dir
            loop {
                assert!(tokio::time::Instant::now() < deadline, "the delete never synced");
                tokio::select! {
                    r = &mut run_a => panic!("A's session ended early: {r:?}"),
                    _ = sleep(Duration::from_millis(20)) => {
                        if !cb.exists() && !mb.exists() {
                            break;
                        }
                    }
                }
            }
            // Settled — keep pumping a little longer so anything still in flight would land.
            tokio::select! {
                r = &mut run_a => panic!("A's session ended early: {r:?}"),
                _ = sleep(Duration::from_millis(300)) => {}
            }
        } // run_a dropped here, releasing the borrow on sink_a
        drop(sink_a); // close B's source → B's run() returns
        b_task.await.unwrap();

        assert!(kb.exists(), "an unrelated file is untouched");
        assert!(!db.join("tickets/tk_1").exists(), "the emptied directory is pruned");
        assert!(!da.join("tickets/tk_1/card.md").exists(), "nothing came back to A");
        std::fs::remove_dir_all(&da).ok();
        std::fs::remove_dir_all(&db).ok();
    }

    /// tk_d089f7cd step 1, end to end with the real watcher and no rescan in the window (the safety
    /// net is minutes away): a new ticket, an edited card, a renamed ticket directory and a deleted
    /// comment on A each reach B, reading only what changed.
    #[tokio::test]
    async fn watcher_driven_create_edit_rename_delete_sync_without_a_rescan() {
        let da = ticket_board("watched-run-a", 5);
        let db = dir("watched-run-b");
        let (watcher, mut rx_a) = watch(&da);
        let _watcher = watcher.expect("watcher starts");
        let (la, lb) = mock_pair();
        let (mut sink_a, mut source_a) = la.into_halves();
        let (mut sink_b, mut source_b) = lb.into_halves();
        let (_tx_b, mut rx_b) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
        let db_owned = db.to_path_buf();
        let b_task = tokio::spawn(async move {
            let mut pb = TreePeer::new();
            run(&mut pb, &mut rx_b, false, &mut sink_b, &mut source_b, &db_owned)
                .await
                .expect("B's session ends cleanly when A hangs up");
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let comment = "comments/1700000000000__a.md";
        let mut pa = TreePeer::new();
        {
            let run_a = run(&mut pa, &mut rx_a, false, &mut sink_a, &mut source_a, &da);
            tokio::pin!(run_a);
            macro_rules! pump_until {
                ($what:expr, $done:expr) => {
                    loop {
                        assert!(tokio::time::Instant::now() < deadline, "{} never synced", $what);
                        tokio::select! {
                            r = &mut run_a => panic!("A's session ended early: {r:?}"),
                            _ = sleep(Duration::from_millis(20)) => if $done { break },
                        }
                    }
                };
            }
            pump_until!("the seed", db.join("tickets/tk_4/card.md").is_file());

            std::fs::create_dir_all(da.join("tickets/tk_new/comments")).unwrap();
            std::fs::write(da.join("tickets/tk_new/card.md"), "# new\n").unwrap();
            std::fs::write(da.join("tickets/tk_new/row.toml"), "column = \"Todo\"\n").unwrap();
            pump_until!(
                "the new ticket",
                std::fs::read(db.join("tickets/tk_new/card.md")).ok().as_deref() == Some(b"# new\n".as_slice())
                    && db.join("tickets/tk_new/row.toml").is_file()
            );

            std::fs::write(da.join("tickets/tk_0/card.md"), "# card 0 edited\n").unwrap();
            pump_until!(
                "the edit",
                std::fs::read_to_string(db.join("tickets/tk_0/card.md")).ok().as_deref() == Some("# card 0 edited\n")
            );

            std::fs::rename(da.join("tickets/tk_1"), da.join("tickets/tk_moved")).unwrap();
            pump_until!(
                "the rename",
                db.join("tickets/tk_moved").join(comment).is_file() && !db.join("tickets/tk_1").exists()
            );

            std::fs::remove_file(da.join("tickets/tk_2").join(comment)).unwrap();
            pump_until!("the delete", !db.join("tickets/tk_2").join(comment).exists());
        }
        drop(sink_a);
        b_task.await.unwrap();
        assert!(db.join("tickets/tk_2/card.md").is_file(), "the rest of tk_2 stays");
        assert!(pa.scanned_files() < 15, "no full rescan ({} files read)", pa.scanned_files());
        std::fs::remove_dir_all(&da).ok();
        std::fs::remove_dir_all(&db).ok();
    }

    /// Files that exist BEFORE the session starts — no watcher events, no poll
    /// — must still transfer: `run` seeds the syncer from disk so the hello
    /// handshake advertises them. (The bug this pins: a native mesh host whose
    /// tree predates `connect --accept` broadcast an empty full_state.)
    #[tokio::test]
    async fn preexisting_files_sync_with_no_watcher_events() {
        let da = dir("seed-a");
        let db = dir("seed-b");
        std::fs::create_dir_all(da.join("tickets/tk_9")).unwrap();
        std::fs::write(da.join("tickets/tk_9/card.md"), "# was here first\n").unwrap();
        std::fs::write(da.join("tickets/tk_9/meta.toml"), "column = \"Done\"\n").unwrap();

        let (cb, mb) = (db.join("tickets/tk_9/card.md"), db.join("tickets/tk_9/meta.toml"));
        timeout(
            Duration::from_secs(15),
            converge(&da, &db, &[], || cb.is_file() && mb.is_file()), // NO fed events
        )
        .await
        .expect("pre-existing tree must sync via the seeded handshake");

        assert_eq!(std::fs::read(cb).unwrap(), b"# was here first\n");
        assert_eq!(std::fs::read(mb).unwrap(), b"column = \"Done\"\n");
        std::fs::remove_dir_all(&da).ok();
        std::fs::remove_dir_all(&db).ok();
    }

    #[tokio::test]
    async fn dot_paths_never_sync() {
        let da = dir("dot-a");
        let db = dir("dot-b");
        std::fs::create_dir_all(da.join("tickets")).unwrap();
        std::fs::write(da.join(".site"), "site-a\n").unwrap();
        std::fs::write(da.join("tickets/.hidden"), "shh\n").unwrap();
        // riftpipe's own machine-local files, e.g. the peer lock and the auth state snapshot.
        let lock_name = crate::sync::control::PEER_LOCK_FILE;
        std::fs::write(da.join(lock_name), "A's local lock\n").unwrap();
        std::fs::write(da.join(crate::sync::control::STATE_FILE), "{}\n").unwrap();
        std::fs::write(da.join(crate::sync::mesh::ENDPOINT_KEY_FILE), "00".repeat(32)).unwrap();
        std::fs::write(da.join(crate::sync::status::SYNC_FILE), "{}\n").unwrap();
        // A normal sentinel file: once it lands on B, A's whole batch (which
        // included the dot-paths) has been processed.
        std::fs::write(da.join("board.md"), "# Board\n\n- Todo\n").unwrap();

        let sentinel = db.join("board.md");
        timeout(
            Duration::from_secs(15),
            converge(
                &da,
                &db,
                &[".site", "tickets/.hidden", ".riftpipe-peer.lock", ".riftpipe-auth.json", ".riftpipe-endpoint", ".riftpipe-sync.json", "board.md"],
                || sentinel.is_file(),
            ),
        )
        .await
        .expect("tree sync timed out");

        assert!(!db.join(".site").exists(), "top-level .site must never sync");
        assert!(!db.join("tickets/.hidden").exists(), "nested dotfile must never sync");
        assert_eq!(std::fs::read(db.join(lock_name)).unwrap(), b"", "B creates its own lock without syncing A's");
        assert!(!db.join(".riftpipe-auth.json").exists(), "the auth snapshot must never sync");
        assert!(!db.join(".riftpipe-endpoint").exists(), "a joiner's endpoint key must never sync");
        assert!(!db.join(".riftpipe-sync.json").exists(), "the sync file must never sync");
        std::fs::remove_dir_all(&da).ok();
        std::fs::remove_dir_all(&db).ok();
    }

    /// A restarted peer's `seed` restores durable records before priming disk,
    /// so history and LWW versions survive the restart instead of being
    /// re-stamped as fresh (the bug step 2's `restore` fixes).
    #[test]
    fn restart_resumes_history_and_keeps_lww_versions() {
        let d = dir("restart-resume");
        std::fs::write(d.join("a.md"), "# one\n").unwrap();
        std::fs::write(d.join("m.toml"), "x = 1\n").unwrap();

        let mut p1 = TreePeer::new();
        p1.seed(&d);
        let rec_count = std::fs::read_dir(d.join(SYNC_DIR))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("rec"))
            .count();
        assert_eq!(rec_count, 2, "one durable record per path");

        let state1 = p1.full_state();
        let origin1 = text_origin(&state1, "a.md");
        let version1 = lww_version(&state1, "m.toml");
        drop(p1);

        let mut p2 = TreePeer::new();
        p2.seed(&d);
        let state2 = p2.full_state();
        assert_eq!(text_origin(&state2, "a.md"), origin1, "restart keeps the same CRDT origin");
        assert_eq!(lww_version(&state2, "m.toml"), version1, "restart keeps the same LWW version");

        assert!(
            p2.local_change(&d.join("a.md"), &d).is_none(),
            "unchanged file after seed is in `seen`, not re-pushed"
        );
        std::fs::remove_dir_all(&d).ok();
    }

    const ROW_P: &str = "tickets/r1/row.toml";

    /// The fields of the `SyncMsg::Record` for `path` in `msgs`.
    fn record_fields(msgs: &[SyncMsg], path: &str) -> Vec<(String, riftpipe_core::file_types::record::Field)> {
        msgs.iter()
            .find_map(|m| match m {
                SyncMsg::Record { path: p, fields } if p == path => Some(fields.clone()),
                _ => None,
            })
            .expect("a Record for the path")
    }

    fn write_row(d: &Path, bytes: &str) {
        let f = d.join(ROW_P);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, bytes).unwrap();
    }

    /// Two tree peers editing different fields of one `row.toml` both keep both edits, on disk.
    #[test]
    fn rows_merge_per_field_between_tree_peers() {
        let (da, db) = (dir("row-merge-a"), dir("row-merge-b"));
        let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
        write_row(&da, "column = \"Todo\"\ndone = false\n");
        let m = a.local_change(&da.join(ROW_P), &da).expect("a row write syncs");
        assert!(matches!(&m, SyncMsg::Record { path, .. } if path == ROW_P));
        b.apply_and_persist(m, &db);
        assert_eq!(std::fs::read_to_string(db.join(ROW_P)).unwrap(), "column = \"Todo\"\ndone = false\n");

        write_row(&da, "column = \"Doing\"\ndone = false\n");
        write_row(&db, "column = \"Todo\"\ndone = true\n");
        let ma = a.local_change(&da.join(ROW_P), &da).unwrap();
        let mb = b.local_change(&db.join(ROW_P), &db).unwrap();
        a.apply_and_persist(mb, &da);
        b.apply_and_persist(ma, &db);
        for d in [&da, &db] {
            assert_eq!(std::fs::read_to_string(d.join(ROW_P)).unwrap(), "column = \"Doing\"\ndone = true\n");
        }
        assert!(a.local_change(&da.join(ROW_P), &da).is_none(), "no echo of a merged write");
        assert!(b.local_change(&db.join(ROW_P), &db).is_none(), "no echo of a merged write");
        std::fs::remove_dir_all(&da).ok();
        std::fs::remove_dir_all(&db).ok();
    }

    /// A fresh native TreePeer receiving `Lww`/`Record` (`row.toml`) before `TextDelta`
    /// (`card.md`, `board.md`) writes each file cleanly with no replies or recovery churn, and converges.
    #[test]
    fn catchup_rows_before_text_converges_on_fresh_tree_peer() {
        let (da, db) = (dir("catchup-order-a"), dir("catchup-order-b"));
        let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
        std::fs::write(da.join("board.md"), "# Board\n\n- Backlog\n- Done\n").unwrap();
        std::fs::write(da.join("meta.toml"), "v = 1\n").unwrap();
        let card = "tickets/r1/card.md";
        std::fs::create_dir_all(da.join("tickets/r1")).unwrap();
        std::fs::write(da.join(card), "# Card One\n").unwrap();
        write_row(&da, "column = \"Backlog\"\ndone = false\nposition = 0\n");
        a.seed(&da);

        let replies = a.apply_and_persist(b.hello(), &da);
        let first_text = replies.iter().position(|m| matches!(m, SyncMsg::TextDelta { .. })).expect("text delta");
        let last_meta = replies
            .iter()
            .rposition(|m| matches!(m, SyncMsg::Lww { .. } | SyncMsg::Record { .. }))
            .expect("lww or record");
        assert!(last_meta < first_text, "Lww/Record must precede TextDelta in Hello reply");

        for m in replies {
            let out = b.apply_and_persist(m, &db);
            assert!(out.is_empty(), "fresh TreePeer should emit no replies during catch-up");
        }
        assert_eq!(std::fs::read_to_string(db.join("board.md")).unwrap(), "# Board\n\n- Backlog\n- Done\n");
        assert_eq!(std::fs::read_to_string(db.join("meta.toml")).unwrap(), "v = 1\n");
        assert_eq!(std::fs::read_to_string(db.join(card)).unwrap(), "# Card One\n");
        assert_eq!(std::fs::read_to_string(db.join(ROW_P)).unwrap(), "column = \"Backlog\"\ndone = false\nposition = 0\n");
        assert!(a.apply_and_persist(b.hello(), &da).is_empty(), "a sees b caught up");
        assert!(b.apply_and_persist(a.hello(), &db).is_empty(), "b sees a caught up");
        std::fs::remove_dir_all(&da).ok();
        std::fs::remove_dir_all(&db).ok();
    }

    /// A restart keeps every field's stamp; a field edited while down is re-stamped alone.
    #[test]
    fn row_restart_keeps_stamps_and_offline_edits_restamp_one_field() {
        let d = dir("row-restart");
        write_row(&d, "a = 1\nb = 1\n");
        let mut p1 = TreePeer::new();
        p1.seed(&d);
        let s1 = record_fields(&p1.full_state(), ROW_P);
        drop(p1);

        let mut p2 = TreePeer::new();
        p2.seed(&d);
        assert_eq!(record_fields(&p2.full_state(), ROW_P), s1, "restart keeps every stamp");
        drop(p2);

        write_row(&d, "a = 2\nb = 1\n");
        let mut p3 = TreePeer::new();
        p3.seed(&d);
        let s3 = record_fields(&p3.full_state(), ROW_P);
        let version = |fields: &[(String, riftpipe_core::file_types::record::Field)], k: &str| {
            fields.iter().find(|(key, _)| key == k).map(|(_, f)| f.version).unwrap()
        };
        assert_eq!(version(&s3, "b"), version(&s1, "b"), "the untouched field keeps its stamp");
        assert!(version(&s3, "a") > version(&s1, "a"), "the offline edit is re-stamped");
        std::fs::remove_dir_all(&d).ok();
    }

    /// A row arriving for a `row.toml` edited on disk but not yet reported keeps that edit: the
    /// local edit is recorded first, so the merged file holds both fields (and the sender gets ours).
    #[test]
    fn row_merge_keeps_an_unreported_local_field_edit() {
        let (da, db) = (dir("row-unreported-a"), dir("row-unreported-b"));
        let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
        write_row(&da, "column = \"Todo\"\ndone = false\n");
        b.apply_and_persist(a.local_change(&da.join(ROW_P), &da).unwrap(), &db);

        write_row(&db, "column = \"Todo\"\ndone = true\n"); // the watcher hasn't reported it yet
        write_row(&da, "column = \"Doing\"\ndone = false\n");
        let ma = a.local_change(&da.join(ROW_P), &da).unwrap();
        let replies = b.apply_and_persist(ma, &db);
        assert_eq!(std::fs::read_to_string(db.join(ROW_P)).unwrap(), "column = \"Doing\"\ndone = true\n");
        let mine = replies.into_iter().find(|m| matches!(m, SyncMsg::Record { .. })).expect("b's edit goes back out");
        a.apply_and_persist(mine, &da);
        assert_eq!(std::fs::read_to_string(da.join(ROW_P)).unwrap(), "column = \"Doing\"\ndone = true\n");
        std::fs::remove_dir_all(&da).ok();
        std::fs::remove_dir_all(&db).ok();
    }

    /// A row arriving for a `row.toml` created on disk but never reported merges with it too.
    #[test]
    fn row_merge_keeps_an_unreported_new_row() {
        let (da, db) = (dir("row-unreported-new-a"), dir("row-unreported-new-b"));
        let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
        write_row(&da, "column = \"Todo\"\n");
        write_row(&db, "done = true\n");
        let ma = a.local_change(&da.join(ROW_P), &da).unwrap();
        b.apply_and_persist(ma, &db);
        assert_eq!(std::fs::read_to_string(db.join(ROW_P)).unwrap(), "column = \"Todo\"\ndone = true\n");
        std::fs::remove_dir_all(&da).ok();
        std::fs::remove_dir_all(&db).ok();
    }

    /// Deleting a row's file on one tree peer removes it on the other.
    #[test]
    fn row_delete_propagates_between_tree_peers() {
        let (da, db) = (dir("row-del-a"), dir("row-del-b"));
        let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
        write_row(&da, "column = \"Todo\"\n");
        b.apply_and_persist(a.local_change(&da.join(ROW_P), &da).unwrap(), &db);
        assert!(db.join(ROW_P).exists());

        std::fs::remove_file(da.join(ROW_P)).unwrap();
        assert!(a.detect_missing(&da).is_empty(), "one miss is not yet a delete");
        let del = a.detect_missing(&da);
        assert!(matches!(del.as_slice(), [SyncMsg::Delete { path, .. }] if path == ROW_P));
        b.apply_and_persist(del.into_iter().next().unwrap(), &db);
        assert!(!db.join(ROW_P).exists());
        assert!(b.syncer.is_tombstoned(ROW_P));
        std::fs::remove_dir_all(&da).ok();
        std::fs::remove_dir_all(&db).ok();
    }

    /// A file edited while its peer was down becomes a proper local edit on
    /// top of the restored history — a clean merge, not an origin-conflict
    /// adoption (the restarted peer's origin is unchanged).
    #[test]
    fn restart_turns_offline_edits_into_local_changes() {
        let d = dir("restart-offline");
        std::fs::write(d.join("a.md"), "# one\n").unwrap();

        let mut p1 = TreePeer::new();
        p1.seed(&d);
        let state1 = p1.full_state();
        let origin1 = text_origin(&state1, "a.md");
        drop(p1);

        std::fs::write(d.join("a.md"), "# two\n").unwrap();
        let mut p2 = TreePeer::new();
        p2.seed(&d);
        let state2 = p2.full_state();
        let origin2 = text_origin(&state2, "a.md");

        let mut c = Syncer::new("c");
        for m in state1.into_iter().filter(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == "a.md")) {
            c.apply(m);
        }
        let mut persisted = None;
        for m in state2.into_iter().filter(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == "a.md")) {
            let (persist, _) = c.apply(m);
            if let Some((_, bytes)) = persist {
                persisted = Some(bytes);
            }
        }
        assert_eq!(persisted, Some(b"# two\n".to_vec()), "offline edit lands as a clean merge");
        assert_eq!(origin2, origin1, "no origin-conflict adoption");
        std::fs::remove_dir_all(&d).ok();
    }

    /// `apply_and_persist` writes a durable record alongside the file, not
    /// just on local edits — so a remote-only peer still resumes correctly.
    #[test]
    fn remote_merge_writes_a_record() {
        let d = dir("remote-merge");
        let mut s = Syncer::new("s");
        let m = s.local_text("r.md", "# r\n").unwrap();
        let mut peer = TreePeer::new();
        peer.apply_and_persist(m, &d);
        assert!(d.join("r.md").exists());
        assert!(record_path(&d.join(SYNC_DIR), "r.md").exists());
        std::fs::remove_dir_all(&d).ok();
    }

    /// A path deleted while a peer was down — its record exists but the file doesn't — becomes a
    /// tombstone on the next seed, found and synced instead of lingering forever as a live record.
    #[test]
    fn files_deleted_while_down_become_tombstones() {
        let d = dir("deleted-while-down");
        std::fs::write(d.join("a.md"), "# one\n").unwrap();
        std::fs::write(d.join("m.toml"), "v1").unwrap();
        let mut p1 = TreePeer::new();
        p1.seed(&d);
        let stale = p1.full_state();
        drop(p1);
        std::fs::remove_file(d.join("a.md")).unwrap();

        let mut p2 = TreePeer::new();
        p2.seed(&d);
        let full2 = p2.full_state();
        assert!(full2.iter().any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == "a.md")));
        assert!(!full2.iter().any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == "m.toml")));
        let rec = std::fs::read(record_path(&d.join(SYNC_DIR), "a.md")).unwrap();
        let decoded: DurablePath = postcard::from_bytes(&rec).unwrap();
        assert!(matches!(decoded.kind, DurableKind::Deleted { .. }));
        drop(p2);

        let mut p3 = TreePeer::new();
        p3.seed(&d);
        assert!(
            p3.full_state().iter().any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == "a.md")),
            "still a Delete after another restart"
        );
        for m in stale {
            p3.apply_and_persist(m, &d);
        }
        assert!(!d.join("a.md").exists(), "the stale pre-delete state can't resurrect a tombstoned path");
        std::fs::remove_dir_all(&d).ok();
    }

    /// A path re-created (written back) while a peer was down is a re-creation on the next seed,
    /// not a delete: the tombstone is overruled and the text continues under a fresh agent.
    #[test]
    fn recreated_while_down_is_a_recreation() {
        let d = dir("recreated-while-down");
        std::fs::write(d.join("a.md"), "# one\n").unwrap();
        std::fs::write(d.join("m.toml"), "v1").unwrap();
        let mut p1 = TreePeer::new();
        p1.seed(&d);
        drop(p1);
        std::fs::remove_file(d.join("a.md")).unwrap();
        let mut p2 = TreePeer::new();
        p2.seed(&d);
        drop(p2);

        std::fs::write(d.join("a.md"), "# back\n").unwrap();
        let mut p3 = TreePeer::new();
        p3.seed(&d);
        let full3 = p3.full_state();
        assert!(full3.iter().any(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == "a.md")));
        assert!(!full3.iter().any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == "a.md")));
        let rec = std::fs::read(record_path(&d.join(SYNC_DIR), "a.md")).unwrap();
        let decoded: DurablePath = postcard::from_bytes(&rec).unwrap();
        assert!(matches!(decoded.kind, DurableKind::TextReborn { .. }));
        std::fs::remove_dir_all(&d).ok();
    }

    /// A remote delete removes the file, prunes emptied parent dirs, never echoes a reply, and
    /// never touches a dot-path — even one crafted to spoof a tree delete.
    #[test]
    fn remote_delete_removes_prunes_and_never_echoes() {
        let (da, db) = (dir("rm-prune-a"), dir("rm-prune-b"));
        let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
        std::fs::create_dir_all(da.join("tickets/tk_1")).unwrap();
        std::fs::write(da.join("tickets/tk_1/card.md"), "# card\n").unwrap();
        std::fs::write(da.join("tickets/tk_1/meta.toml"), "col=Todo").unwrap();
        let mc = a.local_change(&da.join("tickets/tk_1/card.md"), &da).unwrap();
        let mm = a.local_change(&da.join("tickets/tk_1/meta.toml"), &da).unwrap();
        assert!(b.apply_and_persist(mc, &db).is_empty());
        assert!(b.apply_and_persist(mm, &db).is_empty());
        assert!(db.join("tickets/tk_1/card.md").exists());

        std::fs::remove_dir_all(da.join("tickets/tk_1")).unwrap();
        assert!(a.detect_missing(&da).is_empty(), "needs two checks");
        let deletes = a.detect_missing(&da);
        assert_eq!(deletes.len(), 2);

        for m in deletes {
            assert!(b.apply_and_persist(m, &db).is_empty(), "a delete never echoes a reply");
        }
        assert!(!db.join("tickets").exists());
        assert!(b.detect_missing(&db).is_empty());
        assert!(b.detect_missing(&db).is_empty());
        let rec = std::fs::read(record_path(&db.join(SYNC_DIR), "tickets/tk_1/card.md")).unwrap();
        let decoded: DurablePath = postcard::from_bytes(&rec).unwrap();
        assert!(matches!(decoded.kind, DurableKind::Deleted { .. }));

        let hostile = SyncMsg::Delete {
            path: ".site".into(),
            ids: vec![1],
            seen: vec![],
            origin: None,
            vv: vec![],
            version: u64::MAX,
        };
        std::fs::write(db.join(".site"), b"id").unwrap();
        b.apply_and_persist(hostile, &db);
        assert!(db.join(".site").exists(), "a dot-path delete never touches disk");

        for d in [&da, &db] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// A delete needs two consecutive 1-tick checks: a file missing for only one check (an editor's
    /// atomic save) is not a delete.
    #[test]
    fn detect_missing_waits_one_check() {
        let d = dir("detect-wait");
        std::fs::write(d.join("x.md"), "# x\n").unwrap();
        let mut p = TreePeer::new();
        p.seed(&d);

        std::fs::remove_file(d.join("x.md")).unwrap();
        assert!(p.detect_missing(&d).is_empty(), "first check just notes it's missing");

        std::fs::write(d.join("x.md"), "# x\n").unwrap();
        assert!(p.detect_missing(&d).is_empty(), "back before a second check: not a delete");
        assert!(!p.syncer.is_tombstoned("x.md"));

        std::fs::remove_file(d.join("x.md")).unwrap();
        assert!(p.detect_missing(&d).is_empty(), "missing again: first check");
        assert_eq!(p.detect_missing(&d).len(), 1, "missing twice in a row: a delete");
        assert!(p.syncer.is_tombstoned("x.md"));
        std::fs::remove_dir_all(&d).ok();
    }

    /// Remember a never-held Delete without inventing a file. If the user already saved
    /// a checkout, observe it first and retain the foreign Delete in its origin history.
    #[test]
    fn unknown_path_delete_leaves_disk_alone_and_is_recorded() {
        let d = dir("unknown-delete");
        std::fs::write(d.join("x.md"), "# mine\n").unwrap();
        let mut p = TreePeer::new();
        let mut other = Syncer::new("other");
        for path in ["x.md", "missing.md"] {
            other.local_text(path, "# theirs\n");
            p.apply_and_persist(other.local_delete(path).unwrap(), &d);
        }
        assert_eq!(std::fs::read_to_string(d.join("x.md")).unwrap(), "# mine\n");
        assert!(!d.join("missing.md").exists());
        let load = |path| recovery::read_record(&record_path(&d.join(SYNC_DIR), path), path);
        let Lookup::Found(DurablePath { kind: DurableKind::TextReborn { past, .. }, .. }) = load("x.md") else {
            panic!("the local checkout must overrule the earlier origin's Delete");
        };
        assert_eq!(past.len(), 1);
        assert_eq!(past[0].tomb.origin.as_ref().map(|(agent, _)| agent.as_str()), Some("other"));
        assert!(matches!(load("missing.md"), Lookup::Found(DurablePath { kind: DurableKind::Deleted { .. }, .. })));
        std::fs::remove_dir_all(&d).ok();
    }

    /// A remote `Remove` for a path we edited locally but haven't pushed yet loses to that edit:
    /// the file is re-created (reasserted) and we never tombstone.
    #[test]
    fn remove_with_an_unpushed_local_edit_recreates() {
        let (da, db) = (dir("recreate-a"), dir("recreate-b"));
        let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
        std::fs::write(da.join("x.md"), "# from a\n").unwrap();
        let msg = a.local_change(&da.join("x.md"), &da).unwrap();
        assert!(b.apply_and_persist(msg, &db).is_empty());
        assert!(db.join("x.md").exists());

        std::fs::write(db.join("x.md"), "# mine\n").unwrap(); // not pushed

        std::fs::remove_file(da.join("x.md")).unwrap();
        assert!(a.detect_missing(&da).is_empty());
        let del = a.detect_missing(&da).remove(0);

        let replies = b.apply_and_persist(del, &db);
        assert_eq!(std::fs::read_to_string(db.join("x.md")).unwrap(), "# mine\n");
        assert!(
            replies.iter().any(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == "x.md")),
            "the unpushed edit is reasserted"
        );
        assert!(!b.syncer.is_tombstoned("x.md"));
        assert!(
            !b.full_state().iter().any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == "x.md")),
            "b never tombstones x.md"
        );
        for d in [&da, &db] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// An unpushed local edit that beats a delete stays in the SAME doc (same origin): it isn't
    /// turned into a re-creation, so it merges with the deleter's history and the deleter revives
    /// the file with it.
    #[test]
    fn unpushed_local_edit_beats_a_delete_in_the_same_doc() {
        let (da, db) = (dir("same-doc-a"), dir("same-doc-b"));
        let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
        std::fs::write(da.join("x.md"), "# from a\n").unwrap();
        let msg = a.local_change(&da.join("x.md"), &da).unwrap();
        let origin = match &msg {
            SyncMsg::TextDelta { origin, .. } => origin.clone(),
            _ => panic!("a text delta"),
        };
        assert!(b.apply_and_persist(msg, &db).is_empty());
        std::fs::write(db.join("x.md"), "# from a\n# mine\n").unwrap(); // not pushed

        std::fs::remove_file(da.join("x.md")).unwrap();
        assert!(a.detect_missing(&da).is_empty());
        let del = a.detect_missing(&da).remove(0);
        let replies = b.apply_and_persist(del, &db);
        let deltas: Vec<&SyncMsg> =
            replies.iter().filter(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == "x.md")).collect();
        assert!(!deltas.is_empty(), "the unpushed edit is reasserted");
        for m in deltas {
            assert!(matches!(m, SyncMsg::TextDelta { origin: o, .. } if *o == origin), "same doc, not a re-creation");
        }
        for r in replies {
            a.apply_and_persist(r, &da);
        }
        assert_eq!(std::fs::read_to_string(da.join("x.md")).unwrap(), "# from a\n# mine\n", "a revives it");
        assert!(!a.syncer.is_tombstoned("x.md") && !b.syncer.is_tombstoned("x.md"));
        for d in [&da, &db] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// A dir reused for ANOTHER mesh board never restores the first board's
    /// history (which `full_state` would ship to the new board's peers, deleted
    /// text included): records are scoped per board, and the old board's stay
    /// for when it's opened again.
    #[test]
    fn records_are_scoped_per_board() {
        let d = dir("board-scoped-records");
        std::fs::write(d.join("a.md"), "# one\n").unwrap();
        let mut on_a = TreePeer::new();
        on_a.set_board(BoardBinding::legacy([0xa; 32]));
        on_a.seed(&d);
        let origin_a = text_origin(&on_a.full_state(), "a.md");
        drop(on_a);

        let mut on_b = TreePeer::new();
        on_b.set_board(BoardBinding::legacy([0xb; 32]));
        on_b.seed(&d);
        assert_ne!(text_origin(&on_b.full_state(), "a.md"), origin_a, "board B starts fresh");

        let mut a_again = TreePeer::new();
        a_again.set_board(BoardBinding::legacy([0xa; 32]));
        a_again.seed(&d);
        assert_eq!(text_origin(&a_again.full_state(), "a.md"), origin_a, "board A's history is intact");
        std::fs::remove_dir_all(&d).ok();
    }

    /// The NeighborUp Hello on a restricted board: it goes out sealed, a wrapped
    /// member answers it (sealed, swarm-wide) with its gap edit, and the
    /// founder persists it. An unsealed Hello is dropped, and a device revoked
    /// since can't read the new-epoch Hello, so it answers nothing.
    #[test]
    fn restricted_hello_is_sealed_and_pulls_the_gap() {
        let (mut founder, df, mut member, dm, mut revokee, dc) = restricted_board("hello");
        std::fs::write(dm.join("gap.md"), "# made while apart\n").unwrap();
        assert!(member.local_change(&dm.join("gap.md"), &dm).is_some(), "the gap edit (never delivered)");

        let hello = founder.sign_mesh(founder.hello()).expect("a key holder can send its Hello");
        assert!(matches!(hello, MeshMsg::Sealed(_)), "the Hello is sealed on a restricted board");
        let out = member.authorize_and_apply(hello, &dm);
        assert!(!out.swarm.is_empty() && out.swarm.iter().all(|m| matches!(m, MeshMsg::Sealed(_))));
        for m in out.swarm {
            founder.authorize_and_apply(m, &df);
        }
        assert_eq!(std::fs::read(df.join("gap.md")).unwrap(), b"# made while apart\n");

        let plain = MeshMsg::Sync(SyncMsg::Hello { versions: vec![], lww_versions: vec![] });
        assert!(member.authorize_and_apply(plain, &dm).swarm.is_empty(), "an unsealed Hello is dropped");

        founder.revoke_device(DeviceKey::from_seed(&[3u8; 32]).id(), &df);
        let hello2 = founder.sign_mesh(founder.hello()).expect("sealed under the new epoch");
        assert!(revokee.authorize_and_apply(hello2, &dc).swarm.is_empty(), "a revoked device can't answer it");
        for d in [&df, &dm, &dc] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    const BOARD: [u8; 32] = [0x5b; 32];

    /// A restricted founder restarted after a live revoke restores its trust log +
    /// epochs: the revoke sticks (a replayed `--grant` is skipped), nothing is
    /// re-minted, it re-opens its own wraps to read epoch-2 content, still rejects
    /// the revokee, and can rotate again.
    #[test]
    fn restart_after_a_live_revoke_keeps_the_device_revoked_and_the_host_reads_and_rotates() {
        let (mut founder, df, mut member, dm, revokee, dc) = restricted_board("persist-revoke");
        let (b_id, c_id) = (DeviceKey::from_seed(&[2u8; 32]).id(), DeviceKey::from_seed(&[3u8; 32]).id());
        founder.set_board(BoardBinding::legacy(BOARD));
        founder.save_auth(&df);
        member.set_board(BoardBinding::legacy(BOARD));
        member.save_auth(&dm);
        for m in founder.revoke_device(c_id, &df) {
            member.authorize_and_apply(m, &dm);
        }
        assert_eq!(member.epoch_held(), Some(2));
        drop(founder);

        let mut f2 = restricted_peer(1);
        f2.set_board(BoardBinding::legacy(BOARD));
        assert!(matches!(f2.restore_auth(&df), AuthRestore::Restored { trust: 4, .. }));
        f2.add_trust(DeviceKey::from_seed(&[1u8; 32]).genesis());
        assert_eq!(f2.grant_at_startup(b_id), StartupGrant::AlreadyAuthorized);
        assert_eq!(f2.grant_at_startup(c_id), StartupGrant::Revoked, "a replayed --grant can't undo a live revoke");
        assert!(f2.startup().is_empty(), "no re-mint, no rotation");
        assert!(!f2.members().iter().any(|(d, _)| *d == c_id));
        assert_eq!((f2.epoch_held(), f2.epoch_known()), (Some(2), Some(2)));

        let after = member.sign_mesh(lww("after.bin", b"epoch two")).unwrap();
        f2.authorize_and_apply(after, &df);
        assert_eq!(std::fs::read(df.join("after.bin")).unwrap(), b"epoch two", "the restarted host reads epoch 2");

        let evil = revokee.sign_mesh(lww("evil.bin", b"z")).expect("the revokee still holds epoch 1");
        f2.authorize_and_apply(evil, &df);
        assert!(!df.join("evil.bin").exists(), "the revoked device stays out after the restart");

        let out = f2.revoke_device(b_id, &df);
        assert!(out.iter().any(|m| matches!(m, MeshMsg::Epoch(a) if a.seq == 3)), "the restarted host rotates");
        assert_eq!(f2.epoch_held(), Some(3));
        for d in [&df, &dm, &dc] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// Tombstone records share `<dir>/.riftpipe-sync/<board>/` with `auth.state` (D9): record
    /// writes and removals never touch it, and a restart restores both — the delete, and the
    /// still-revoked device set that keeps rejecting its sealed writes.
    #[test]
    fn restricted_restart_keeps_tombstones_and_auth_state() {
        let (mut founder, df, mut member, dm, revokee, dc) = restricted_board("del-persist");
        founder.set_board(BoardBinding::legacy(BOARD));
        founder.save_auth(&df);
        member.set_board(BoardBinding::legacy(BOARD));
        member.save_auth(&dm);

        std::fs::write(df.join("x.bin"), b"v1").unwrap();
        let xmsg = founder.local_change(&df.join("x.bin"), &df).unwrap();
        let x_sealed = founder.sign_mesh(xmsg).unwrap();
        let copy: MeshMsg = postcard::from_bytes(&postcard::to_allocvec(&x_sealed).unwrap()).unwrap();
        member.authorize_and_apply(copy, &dm);
        assert!(dm.join("x.bin").exists());

        std::fs::write(dm.join("keep.bin"), b"v1").unwrap();
        let keep_msg = member.local_change(&dm.join("keep.bin"), &dm).unwrap();
        let keep_sealed = member.sign_mesh(keep_msg).unwrap();
        founder.authorize_and_apply(keep_sealed, &df);
        assert!(df.join("keep.bin").exists());

        assert!(member.detect_missing(&dm).is_empty());
        std::fs::remove_file(dm.join("x.bin")).unwrap();
        assert!(member.detect_missing(&dm).is_empty());
        let del_x = member.detect_missing(&dm).remove(0);
        let del_x_sealed = member.sign_mesh(del_x).unwrap();
        founder.authorize_and_apply(del_x_sealed, &df);
        assert!(!df.join("x.bin").exists(), "the member's delete reached the founder");

        drop(founder);
        let mut f2 = restricted_peer(1);
        f2.set_board(BoardBinding::legacy(BOARD));
        assert!(
            matches!(f2.restore_auth(&df), AuthRestore::Restored { .. }),
            "auth.state survived the record writes/removals in the same dir"
        );
        f2.add_trust(DeviceKey::from_seed(&[1u8; 32]).genesis());
        f2.seed(&df);
        assert!(
            f2.full_state().iter().any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == "x.bin")),
            "the restarted host restores the tombstone"
        );
        assert!(!df.join("x.bin").exists());

        let c_id = DeviceKey::from_seed(&[3u8; 32]).id();
        for m in f2.revoke_device(c_id, &df) {
            member.authorize_and_apply(m, &dm);
        }
        let evil = SyncMsg::Delete {
            path: "keep.bin".into(),
            ids: vec![1],
            seen: vec![],
            origin: None,
            vv: vec![],
            version: u64::MAX,
        };
        let evil_sealed =
            revokee.sign_mesh(evil).expect("the revokee still holds epoch 1 (the rotation wasn't delivered to it)");
        f2.authorize_and_apply(evil_sealed, &df);
        assert!(df.join("keep.bin").exists(), "the revoked device's delete is rejected after the restart");

        for d in [&df, &dm, &dc] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// A restarted member re-opens its own wraps: it reads again with no Admin around.
    #[test]
    fn a_restarted_member_reads_without_an_admin() {
        let (founder, df, mut member, dm, _revokee, dc) = restricted_board("persist-member");
        member.set_board(BoardBinding::legacy(BOARD));
        member.save_auth(&dm);
        drop(member);

        let mut m2 = restricted_peer(2);
        m2.set_board(BoardBinding::legacy(BOARD));
        assert!(matches!(m2.restore_auth(&dm), AuthRestore::Restored { .. }));
        assert_eq!(m2.epoch_held(), Some(1));
        assert!(m2.read_request().is_none(), "a restored member doesn't ask again");
        m2.authorize_and_apply(founder.sign_mesh(lww("x.bin", b"sealed")).unwrap(), &dm);
        assert_eq!(std::fs::read(dm.join("x.bin")).unwrap(), b"sealed");
        for d in [&df, &dm, &dc] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// `auth.state` is owner-only and holds the announces' wraps, never the raw epoch key.
    #[test]
    fn auth_state_is_owner_only_and_never_holds_a_raw_epoch_key() {
        let d = dir("persist-nokey");
        let mut founder = founder_peer();
        founder.set_board(BoardBinding::legacy(BOARD));
        founder.save_auth(&d);
        let path = auth_store::auth_path(&d, &BOARD);
        let bytes = std::fs::read(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let me = DeviceKey::from_seed(&[1u8; 32]).id();
        let a = founder
            .auth_catchup()
            .into_iter()
            .find_map(|m| match m {
                MeshMsg::Epoch(a) => Some(a),
                _ => None,
            })
            .expect("epoch 1's announce");
        let w = a.wraps.iter().find(|w| w.device == me).expect("the founder is wrapped in");
        let k = riftpipe_core::security::keywrap::open_epoch(
            std::slice::from_ref(&w.wrapped),
            &riftpipe_core::security::keywrap::ClientEncKey::from_seed(&[1u8; 32]),
        )
        .unwrap();
        assert!(!bytes.windows(32).any(|w| w == k), "the raw epoch key is never written");
        std::fs::remove_dir_all(&d).ok();
    }

    /// A tampered or foreign file is rejected whole: nothing is applied.
    #[test]
    fn a_tampered_auth_state_restores_nothing() {
        let d = dir("persist-tamper");
        let mut founder = founder_peer();
        founder.set_board(BoardBinding::legacy(BOARD));
        founder.save_auth(&d);
        let path = auth_store::auth_path(&d, &BOARD);
        let original = std::fs::read(&path).unwrap();
        let mut tampered = original.clone();
        tampered[5] ^= 0x01;
        std::fs::write(&path, &tampered).unwrap();

        let mut f2 = restricted_peer(1);
        f2.set_board(BoardBinding::legacy(BOARD));
        assert!(matches!(f2.restore_auth(&d), AuthRestore::Rejected(_)));
        assert!(f2.members().is_empty());
        assert_eq!(f2.epoch_known(), None);

        std::fs::write(&path, &original).unwrap();
        let mut other_device = restricted_peer(9);
        other_device.set_board(BoardBinding::legacy(BOARD));
        assert!(matches!(other_device.restore_auth(&d), AuthRestore::Rejected(_)), "written for another device");

        let mut other_board = restricted_peer(1);
        other_board.set_board(BoardBinding::legacy([0x5c; 32]));
        assert_eq!(other_board.restore_auth(&d), AuthRestore::Absent);
        std::fs::remove_dir_all(&d).ok();
    }

    /// Open peers and peers with no bound board neither restore nor persist auth state.
    #[test]
    fn open_or_unbound_peers_neither_save_nor_restore() {
        let d = dir("persist-skip");
        assert_eq!(TreePeer::new().restore_auth(&d), AuthRestore::Skipped);
        let mut unbound = TreePeer::new();
        unbound.set_identity(DeviceKey::from_seed(&[1u8; 32]), true);
        assert_eq!(unbound.restore_auth(&d), AuthRestore::Skipped);
        unbound.save_auth(&d);
        assert!(!d.join(SYNC_DIR).exists(), "no board bound: nothing written");
        std::fs::remove_dir_all(&d).ok();
    }

    /// Make every auth.state write under `d` for BOARD fail (its parent dir is read-only, so no
    /// temp file can be created). Undo with `fix_auth_writes`.
    fn break_auth_writes(d: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let parent = auth_store::auth_path(d, &BOARD).parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o555)).unwrap();
        parent
    }

    fn fix_auth_writes(parent: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// The ids of the trust entries `d`'s auth.state holds for the founder (seed 1).
    fn stored_trust(d: &Path) -> Vec<[u8; 32]> {
        match auth_store::load(&auth_store::auth_path(d, &BOARD), &BOARD, &DeviceKey::from_seed(&[1u8; 32])) {
            auth_store::Loaded::Found(s) => s.trust.iter().map(auth_store::trust_id).collect(),
            other => panic!("expected a stored auth state, got {other:?}"),
        }
    }

    #[test]
    fn recovery_native_revoke_crash() {
        let (mut founder, df, _member, dm, _revokee, dc) = restricted_board("recovery-revoke");
        founder.set_board(BoardBinding::legacy(BOARD));
        founder.save_auth(&df);
        let before = stored_trust(&df);
        let journal = founder.records_dir(&df).join("recovery.bin");
        std::fs::create_dir(&journal).unwrap();
        let removed = DeviceKey::from_seed(&[3; 32]).id();
        let out = founder.revoke_device(removed, &df);
        assert!(out.is_empty(), "failed intent write must not publish a revoke or epoch");
        assert_eq!(stored_trust(&df), before, "failed intent write must not commit auth");
        for d in [&df, &dm, &dc] {
            std::fs::remove_dir_all(d).unwrap();
        }

        for (tag, stop) in [("intent", RevokeStop::AfterIntent), ("auth", RevokeStop::AfterAuth), ("auth-error", RevokeStop::AuthWrite)] {
            let (mut founder, df, mut member, dm, mut revokee, dc) = restricted_board(tag);
            let file = df.join("card.md");
            std::fs::write(&file, "hello world\n").unwrap();
            let first = founder.local_change(&file, &df).unwrap();
            let first = founder.sign_mesh(first).unwrap();
            member.authorize_and_apply(wire(&first), &dm);
            revokee.authorize_and_apply(first, &dc);
            let held = revokee.syncer.local_text("card.md", "hello held world\n").unwrap();
            let held = revokee.sign_mesh(held).unwrap();
            founder.authorize_and_apply(wire(&held), &df);
            member.authorize_and_apply(held, &dm);
            let cut = founder.syncer.snapshot_revoked(removed);
            assert!(cut.paths.contains_key("card.md"));
            let late = revokee.syncer.local_text("card.md", "held world\n").unwrap();
            member.authorize_and_apply(revokee.sign_mesh(late).unwrap(), &dm);
            founder.save_auth(&df);
            founder.revoke_stop = Some(stop);
            assert!(founder.revoke_device(removed, &df).is_empty());
            assert!(founder.auth_catchup().is_empty());
            assert!(founder.sign_mesh(founder.hello()).is_none());
            assert!(founder.trust.is_authorized(&removed), "live trust was not touched");
            let entry = founder.load_recovery(&df).unwrap().prepared_revoke().unwrap().clone();
            assert_eq!(entry.cut, cut);
            let auth_id = auth_store::trust_id(&entry.entry);
            assert_eq!(stored_trust(&df).contains(&auth_id), stop == RevokeStop::AfterAuth);
            drop(founder);

            let mut fresh = restricted_peer(1);
            fresh.set_board(BoardBinding::legacy(BOARD));
            fresh.restore_auth(&df);
            fresh.recover_auth(&df).unwrap();
            fresh.seed(&df);
            fresh.startup();
            let state = fresh.load_recovery(&df).unwrap();
            assert!(state.prepared_revoke().is_none());
            assert_eq!(state.cuts()[&removed].revoke_id, entry.id);
            assert_eq!(state.cuts()[&removed].cut, cut);
            assert_eq!(stored_trust(&df).iter().filter(|id| **id == auth_id).count(), 1);
            for m in fresh.auth_catchup() {
                member.authorize_and_apply(m, &dm);
            }
            hello_round(&mut fresh, &df, &mut member, &dm);
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "hello held world\n");
            for d in [&df, &dm, &dc] {
                std::fs::remove_dir_all(d).unwrap();
            }
        }
    }

    /// An auth failure after preparation holds sends until the exact prepared entry commits.
    #[test]
    fn an_auth_write_failure_retries_the_prepared_revoke_before_sending() {
        let (mut founder, df, _member, dm, _revokee, dc) = restricted_board("persist-abort");
        let c_id = DeviceKey::from_seed(&[3u8; 32]).id();
        founder.set_board(BoardBinding::legacy(BOARD));
        founder.save_auth(&df);
        let before = stored_trust(&df);

        founder.revoke_stop = Some(RevokeStop::AuthWrite);
        assert!(founder.revoke_device(c_id, &df).is_empty(), "nothing goes out");
        assert!(founder.members().iter().any(|(d, _)| *d == c_id), "the revoke wasn't applied");
        assert!(!founder.trust.is_revoked(&c_id));
        assert_eq!(founder.epoch_held(), Some(1), "no rotation");
        assert_eq!(stored_trust(&df), before, "the file is unchanged");

        let out = founder.retry_revokes(&df);
        assert!(out.iter().any(|m| matches!(m, MeshMsg::Trust(_))));
        assert!(out.iter().any(|m| matches!(m, MeshMsg::Epoch(a) if a.seq == 2)));
        let mut f2 = restricted_peer(1);
        f2.set_board(BoardBinding::legacy(BOARD));
        assert!(matches!(f2.restore_auth(&df), AuthRestore::Restored { .. }));
        assert!(f2.trust.is_revoked(&c_id), "the revoke is on disk");
        assert_eq!(f2.epoch_known(), Some(2), "and so is the rotation");
        for d in [&df, &dm, &dc] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// A failed save is remembered and retried on the next `save_auth`, even with
    /// no further auth change.
    #[test]
    fn a_failed_auth_save_is_retried() {
        let d = dir("persist-retry");
        let mut founder = founder_peer();
        founder.set_board(BoardBinding::legacy(BOARD));
        let tmp = break_auth_writes(&d);
        founder.save_auth(&d);
        assert!(founder.auth_save_failing);
        assert!(!auth_store::auth_path(&d, &BOARD).exists());

        fix_auth_writes(&tmp);
        founder.save_auth(&d);
        assert!(!founder.auth_save_failing);
        assert_eq!(stored_trust(&d).len(), 1, "the genesis is on disk");
        std::fs::remove_dir_all(&d).ok();
    }

    /// grant → revoke → re-grant restores as authorized (not revoked): the stored
    /// order is the applied order, so a restart lands where the live log did.
    #[test]
    fn a_regranted_device_restores_as_authorized() {
        let d = dir("persist-regrant");
        let x = DeviceKey::from_seed(&[6u8; 32]).id();
        let mut founder = founder_peer();
        founder.set_board(BoardBinding::legacy(BOARD));
        founder.grant_device(x, &d);
        founder.revoke_device(x, &d);
        founder.grant_device(x, &d);
        assert!(founder.trust.is_authorized(&x));

        let mut f2 = restricted_peer(1);
        f2.set_board(BoardBinding::legacy(BOARD));
        assert!(matches!(f2.restore_auth(&d), AuthRestore::Restored { trust: 4, .. }));
        assert!(f2.trust.is_authorized(&x));
        assert!(!f2.trust.is_revoked(&x));
        assert_eq!(f2.grant_at_startup(x), StartupGrant::AlreadyAuthorized);
        std::fs::remove_dir_all(&d).ok();
    }

    /// A restored log holding a revoke whose rotation never reached the disk: the
    /// restarted founder rotates away from the revoked device at startup.
    #[test]
    fn a_restored_epoch_that_still_wraps_a_revoked_device_rotates_at_startup() {
        let (mut founder, df, _member, dm, _revokee, dc) = restricted_board("persist-rotate");
        let (f_key, c_id) = (DeviceKey::from_seed(&[1u8; 32]), DeviceKey::from_seed(&[3u8; 32]).id());
        founder.set_board(BoardBinding::legacy(BOARD));
        founder.save_auth(&df);
        auth_store::save(&auth_store::auth_path(&df, &BOARD), &BOARD, &f_key, &[f_key.revoke(c_id, [9u8; 16])], &[])
            .unwrap();
        drop(founder);

        let mut f2 = restricted_peer(1);
        f2.set_board(BoardBinding::legacy(BOARD));
        assert!(matches!(f2.restore_auth(&df), AuthRestore::Restored { .. }));
        assert_eq!(f2.epoch_held(), Some(1), "epoch 1 restored, still wrapping the revoked device");
        assert!(f2.trust.is_revoked(&c_id));
        let out = f2.startup();
        let rotated = out
            .iter()
            .find_map(|m| match m {
                MeshMsg::Epoch(a) if a.seq == 2 => Some(a),
                _ => None,
            })
            .expect("startup rotates to epoch 2");
        assert!(!rotated.wraps.iter().any(|w| w.device == c_id), "the revoked device isn't wrapped in");
        assert_eq!(f2.epoch_held(), Some(2));
        for d in [&df, &dm, &dc] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    // ---- the general-access dial ----

    /// The founder (seed 1) of a board set to Anyone-with-link Viewer, holding epoch 1.
    fn viewer_founder() -> TreePeer {
        let k = DeviceKey::from_seed(&[1u8; 32]);
        let mut f = restricted_peer(1);
        f.add_trust(k.genesis());
        f.add_trust(k.set_access(AccessMode::LinkViewer, 1, [9u8; 16]));
        f.startup();
        f
    }

    /// A copy of `m` as it would arrive over the wire.
    fn wire(m: &MeshMsg) -> MeshMsg {
        postcard::from_bytes(&postcard::to_allocvec(m).unwrap()).unwrap()
    }

    /// Viewer: a plain link-holder learns the setting from the trust log, reads the
    /// founder's unsealed signed writes and gets its Hello answered, but its own edits
    /// never leave it and an unsigned write is dropped by the founder.
    #[test]
    fn viewer_board_link_holder_reads_but_never_writes() {
        let (df, dl) = (dir("viewer-f"), dir("viewer-l"));
        let mut founder = viewer_founder();
        let mut l = TreePeer::new();
        l.set_board(BoardBinding::legacy(BOARD));
        for m in founder.auth_catchup() {
            l.authorize_and_apply(m, &dl);
        }
        assert_eq!(l.mode(), AccessMode::LinkViewer);

        std::fs::write(df.join("board.bin"), b"for everyone").unwrap();
        let msg = founder.local_change(&df.join("board.bin"), &df).unwrap();
        let out = founder.sign_mesh(msg).unwrap();
        assert!(matches!(out, MeshMsg::SignedSync(_)), "viewer content is not epoch-sealed");
        l.authorize_and_apply(out, &dl);
        assert_eq!(std::fs::read(dl.join("board.bin")).unwrap(), b"for everyone");

        std::fs::write(dl.join("mine.bin"), b"mine").unwrap();
        let edit = l.local_change(&dl.join("mine.bin"), &dl).expect("the edit is kept locally");
        assert!(l.sign_local(edit).is_none(), "a view-only edit never goes out");

        founder.authorize_and_apply(MeshMsg::Sync(lww("forged.bin", b"x")), &df);
        assert!(!df.join("forged.bin").exists(), "an unsigned write is dropped on a viewer board");

        // A second link-holder that holds nothing yet asks; the founder answers with the board.
        let (mut l2, dl2) = (TreePeer::new(), dir("viewer-l2"));
        l2.set_board(BoardBinding::legacy(BOARD));
        for m in founder.auth_catchup() {
            l2.authorize_and_apply(m, &dl2);
        }
        let hello = l2.sign_mesh(l2.hello()).expect("a read request goes out");
        let out = founder.authorize_and_apply(hello, &df);
        assert!(!out.swarm.is_empty(), "the reader's Hello is answered");
        for m in out.swarm {
            l2.authorize_and_apply(m, &dl2);
        }
        assert_eq!(std::fs::read(dl2.join("board.bin")).unwrap(), b"for everyone");
        for d in [&df, &dl, &dl2] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// Viewer: a member's signed (unsealed) write lands; a device with an identity that
    /// isn't a member is view-only, and its hand-signed write is dropped — it can still
    /// ask to edit.
    #[test]
    fn viewer_board_member_writes_land_nonmember_signed_writes_dont() {
        let (df, dm, dx) = (dir("viewer-mem-f"), dir("viewer-mem-m"), dir("viewer-mem-x"));
        let k = DeviceKey::from_seed(&[1u8; 32]);
        let mut founder = restricted_peer(1);
        founder.add_trust(k.genesis());
        founder.add_trust(k.set_access(AccessMode::LinkViewer, 1, [9u8; 16]));
        founder.add_trust(k.grant(DeviceKey::from_seed(&[2u8; 32]).id(), Role::Member, [7u8; 16]));
        founder.startup();

        let mut member = restricted_peer(2);
        for m in founder.auth_catchup() {
            member.authorize_and_apply(m, &dm);
        }
        let w = member.sign_mesh(lww("m.bin", b"member")).expect("a member writes");
        assert!(matches!(w, MeshMsg::SignedSync(_)));
        founder.authorize_and_apply(w, &df);
        assert_eq!(std::fs::read(df.join("m.bin")).unwrap(), b"member");

        let mut x = restricted_peer(5);
        for m in founder.auth_catchup() {
            x.authorize_and_apply(m, &dx);
        }
        assert_eq!(x.mode(), AccessMode::LinkViewer);
        assert!(x.sign_mesh(lww("x.bin", b"x")).is_none(), "view-only: no write goes out");
        let forged = MeshMsg::SignedSync(
            DeviceKey::from_seed(&[5u8; 32]).sign_write(postcard::to_allocvec(&lww("x.bin", b"x")).unwrap()),
        );
        founder.authorize_and_apply(forged, &df);
        assert!(!df.join("x.bin").exists(), "a non-member's signed write is dropped");
        assert!(x.read_request().is_some(), "a non-member can ask to edit");
        for d in [&df, &dm, &dx] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// `set_access`: Admin only, no-ops skipped, persisted, and the switch back into
    /// Restricted rotates the epoch key.
    #[test]
    fn set_access_is_admin_only_persists_first_and_rotates_into_restricted() {
        let (mut founder, df, mut member, dm, _revokee, dc) = restricted_board("dial");
        founder.set_board(BoardBinding::legacy(BOARD));
        assert!(member.set_access(AccessMode::LinkViewer, &dm).is_empty(), "a Member can't move the dial");
        assert!(founder.set_access(AccessMode::Restricted, &df).is_empty(), "already restricted");

        let out = founder.set_access(AccessMode::LinkViewer, &df);
        let access = match &out[0] {
            MeshMsg::Trust(e @ TrustEntry::Access { .. }) => e.clone(),
            _ => panic!("expected the Access entry first"),
        };
        assert_eq!(founder.mode(), AccessMode::LinkViewer);
        assert!(!out.iter().any(|m| matches!(m, MeshMsg::Epoch(_))), "opening up doesn't rotate");
        for m in &out {
            member.authorize_and_apply(wire(m), &dm);
        }
        assert_eq!(member.mode(), AccessMode::LinkViewer);

        let out = founder.set_access(AccessMode::Restricted, &df);
        assert!(out.iter().any(|m| matches!(m, MeshMsg::Epoch(_))), "entering restricted rotates");
        assert_eq!(founder.epoch_held(), Some(2));
        assert!(stored_trust(&df).contains(&auth_store::trust_id(&access)), "the setting is on disk");
        for d in [&df, &dm, &dc] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// A mode change sends a member's whole tree in the new mode's format; a view-only
    /// link-holder that learns the setting sends no content (only read requests).
    #[test]
    fn mode_change_sends_full_state_for_members_only() {
        let (df, dl) = (dir("mode-full-f"), dir("mode-full-l"));
        let mut founder = founder_peer();
        std::fs::write(df.join("a.bin"), b"a").unwrap();
        founder.local_change(&df.join("a.bin"), &df).unwrap();
        founder.set_board(BoardBinding::legacy(BOARD));
        let out = founder.set_access(AccessMode::LinkViewer, &df);
        assert!(out.iter().any(|m| matches!(m, MeshMsg::SignedSync(_))), "the full state goes out unsealed");

        let mut l = TreePeer::new();
        l.set_board(BoardBinding::legacy(BOARD));
        std::fs::write(dl.join("l.bin"), b"l").unwrap();
        l.local_change(&dl.join("l.bin"), &dl).unwrap();
        let mut sent = Vec::new();
        for m in founder.auth_catchup() {
            sent.extend(l.authorize_and_apply(m, &dl).swarm);
        }
        assert_eq!(l.mode(), AccessMode::LinkViewer);
        let content = |m: &MeshMsg| match m {
            MeshMsg::Sync(s) => !s.is_read_request(),
            MeshMsg::SignedSync(_) | MeshMsg::Sealed(_) => true,
            _ => false,
        };
        assert!(!sent.iter().any(content), "a view-only link-holder sends no content");
        for d in [&df, &dl] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// Content a member sealed while the board was Restricted still lands after the
    /// founder opens it up (sealed content opens in any mode).
    #[test]
    fn members_still_open_sealed_content_after_opening_up() {
        let (mut founder, df, member, dm, _revokee, dc) = restricted_board("open-up");
        let sealed = member.sign_mesh(lww("pre.bin", b"pre")).unwrap();
        assert!(matches!(sealed, MeshMsg::Sealed(_)));
        founder.set_access(AccessMode::LinkViewer, &df);
        founder.authorize_and_apply(sealed, &df);
        assert_eq!(std::fs::read(df.join("pre.bin")).unwrap(), b"pre");
        for d in [&df, &dm, &dc] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// Housekeeping runs in Viewer mode too: a revoke rotates the epoch, and the
    /// revoked member is left a plain link-holder — it can't write, but still reads.
    #[test]
    fn viewer_revoke_rotates_and_the_revoked_member_becomes_a_link_holder() {
        let (mut founder, df, mut member, dm, mut revokee, dc) = restricted_board("viewer-revoke");
        for m in founder.set_access(AccessMode::LinkViewer, &df) {
            member.authorize_and_apply(wire(&m), &dm);
            revokee.authorize_and_apply(m, &dc);
        }
        let out = founder.revoke_device(DeviceKey::from_seed(&[3u8; 32]).id(), &df);
        assert!(out.iter().any(|m| matches!(m, MeshMsg::Epoch(_))), "a revoke rotates in Viewer mode");
        for m in out {
            member.authorize_and_apply(wire(&m), &dm);
            revokee.authorize_and_apply(m, &dc);
        }
        assert!(revokee.sign_local(lww("c.bin", b"c")).is_none(), "the revoked member is view-only");
        let forged = MeshMsg::SignedSync(
            DeviceKey::from_seed(&[3u8; 32]).sign_write(postcard::to_allocvec(&lww("c.bin", b"c")).unwrap()),
        );
        founder.authorize_and_apply(wire(&forged), &df);
        member.authorize_and_apply(forged, &dm);
        assert!(!df.join("c.bin").exists() && !dm.join("c.bin").exists(), "a revoked member's signed write is dropped");
        let v = founder.sign_mesh(lww("v.bin", b"v")).unwrap();
        revokee.authorize_and_apply(v, &dc);
        assert_eq!(std::fs::read(dc.join("v.bin")).unwrap(), b"v", "a link-holder still reads in Viewer");
        for d in [&df, &dm, &dc] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// P1-1: a member that missed the switch to Restricted (it got the rotation, not
    /// the `Access` entry) still writes unsealed. The founder drops that write and
    /// re-sends the access setting — once per signer per window — and the member
    /// then seals.
    #[test]
    fn a_member_that_missed_the_switch_to_restricted_is_sent_the_access_entry() {
        let (mut founder, df, mut member, dm, mut revokee, dc) = restricted_board("missed-restrict");
        for m in founder.set_access(AccessMode::LinkViewer, &df) {
            member.authorize_and_apply(wire(&m), &dm);
            revokee.authorize_and_apply(m, &dc);
        }
        for m in founder.set_access(AccessMode::Restricted, &df) {
            if matches!(m, MeshMsg::Epoch(_)) {
                member.authorize_and_apply(m, &dm); // the Trust(Access) frame is lost
            }
        }
        assert_eq!(member.mode(), AccessMode::LinkViewer, "the member missed the switch");
        assert_eq!(member.epoch_held(), Some(2), "but it is wrapped into the new epoch");
        let leak = member.sign_mesh(lww("leak.bin", b"x")).unwrap();
        assert!(matches!(leak, MeshMsg::SignedSync(_)), "it still writes unsealed");

        let out = founder.authorize_and_apply(leak, &df);
        assert!(!df.join("leak.bin").exists(), "the founder drops the unsealed write");
        let repair: Vec<MeshMsg> = out
            .swarm
            .into_iter()
            .filter(|m| matches!(m, MeshMsg::Trust(TrustEntry::Access { mode: AccessMode::Restricted, .. })))
            .collect();
        assert_eq!(repair.len(), 1, "the founder re-sends the winning access setting");
        let again = member.sign_mesh(lww("leak2.bin", b"y")).unwrap();
        assert!(founder.authorize_and_apply(again, &df).swarm.is_empty(), "rate-limited per signer");

        for m in repair {
            member.authorize_and_apply(m, &dm);
        }
        assert_eq!(member.mode(), AccessMode::Restricted);
        assert!(matches!(member.sign_mesh(lww("ok.bin", b"z")), Some(MeshMsg::Sealed(_))), "it seals from now on");
        for d in [&df, &dm, &dc] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// The mirror case: a member that missed the switch to Viewer still seals; the
    /// founder applies the sealed write and re-sends the Viewer setting.
    #[test]
    fn a_member_that_missed_opening_up_is_sent_the_access_entry() {
        let (mut founder, df, mut member, dm, _revokee, dc) = restricted_board("missed-open");
        founder.set_access(AccessMode::LinkViewer, &df); // never reaches the member
        let sealed = member.sign_mesh(lww("pre.bin", b"p")).unwrap();
        assert!(matches!(sealed, MeshMsg::Sealed(_)));
        let out = founder.authorize_and_apply(sealed, &df);
        assert!(df.join("pre.bin").exists(), "sealed content still lands");
        let repair: Vec<MeshMsg> = out
            .swarm
            .into_iter()
            .filter(|m| matches!(m, MeshMsg::Trust(TrustEntry::Access { mode: AccessMode::LinkViewer, .. })))
            .collect();
        assert_eq!(repair.len(), 1);
        for m in repair {
            member.authorize_and_apply(m, &dm);
        }
        assert_eq!(member.mode(), AccessMode::LinkViewer);
        for d in [&df, &dm, &dc] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// Anti-entropy on the read-only path: a member counts a reader's Hello as answered
    /// and never as "ahead" (its held edits can't reach us); a view-only peer whose
    /// fellow reader is ahead doesn't count it, so its round escalates to members.
    #[test]
    fn read_only_hellos_feed_anti_entropy() {
        let (df, dl, dl2) = (dir("ro-hello-f"), dir("ro-hello-l"), dir("ro-hello-l2"));
        let mut founder = viewer_founder();
        std::fs::write(df.join("a.bin"), b"a").unwrap();
        founder.local_change(&df.join("a.bin"), &df).unwrap();
        let (mut l, mut l2) = (TreePeer::new(), TreePeer::new());
        l.set_board(BoardBinding::legacy(BOARD));
        l2.set_board(BoardBinding::legacy(BOARD));
        for m in founder.auth_catchup() {
            l.authorize_and_apply(wire(&m), &dl);
            l2.authorize_and_apply(m, &dl2);
        }
        std::fs::write(dl.join("held.bin"), b"held").unwrap();
        l.local_change(&dl.join("held.bin"), &dl).unwrap();
        let hello = l.sign_mesh(l.hello()).unwrap();

        let out = founder.authorize_and_apply(wire(&hello), &df);
        let c = out.hello.expect("a reader's Hello still counts as answered");
        assert!(!c.they_ahead, "a reader is never ahead of a member");
        assert!(c.we_ahead, "the founder has a.bin the reader lacks");

        let out = l2.authorize_and_apply(hello, &dl2);
        assert!(out.hello.is_none(), "a view-only peer whose reader neighbor is ahead escalates");
        for d in [&df, &dl, &dl2] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    /// P2-1: `--access` sets only a board with no stored setting — a restart never
    /// undoes a live `riftpipe access` change.
    #[test]
    fn access_at_startup_never_overrides_a_stored_setting() {
        let df = dir("startup-access");
        let mut founder = founder_peer();
        founder.set_board(BoardBinding::legacy(BOARD));
        assert_eq!(founder.access_at_startup(AccessMode::Restricted, &df), StartupAccess::Unchanged);
        assert_eq!(founder.access_at_startup(AccessMode::LinkViewer, &df), StartupAccess::Set);
        assert_eq!(founder.mode(), AccessMode::LinkViewer);
        founder.set_access(AccessMode::Restricted, &df); // the owner cuts a leaked link off
        drop(founder);

        let mut f2 = restricted_peer(1);
        f2.set_board(BoardBinding::legacy(BOARD));
        assert!(matches!(f2.restore_auth(&df), AuthRestore::Restored { .. }));
        f2.add_trust(DeviceKey::from_seed(&[1u8; 32]).genesis());
        assert_eq!(f2.access_at_startup(AccessMode::LinkViewer, &df), StartupAccess::Kept(AccessMode::Restricted));
        assert_eq!(f2.mode(), AccessMode::Restricted, "the restart keeps the live change");
        assert_eq!(f2.access_at_startup(AccessMode::Restricted, &df), StartupAccess::Unchanged);
        std::fs::remove_dir_all(&df).ok();
    }

    /// P2-3: a trust entry still waiting for its signer is neither re-sent nor
    /// persisted; it is once it applies.
    #[test]
    fn waiting_trust_entries_are_stored_only_once_they_apply() {
        let df = dir("waiting-entries");
        let f_key = DeviceKey::from_seed(&[1u8; 32]);
        let admin2 = DeviceKey::from_seed(&[6u8; 32]);
        let mut founder = founder_peer();
        founder.set_board(BoardBinding::legacy(BOARD));
        let access_count =
            |p: &TreePeer| p.auth_catchup().iter().filter(|m| matches!(m, MeshMsg::Trust(TrustEntry::Access { .. }))).count();

        assert!(!founder.add_trust(DeviceKey::from_seed(&[9u8; 32]).set_access(AccessMode::LinkEditor, 1, [1; 16])));
        let e = admin2.set_access(AccessMode::LinkViewer, 1, [2; 16]);
        assert!(!founder.add_trust(e.clone()));
        assert_eq!(access_count(&founder), 0, "waiting entries aren't re-sent");
        founder.save_auth(&df);
        assert!(!stored_trust(&df).contains(&auth_store::trust_id(&e)), "nor persisted");

        founder.add_trust(f_key.grant(admin2.id(), Role::Admin, [3; 16]));
        assert_eq!(access_count(&founder), 1, "it is stored once its signer is an Admin");
        assert_eq!(founder.mode(), AccessMode::LinkViewer);
        founder.save_auth(&df);
        assert!(stored_trust(&df).contains(&auth_store::trust_id(&e)));
        std::fs::remove_dir_all(&df).ok();
    }

    #[test]
    fn identity_makes_the_syncer_agent_device_bound() {
        let mut p = restricted_peer(5);
        let Some(SyncMsg::WalFrames { frames, .. }) = p.syncer.local_wal("x.wal", &["a"]) else {
            panic!("expected WalFrames")
        };
        let w = &frames[0].writer;
        let tag = riftpipe_core::security::provenance::device_tag(&DeviceKey::from_seed(&[5; 32]).id());
        assert!(w.starts_with(&tag), "{w}");
        assert_eq!(w.len(), 34, "{w}");
    }

    #[tokio::test]
    async fn recovery_native_link_excludes_link_and_mesh_writers() {
        async fn run_closed(peer: &mut TreePeer, dir: &Path) -> Result<()> {
            let (local, remote) = mock_pair();
            let (mut sink, mut source) = local.into_halves();
            let (remote_sink, _remote_source) = remote.into_halves();
            drop(remote_sink);
            let (_tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            run(peer, &mut rx, false, &mut sink, &mut source, dir).await
        }
        let d = dir("link-writer-lock");
        let (first, remote) = mock_pair();
        let (mut sink, mut source) = first.into_halves();
        let (_remote_sink, mut remote_source) = remote.into_halves();
        let (_tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut first = TreePeer::new();
        let existing = run(&mut first, &mut rx, false, &mut sink, &mut source, &d);
        tokio::pin!(existing);
        tokio::select! {
            frame = remote_source.recv() => assert!(frame.unwrap().is_some()),
            result = &mut existing => panic!("first link exited: {result:?}"),
        }
        assert!(run_closed(&mut TreePeer::new(), &d).await.is_err(), "a second link must fail before seed");
        let mut mesh = restricted_peer(1);
        mesh.set_board(BoardBinding::legacy(BOARD));
        assert!(mesh.recover_auth(&d).is_err(), "mesh cannot overlap a link");
        let dm = dir("mesh-link-writer-lock");
        mesh.recover_auth(&dm).unwrap();
        assert!(run_closed(&mut TreePeer::new(), &dm).await.is_err(), "link cannot overlap mesh");
        for dir in [&d, &dm] { std::fs::remove_dir_all(dir).unwrap(); }
    }

    #[tokio::test]
    async fn recovery_native_namespace_switch_requires_completion() {
        for (from, to) in [(Some(BOARD), None), (None, Some(BOARD)), (Some(BOARD), Some([42; 32]))] {
            let d = dir("pending-namespace-switch");
            let mut original = if from.is_some() { restricted_peer(1) } else { TreePeer::new() };
            if let Some(topic) = from { original.set_board(BoardBinding::legacy(topic)); }
            original.text.faults.insert(("card.md".into(), Barrier::Projected));
            assert!(save_text(&mut original, &d, "projected but not committed\n").is_empty());
            assert!(original.text_busy("card.md"));
            drop(original);

            let mut other = TreePeer::new();
            let result = if let Some(topic) = to {
                other.set_board(BoardBinding::legacy(topic));
                other.recover_auth(&d).map_err(Into::into)
            } else {
                let (link, remote) = mock_pair();
                let (mut sink, mut source) = link.into_halves();
                let (remote_sink, _remote_source) = remote.into_halves();
                drop(remote_sink);
                let (_tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                run(&mut other, &mut rx, false, &mut sink, &mut source, &d).await
            };
            let error = result.expect_err("cannot switch namespaces with projected recovery pending").to_string();
            assert!(error.contains("card.md") && error.contains("resume"), "{error}");
            assert!(!record_path(&other.records_dir(&d), "card.md").exists());
            drop(other);

            let mut original = if from.is_some() { restricted_peer(1) } else { TreePeer::new() };
            if let Some(topic) = from { original.set_board(BoardBinding::legacy(topic)); }
            original.recover_auth(&d).unwrap();
            original.seed(&d);
            assert!(!original.text_busy("card.md"));
            drop(original);
            let mut other = TreePeer::new();
            if let Some(topic) = to { other.set_board(BoardBinding::legacy(topic)); }
            other.recover_auth(&d).unwrap();
            std::fs::remove_dir_all(&d).unwrap();
        }

        let d = dir("pending-fresh-host");
        let host = super::super::mesh::load_or_create_host(&d, false).unwrap();
        let mut original = TreePeer::new();
        original.set_board(BoardBinding::from_secret(&host.board));
        original.text.faults.insert(("card.md".into(), Barrier::Projected));
        assert!(save_text(&mut original, &d, "pending host checkout\n").is_empty());
        drop(original);
        let error = super::super::mesh::load_or_create_host(&d, true).expect_err("old host key is needed for recovery");
        assert!(error.to_string().contains("card.md"));
        assert_eq!(super::super::mesh::load_or_create_host(&d, false).unwrap().board, host.board);
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn recovery_native_unbound_text_takes_journal_lock() {
        let d = dir("unbound-journal-lock");
        let lock = recovery::lock(&d.join(SYNC_DIR)).unwrap();
        let mut peer = TreePeer::new();
        std::fs::write(d.join("card.md"), "blocked").unwrap();
        peer.seed(&d);
        assert!(peer.full_state().is_empty(), "seed must not pass an unbound journal lock");
        drop(lock);
        assert!(peer.periodic(&d).iter().any(|m| m.path() == Some("card.md")));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn recovery_native_revoke_keeps_publication_after_auth_refresh_failure() {
        let (mut founder, df, mut member, dm, _revokee, dc) = restricted_board("revoke-after-refresh");
        let removed = DeviceKey::from_seed(&[3u8; 32]).id();
        founder.revoke_stop = Some(RevokeStop::AfterRefresh);
        assert!(founder.revoke_device(removed, &df).is_empty());
        assert!(founder.auth_recovery_blocked());
        let id = founder.load_recovery(&df).unwrap().cuts()[&removed].revoke_id;
        let out = founder.retry_revokes(&df);
        assert!(out.iter().any(|m| matches!(m, MeshMsg::Trust(TrustEntry::Revoke { sig, .. }) if *blake3::hash(sig).as_bytes() == id)), "retry must publish the durable revoke");
        assert!(out.iter().any(|m| matches!(m, MeshMsg::Epoch(a) if a.seq == 2)), "retry must rotate the epoch");
        for msg in out { member.authorize_and_apply(msg, &dm); }
        assert!(member.trust.is_revoked(&removed));
        assert_eq!(member.epoch_held(), Some(2));
        assert!(founder.retry_revokes(&df).is_empty());
        for dir in [&df, &dm, &dc] { std::fs::remove_dir_all(dir).unwrap(); }
    }

    #[test]
    fn recovery_native_redo_checks_new_revoke_before_publication() {
        for restart in [false, true] {
            let (mut founder, df, _member, dm, mut revokee, dc) = restricted_board("old-intent-new-revoke");
            let removed = revokee.device_id().unwrap();
            for msg in save_text(&mut founder, &df, "hello world\n") { revokee.apply_and_persist(msg, &dc); }
            founder.text.faults.insert(("card.md".into(), Barrier::Ready));
            for msg in save_text(&mut revokee, &dc, "world\n") {
                founder.authorize_and_apply(revokee.sign_mesh(msg).unwrap(), &df);
            }
            assert!(founder.text_busy("card.md"));
            assert_eq!(std::fs::read_to_string(df.join("card.md")).unwrap(), "hello world\n");
            assert!(!founder.revoke_device(removed, &df).is_empty());
            assert!(founder.load_recovery(&df).unwrap().cuts()[&removed].cut.paths.is_empty(), "the blocked merge is not part of the cut");
            if restart {
                drop(founder);
                founder = restart_founder(&df);
            } else {
                founder.text.faults.insert(("card.md".into(), Barrier::WriteIntent));
                assert!(founder.retry_tick(&df, None).is_empty(), "failed follow-up must suppress the old candidate");
                assert!(founder.full_state().is_empty());
                founder.retry_tick(&df, None);
            }
            assert_eq!(assert_text_record(&df, &[]), "hello world\n", "old redo must not release newly revoked ops without undo");
            assert!(founder.load_recovery(&df).unwrap().cuts()[&removed].cut.paths.contains_key("card.md"));
            for dir in [&df, &dm, &dc] { std::fs::remove_dir_all(dir).unwrap(); }
        }
    }

    fn crash_after_redo_finish_before_cut_reconciliation() -> PathBuf {
        let (mut founder, df, _member, dm, mut revokee, dc) = restricted_board("finished-redo-new-cut");
        let path = "card.md";
        let removed = revokee.device_id().unwrap();
        for msg in save_text(&mut founder, &df, "hello world\n") { revokee.apply_and_persist(msg, &dc); }
        founder.text.faults.insert((path.into(), Barrier::Ready));
        for msg in save_text(&mut revokee, &dc, "world\n") {
            founder.authorize_and_apply(revokee.sign_mesh(msg).unwrap(), &df);
        }
        assert!(founder.text_busy(path));
        assert!(!founder.revoke_device(removed, &df).is_empty());
        founder.text.faults.insert((path.into(), Barrier::Finished));
        assert!(founder.retry_tick(&df, None).is_empty());
        let state = founder.load_recovery(&df).unwrap();
        assert!(state.text_intents().is_empty(), "the exact redo Finished before the crash");
        assert!(state.cuts()[&removed].cut.paths.is_empty(), "compensation was not yet planned");
        assert_eq!(std::fs::read_to_string(df.join(path)).unwrap(), "world\n");
        drop(founder);
        drop(revokee);
        for dir in [dm, dc] { std::fs::remove_dir_all(dir).unwrap(); }
        df
    }

    #[cfg(unix)]
    #[test]
    fn recovery_native_finished_redo_stays_held_on_same_board_restart() {
        let d = crash_after_redo_finish_before_cut_reconciliation();
        let path = "card.md";
        let alias = d.join("preview.bin");
        std::os::unix::fs::symlink(path, &alias).unwrap();
        let mut fresh = restricted_peer(1);
        fresh.set_board(BoardBinding::legacy(BOARD));
        fresh.restore_auth(&d);
        fresh.recover_auth(&d).unwrap();
        fresh.text_state(&d).unwrap();
        assert!(fresh.local_changes(&alias, &d).is_empty(), "startup must not treat the held projection as an LWW file");
        fresh.text.faults.insert((path.into(), Barrier::WriteIntent));
        fresh.seed(&d);
        assert!(fresh.full_state().is_empty(), "a new compensation could not be planned yet");
        assert_eq!(std::fs::read_to_string(d.join(path)).unwrap(), "world\n");
        fresh.retry_tick(&d, None);
        assert_eq!(assert_text_record(&d, &[]), "hello world\n");
        assert!(!fresh.full_state().is_empty());
        assert!(!fresh.text.blocks(path));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[tokio::test]
    async fn recovery_native_finished_redo_blocks_namespace_switch() {
        let d = crash_after_redo_finish_before_cut_reconciliation();
        let (link, remote) = mock_pair();
        let (mut sink, mut source) = link.into_halves();
        let (remote_sink, _remote_source) = remote.into_halves();
        drop(remote_sink);
        let (_tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut link_peer = TreePeer::new();
        let error = run(&mut link_peer, &mut rx, false, &mut sink, &mut source, &d).await
            .expect_err("the original board's cut reconciliation is pending");
        assert!(error.to_string().contains("card.md"));
        assert!(!record_path(&link_peer.records_dir(&d), "card.md").exists());
        drop(link_peer);
        let fresh = restart_founder(&d);
        assert_eq!(assert_text_record(&d, &[]), "hello world\n");
        drop(fresh);
        TreePeer::new().lock_recovery_namespace(&d).unwrap();
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn recovery_native_case_alias_cannot_publish_projected_candidate() {
        let d = dir("case-alias-gate");
        let mut peer = TreePeer::new();
        let original = d.join("Card.md");
        std::fs::write(&original, "unpublished\n").unwrap();
        peer.text.faults.insert(("Card.md".into(), Barrier::Projected));
        assert!(peer.local_changes(&original, &d).is_empty());
        assert!(peer.text_busy("Card.md"));
        let alias = "card.md";
        let file = d.join(alias);
        if file.exists() {
            // This spelling resolves to the same directory entry on this disk.
            assert!(peer.local_changes(&file, &d).is_empty());
            assert!(!record_path(&peer.records_dir(&d), alias).exists());
            assert!(peer.publishable(lww(alias, b"unpublished\n")).is_none());
            peer.text.faults.insert(("Card.md".into(), Barrier::Finish));
            assert!(peer.apply_and_persist(lww("card.MD", b"replace"), &d).is_empty());
        } else {
            // Here the user can make a separate directory entry with that spelling.
            std::fs::hard_link(&original, &file).unwrap();
            assert!(!peer.local_changes(&file, &d).is_empty());
        }
        assert_eq!(std::fs::read_to_string(&original).unwrap(), "unpublished\n");

        let nfc = "notes/café.md";
        let nfd = "notes/cafe\u{0301}.md";
        std::fs::create_dir(d.join("notes")).unwrap();
        std::fs::write(d.join(nfc), "held NFC\n").unwrap();
        peer.text.faults.insert((nfc.into(), Barrier::Projected));
        assert!(peer.local_changes(&d.join(nfc), &d).is_empty());
        assert!(peer.text_busy(nfc));
        if d.join(nfd).exists() {
            assert!(peer.local_changes(&d.join(nfd), &d).is_empty());
            assert!(!record_path(&peer.records_dir(&d), nfd).exists());
            assert!(peer.publishable(lww(nfd, b"held NFC\n")).is_none());
        } else {
            // Model two lookups of the same inode on a normalization-sensitive disk.
            assert!(recovery::same_entry_alias(&d, nfd, nfc, || true));
            std::fs::hard_link(d.join(nfc), d.join(nfd)).unwrap();
            assert!(!recovery::checkout_alias(&d, nfd, nfc), "two directory entries are independent");
        }
        std::fs::remove_dir_all(d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn recovery_native_lww_alias_cannot_publish_held_text() {
        let d = dir("held-text-lww-alias");
        let mut peer = TreePeer::new();
        let direct = d.join("preview.bin");
        std::os::unix::fs::symlink("content/Card.md", &direct).unwrap();
        let linked_dir = d.join("mirror");
        std::os::unix::fs::symlink("content", &linked_dir).unwrap();
        std::fs::create_dir(d.join("content")).unwrap();
        let card = d.join("content/Card.md");
        std::fs::write(&card, "held bytes\n").unwrap();
        peer.text.faults.insert(("content/Card.md".into(), Barrier::Projected));
        assert!(peer.local_changes(&card, &d).is_empty());
        assert!(peer.text_busy("content/Card.md"));
        assert!(peer.local_changes(&direct, &d).is_empty(), "an LWW alias must not read held checkout bytes");
        assert!(peer.local_changes(&linked_dir.join("Card.md"), &d).is_empty());
        assert!(!record_path(&peer.records_dir(&d), "preview.bin").exists());
        assert!(peer.publishable(lww("preview.bin", b"held bytes\n")).is_none(), "an already-collected frame must also be gated");
        let independent = d.join("independent.bin");
        std::fs::write(&independent, b"independent").unwrap();
        let safe_link = d.join("unrelated.bin");
        std::os::unix::fs::symlink("independent.bin", &safe_link).unwrap();
        assert_eq!(peer.local_changes(&safe_link, &d)[0].path(), Some("unrelated.bin"));
        peer.text.faults.insert(("content/Card.md".into(), Barrier::Finish));
        assert!(peer.apply_and_persist(lww("preview.bin", b"replacement"), &d).is_empty());
        assert_eq!(std::fs::read(&card).unwrap(), b"held bytes\n");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn recovery_native_symlink_to_own_stage_cannot_publish_candidate() {
        let d = dir("held-stage-symlink");
        let mut peer = TreePeer::new();
        let mut remote = Syncer::new("remote");
        peer.text.faults.insert(("card.md".into(), Barrier::Project));
        peer.apply_and_persist(remote.local_text("card.md", "unpublished\n").unwrap(), &d);
        let stage = std::fs::read_dir(&d).unwrap().map(|entry| entry.unwrap())
            .find(|entry| entry.file_name().to_string_lossy().starts_with(".riftpipe-projection-"))
            .expect("stalled Ready stage").file_name();
        let alias = d.join("preview.bin");
        std::os::unix::fs::symlink(stage, &alias).unwrap();
        assert!(peer.local_changes(&alias, &d).is_empty());
        assert!(peer.publishable(lww("preview.bin", b"unpublished\n")).is_none());
        std::fs::remove_dir_all(d).unwrap();
    }

    #[tokio::test]
    async fn recovery_native_raw_link_gates_collected_batch() {
        let d = dir("link-gates-batch");
        let mut peer = TreePeer::new();
        let mut collected = save_text(&mut peer, &d, "committed\n");
        assert!(!collected.is_empty());
        collected.push(lww("other.bin", b"independent"));
        let records = d.join(SYNC_DIR).join(recovery::RECOVERY_FILE);
        std::fs::write(&records, b"corrupt").unwrap();
        assert!(peer.text_state(&d).is_err());
        let (local, remote) = mock_pair();
        let (mut sink, _source) = local.into_halves();
        let (_sink, mut source) = remote.into_halves();
        send_all(&mut peer, collected, &mut sink).await.unwrap();
        drop(sink);
        let first: SyncMsg = postcard::from_bytes(&source.recv().await.unwrap().unwrap()).unwrap();
        assert_eq!(first.path(), Some("other.bin"), "late gate suppresses collected text");
        assert!(source.recv().await.unwrap().is_none());
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn recovery_native_detached_text_retains_resync_budget() {
        let d = dir("detached-resync-budget");
        let mut peer = TreePeer::new();
        let mut remote = riftpipe_core::file_types::text::EgWalkerText::new("remote");
        remote.edit_to("one\n");
        let ancestor = remote.version();
        remote.edit_to("one\ntwo\n");
        let mut requests = 0;
        for _ in 0..32 {
            let msg = SyncMsg::TextDelta {
                path: "card.md".into(), ops: remote.encode_delta(&ancestor), vv: remote.version_vector(), origin: remote.origin(),
            };
            requests += peer.apply_and_persist(msg, &d).iter().filter(|m| matches!(m, SyncMsg::Resync { .. })).count();
        }
        assert_eq!(requests, 3, "detached decoding must share the bounded retry budget");
        assert!(peer.parked_reported.contains("card.md"));
        let good = SyncMsg::TextDelta { path: "card.md".into(), ops: remote.encode_full(), vv: remote.version_vector(), origin: remote.origin() };
        peer.apply_and_persist(good, &d);
        assert_eq!(std::fs::read_to_string(d.join("card.md")).unwrap(), "one\ntwo\n");
        assert!(!peer.parked_reported.contains("card.md"));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn recovery_native_empty_checkout_beside_tomb_is_not_untracked() {
        let d = dir("empty-checkout-tracked-tomb");
        let mut peer = TreePeer::new();
        save_text(&mut peer, &d, "deleted\n");
        std::fs::remove_file(d.join("card.md")).unwrap();
        assert!(peer.detect_missing(&d).is_empty());
        assert!(matches!(&peer.detect_missing(&d)[..], [SyncMsg::Delete { .. }]));
        let card = d.join("card.md");
        std::fs::write(&card, "").unwrap();
        assert!(peer.local_changes(&card, &d).is_empty());
        assert!(peer.text.blocks("card.md"), "an empty save over a tomb is unproven");
        assert!(peer.syncer.is_tombstoned("card.md"));
        assert_eq!(std::fs::read(&card).unwrap(), b"", "rejection must not touch the user's file");
        std::fs::remove_dir_all(d).unwrap();
    }

    fn founder_records(d: &Path) -> PathBuf {
        auth_store::auth_path(d, &BOARD).parent().unwrap().to_path_buf()
    }

    fn state_hello() -> SyncMsg {
        SyncMsg::Hello { versions: vec![], lww_versions: vec![] }
    }

    fn save_text(peer: &mut TreePeer, dir: &Path, text: &str) -> Vec<SyncMsg> {
        std::fs::write(dir.join("card.md"), text).unwrap();
        peer.local_changes(&dir.join("card.md"), dir)
    }

    fn held_text_board(tag: &str, late: &str) -> (TreePeer, PathBuf, TreePeer, PathBuf, TreePeer, PathBuf, [u8; 32]) {
        let (mut founder, df, mut member, dm, mut revokee, dc) = restricted_board(tag);
        let removed = revokee.device_id().unwrap();
        for msg in save_text(&mut founder, &df, "hello world\n") {
            let signed = founder.sign_mesh(msg).unwrap();
            member.authorize_and_apply(wire(&signed), &dm);
            revokee.authorize_and_apply(signed, &dc);
        }
        for msg in save_text(&mut revokee, &dc, late) {
            member.authorize_and_apply(revokee.sign_mesh(msg).unwrap(), &dm);
        }
        assert_eq!(std::fs::read_to_string(dm.join("card.md")).unwrap(), late);
        for msg in founder.revoke_device(removed, &df) {
            member.authorize_and_apply(msg, &dm);
        }
        (founder, df, member, dm, revokee, dc, removed)
    }

    fn hello_round(founder: &mut TreePeer, df: &Path, member: &mut TreePeer, dm: &Path) {
        let hello = founder.sign_mesh(founder.hello()).unwrap();
        for msg in member.authorize_and_apply(hello, dm).swarm {
            for back in founder.authorize_and_apply(msg, df).swarm {
                member.authorize_and_apply(back, dm);
            }
        }
    }

    fn restart_founder(dir: &Path) -> TreePeer {
        let mut fresh = restricted_peer(1);
        fresh.set_board(BoardBinding::legacy(BOARD));
        fresh.restore_auth(dir);
        fresh.recover_auth(dir).unwrap();
        fresh.seed(dir);
        fresh
    }

    fn disk_text_record(dir: &Path) -> DurablePath {
        let Lookup::Found(record) = recovery::read_record(&record_path(&founder_records(dir), "card.md"), "card.md") else {
            panic!("expected a checked text record")
        };
        record
    }

    fn assert_text_record(dir: &Path, undo: &[riftpipe_core::sync::recovery::OpSpan]) -> String {
        let record = disk_text_record(dir);
        let DurableKind::Text { ops } = record.kind else { panic!("expected live text") };
        let mut doc = riftpipe_core::file_types::text::EgWalkerText::new("proof");
        assert!(doc.merge(&ops));
        assert!(doc.contains_op_spans(undo), "the record must retain the original undo IDs");
        let text = std::fs::read_to_string(dir.join("card.md")).unwrap();
        assert_eq!(doc.content(), text);
        text
    }

    #[test]
    fn a_revoked_devices_late_text_is_compensated_by_the_revoker() {
        let (mut founder, df, mut member, dm, _revokee, dc, removed) = held_text_board("prov", "hello evil world\n");
        hello_round(&mut founder, &df, &mut member, &dm);
        assert_eq!(assert_text_record(&df, &[]), "hello world\n");
        assert_eq!(std::fs::read_to_string(dm.join("card.md")).unwrap(), "hello world\n");
        let state = founder.load_recovery(&df).unwrap();
        assert!(state.text_intents().is_empty(), "landed compensation leaves no pending entry");
        assert_eq!(state.cuts()[&removed].cut.paths.len(), 1);
        drop(founder);
        let fresh = restart_founder(&df);
        assert_eq!(fresh.load_recovery(&df).unwrap().cuts(), state.cuts(), "the cut survives restart");
        for d in [&df, &dm, &dc] { std::fs::remove_dir_all(d).unwrap(); }
    }

    #[test]
    fn recovery_native_retry_keeps_saved_edit() {
        let (mut founder, df, mut member, dm, _revokee, dc, _) = held_text_board("retry-saved", "world\n");
        let mut ordinary = Syncer::new("ordinary");
        for msg in founder.full_state() { ordinary.receive(msg); }
        founder.text.faults.insert(("card.md".into(), Barrier::Project));
        founder.apply_and_persist(ordinary.local_text("card.md", "hello world\nteammate\n").unwrap(), &df);
        assert!(founder.text_busy("card.md"), "the ordinary failed projection is reserved");
        assert!(!founder.failed_writes.contains("card.md"), "no ordinary byte retry can compete");
        // A late delta arriving while the path is reserved is deferred, not consumed and cached.
        founder.text.faults.insert(("card.md".into(), Barrier::Project));
        hello_round(&mut founder, &df, &mut member, &dm);
        assert!(founder.text.deferred.contains("card.md"));
        std::fs::write(df.join("card.md"), "hello world\nmy work\n").unwrap();
        let replies = founder.retry_tick(&df, None);
        assert!(replies.iter().any(|m| matches!(m, SyncMsg::Resync { path } if path == "card.md")));
        for msg in replies { member.apply_and_persist(msg, &dm); }
        founder.text.faults.insert(("card.md".into(), Barrier::WriteIntent));
        hello_round(&mut founder, &df, &mut member, &dm);
        assert!(founder.text.drafts.contains_key("card.md"));
        let undo = founder.text.drafts["card.md"].undo().to_vec();
        assert!(!undo.is_empty());
        founder.retry_tick(&df, None);
        let text = assert_text_record(&df, &undo);
        for part in ["hello world\n", "my work\n", "teammate\n"] { assert!(text.contains(part), "lost {part:?}: {text:?}"); }
        drop(founder);
        let fresh = restart_founder(&df);
        assert!(fresh.load_recovery(&df).unwrap().text_intents().is_empty());
        assert_eq!(assert_text_record(&df, &undo), text);
        for d in [&df, &dm, &dc] { std::fs::remove_dir_all(d).unwrap(); }
    }

    #[test]
    fn recovery_native_crash_matrix() {
        for barrier in [Barrier::Planned, Barrier::Staged, Barrier::Record, Barrier::Ready, Barrier::Projected,
            Barrier::Visible, Barrier::Finished]
        {
            let tag = format!("text-crash-{barrier:?}");
            let (mut founder, df, mut member, dm, mut revokee, dc, removed) = held_text_board(&tag, "world\n");
            save_text(&mut member, &dm, "world\nteammate\n");
            let before = disk_text_record(&df);
            founder.text.faults.insert(("card.md".into(), Barrier::Planned));
            hello_round(&mut founder, &df, &mut member, &dm);
            let planned = founder.load_recovery(&df).unwrap().text_intents()["card.md"].clone();
            assert!(!planned.undo().is_empty());
            if barrier != Barrier::Planned {
                founder.text.faults.insert(("card.md".into(), barrier));
                assert!(founder.retry_tick(&df, None).is_empty(), "stop must emit nothing: {barrier:?}");
            }
            let card = df.join("card.md");
            let user_base = std::fs::read_to_string(&card).unwrap();
            if matches!(barrier, Barrier::Planned | Barrier::Staged | Barrier::Record | Barrier::Ready) {
                assert_eq!(user_base, "hello world\n", "record first, file second");
            } else {
                assert!(user_base.contains("teammate"));
            }
            if barrier != Barrier::Finished {
                let mid = founder.load_recovery(&df).unwrap();
                assert_eq!(mid.text_intents()["card.md"].undo(), planned.undo());
                assert!(mid.cuts()[&removed].cut.paths.is_empty(), "the cut is not ahead of the file");
            }
            assert!(founder.full_state().iter().all(|m| m.path() != Some("card.md")));
            assert!(matches!(founder.hello(), SyncMsg::Hello { versions, .. } if versions.is_empty()));
            if matches!(barrier, Barrier::Planned | Barrier::Staged) { assert_eq!(disk_text_record(&df), before); }
            std::fs::write(&card, format!("{user_base}first save\n")).unwrap();
            drop(founder);

            let mut fresh = restart_founder(&df);
            let text = assert_text_record(&df, planned.undo());
            assert!(text.contains("first save\n") && text.contains("teammate\n"), "{barrier:?}: {text:?}");
            for msg in save_text(&mut fresh, &df, &format!("{text}second save\n")) {
                member.apply_and_persist(msg, &dm);
            }
            for msg in save_text(&mut revokee, &dc, "world\nmore late\n") { member.apply_and_persist(msg, &dm); }
            hello_round(&mut fresh, &df, &mut member, &dm);
            let text = assert_text_record(&df, planned.undo());
            for part in ["teammate\n", "first save\n", "second save\n"] { assert!(text.contains(part), "{barrier:?}: {text:?}"); }
            assert_eq!(text.matches("hello ").count(), 1, "a restored span is not authored twice");
            assert!(!text.contains("more late"));
            assert!(fresh.load_recovery(&df).unwrap().text_intents().is_empty());
            for d in [&df, &dm, &dc] { std::fs::remove_dir_all(d).unwrap(); }
        }
    }

    #[test]
    fn recovery_native_record_error_is_scoped_and_missing_redoes_the_plan() {
        let (mut founder, df, mut member, dm, _revokee, dc, _) = held_text_board("record-error", "world\n");
        save_text(&mut member, &dm, "world\nteammate\n");
        let record = record_path(&founder_records(&df), "card.md");
        founder.text.faults.insert(("card.md".into(), Barrier::WriteRecord));
        hello_round(&mut founder, &df, &mut member, &dm);
        let undo = founder.load_recovery(&df).unwrap().text_intents()["card.md"].undo().to_vec();
        assert_eq!(std::fs::read_to_string(df.join("card.md")).unwrap(), "hello world\n");
        std::fs::remove_file(&record).unwrap();
        std::fs::create_dir(&record).unwrap();
        let other = member.syncer.local_text("other.md", "another card\n").unwrap();
        founder.authorize_and_apply(member.sign_mesh(other).unwrap(), &df);
        assert!(record_path(&founder_records(&df), "other.md").is_file());
        assert!(founder.apply_and_persist(state_hello(), &df).iter().all(|m| m.path() != Some("card.md")));
        assert!(founder.apply_and_persist(SyncMsg::Resync { path: "card.md".into() }, &df).is_empty());
        assert!(founder.sign_mesh(SyncMsg::Resync { path: "card.md".into() }).is_none());
        drop(founder);
        let mut fresh = restart_founder(&df);
        assert!(fresh.text_busy("card.md"));
        assert_eq!(std::fs::read_to_string(df.join("card.md")).unwrap(), "hello world\n");
        std::fs::remove_dir(&record).unwrap();
        assert!(fresh.retry_tick(&df, None).iter().any(|m| m.path() == Some("card.md")));
        assert!(assert_text_record(&df, &undo).contains("teammate\n"));
        for d in [&df, &dm, &dc] { std::fs::remove_dir_all(d).unwrap(); }
    }

    #[test]
    fn recovery_native_noop_cut_waits_for_exact_sources() {
        let (mut founder, df, mut member, dm, _revokee, dc, removed) =
            held_text_board("no-undo", "hello evil world\n");
        save_text(&mut member, &dm, "hello world\n"); // authorized deletion already hides the late insertion
        let old = disk_text_record(&df);
        founder.text.faults.insert(("card.md".into(), Barrier::WriteRecord));
        hello_round(&mut founder, &df, &mut member, &dm);
        let state = founder.load_recovery(&df).unwrap();
        let intent = state.text_intents()["card.md"].clone();
        assert!(intent.undo().is_empty());
        assert!(!intent.cut_updates()[&removed].sources.is_empty());
        assert!(state.cuts()[&removed].cut.paths.is_empty());
        assert_eq!(disk_text_record(&df), old);
        assert!(founder.full_state().is_empty());
        founder.retry_tick(&df, None);
        assert_eq!(assert_text_record(&df, &intent.cut_updates()[&removed].sources), "hello world\n");
        assert!(founder.load_recovery(&df).unwrap().cuts()[&removed].cut.paths.contains_key("card.md"));
        for d in [&df, &dm, &dc] { std::fs::remove_dir_all(d).unwrap(); }
    }

    #[test]
    fn recovery_native_delete_witness_spares_a_recreation() {
        let (df, dm) = (dir("delete-witness-founder"), dir("delete-witness-member"));
        let (mut founder, mut member) = (TreePeer::new(), TreePeer::new());
        for m in save_text(&mut founder, &df, "old origin\n") { member.apply_and_persist(m, &dm); }
        std::fs::remove_file(dm.join("card.md")).unwrap();
        assert!(member.detect_missing(&dm).is_empty());
        founder.text.faults.insert(("card.md".into(), Barrier::Projected));
        for m in member.detect_missing(&dm) { assert!(founder.apply_and_persist(m, &df).is_empty()); }
        assert!(founder.text_busy("card.md"));
        assert!(!df.join("card.md").exists());
        std::fs::write(df.join("card.md"), "recreated\n").unwrap();
        drop(founder);
        let mut fresh = TreePeer::new();
        fresh.seed(&df);
        assert_eq!(std::fs::read_to_string(df.join("card.md")).unwrap(), "recreated\n");
        let mut state = fresh.full_state().into_iter();
        let restore = state.next().unwrap();
        assert!(matches!(restore, SyncMsg::Restore { .. }));
        member.apply_and_persist(restore, &dm);
        assert!(!dm.join("card.md").exists(), "standalone Restore must not create a file");
        assert!(!member.syncer.is_tombstoned("card.md"));
        assert!(matches!(
            recovery::read_record(&record_path(&dm.join(SYNC_DIR), "card.md"), "card.md"),
            Lookup::Found(DurablePath { kind: DurableKind::TextReborn { ops, .. }, .. }) if ops.is_empty()
        ));
        std::fs::write(dm.join("card.md"), b"").unwrap();
        assert!(member.local_changes(&dm.join("card.md"), &dm).is_empty());
        assert!(!member.text.blocks("card.md"), "an empty file after Restore is untracked");
        member.apply_and_persist(state.next().unwrap(), &dm);
        assert_eq!(std::fs::read_to_string(dm.join("card.md")).unwrap(), "recreated\n");
        for d in [&df, &dm] { std::fs::remove_dir_all(d).unwrap(); }
    }

    #[test]
    fn recovery_native_confirmed_absence_precedes_recreation() {
        for recreated in ["original\n", "different bytes\n"] {
            let d = dir("recreation-after-confirmed-stat");
            let path = "card.md";
            let card = d.join(path);
            let mut peer = TreePeer::new();
            let original = text_origin(&save_text(&mut peer, &d, "original\n"), path).unwrap();
            std::fs::remove_file(&card).unwrap();
            assert!(peer.detect_missing(&d).is_empty());
            assert!(recovery::file_missing(&card), "the second stat confirms removal");
            std::fs::write(&card, recreated).unwrap();
            let replies = peer.confirm_text_removal(&d, path);
            assert!(matches!(replies.first(), Some(SyncMsg::Restore { .. })), "must record the confirmed deletion before treating the file as a recreation");
            assert_ne!(text_origin(&replies, path).unwrap(), original);
            assert_eq!(std::fs::read_to_string(&card).unwrap(), recreated);
            std::fs::remove_dir_all(&d).unwrap();
        }
    }

    #[test]
    fn recovery_native_restore_unblocks_empty_checkout_over_tomb() {
        for pending_delete in [false, true] {
            let d = dir("restore-over-empty-checkout");
            let card = d.join("card.md");
            let path = "card.md";
            let mut peer = TreePeer::new();
            save_text(&mut peer, &d, "old text\n");
            std::fs::remove_file(&card).unwrap();
            assert!(peer.detect_missing(&d).is_empty());
            let ids = if pending_delete {
                peer.text.faults.insert((path.into(), Barrier::WriteRecord));
                assert!(peer.detect_missing(&d).is_empty());
                let state = peer.load_recovery(&d).unwrap();
                let DurableKind::Deleted { tomb, .. } = &state.text_intents()[path].initial().kind else {
                    panic!("expected pending Delete");
                };
                tomb.ids.clone()
            } else {
                let [SyncMsg::Delete { ids, .. }] = &peer.detect_missing(&d)[..] else { panic!("expected Delete") };
                ids.clone()
            };
            std::fs::write(&card, b"").unwrap();
            if !pending_delete {
                assert!(peer.local_changes(&card, &d).is_empty());
                assert!(peer.text.blocks(path));
                peer.apply_and_persist(SyncMsg::Restore { path: path.into(), ids: Vec::new() }, &d);
                assert!(peer.syncer.is_tombstoned(path), "invalid Restore must not clear the tomb");
                assert!(peer.text.blocks(path));
            }
            peer.text.faults.insert((path.into(), Barrier::Project));
            peer.apply_and_persist(SyncMsg::Restore { path: path.into(), ids }, &d);
            assert!(!peer.syncer.is_tombstoned(path), "valid Restore must clear the tomb without admitting the empty save");
            assert!(!peer.text.blocks(path));
            assert!(peer.text.faults.remove(&(path.into(), Barrier::Project)), "metadata must not project the checkout");
            assert_eq!(peer.text_observation(&d, path).unwrap().1, VisibleBase::EmptyUntracked);
            assert_eq!(std::fs::read(&card).unwrap(), b"");
            std::fs::remove_dir_all(&d).unwrap();
        }
    }

    #[test]
    fn recovery_native_two_rebirths_converge_on_newest_without_deletes() {
        let writer_dir = dir("two-rebirths-writer");
        let peer_dir = dir("two-rebirths-peer");
        let mut writer = TreePeer::new();
        let mut peer = TreePeer::new();
        let path = "card.md";
        for msg in save_text(&mut writer, &writer_dir, "original\n") {
            peer.apply_and_persist(msg, &peer_dir);
        }
        assert_eq!(std::fs::read_to_string(peer_dir.join(path)).unwrap(), "original\n");

        let mut generations = Vec::new();
        for text in ["first recreation\n", "second recreation\n"] {
            std::fs::remove_file(writer_dir.join(path)).unwrap();
            assert!(writer.detect_missing(&writer_dir).is_empty());
            let deletes = writer.detect_missing(&writer_dir);
            assert!(matches!(&deletes[..], [SyncMsg::Delete { path: p, .. }] if p == path));
            assert_ne!(std::fs::read_to_string(peer_dir.join(path)).unwrap(), text);
            // The peer receives the recreation but neither of the two Deletes.
            let recreated = save_text(&mut writer, &writer_dir, text);
            let (agent, _) = text_origin(&recreated, path).unwrap();
            // Ignore the random intent ID so a reset counter cannot pass by chance.
            generations.push(agent.rsplit_once('-').unwrap().0.to_owned());
            for msg in recreated {
                peer.apply_and_persist(msg, &peer_dir);
            }
            assert_eq!(std::fs::read_to_string(peer_dir.join(path)).unwrap(), text);
        }
        assert!(generations[0] < generations[1], "both recreations must advance the same session counter");
        std::fs::remove_dir_all(writer_dir).unwrap();
        std::fs::remove_dir_all(peer_dir).unwrap();
    }
    #[test]
    fn recovery_native_confirmed_delete_reobserves_same_byte_recreation() {
        let d = dir("confirmed-delete-recreation");
        let card = d.join("card.md");
        let path = "card.md";
        let mut peer = TreePeer::new();
        let original = text_origin(&save_text(&mut peer, &d, "same text\n"), path).unwrap();
        std::fs::remove_file(&card).unwrap();
        assert!(peer.detect_missing(&d).is_empty());
        peer.text.faults.insert((path.into(), Barrier::WriteRecord));
        assert!(peer.detect_missing(&d).is_empty());
        assert!(peer.text_busy(path));

        std::fs::write(&card, "same text\n").unwrap();
        peer.text.faults.insert((path.into(), Barrier::Planned));
        assert!(peer.retry_tick(&d, None).is_empty(), "hold publication during the recreation intent");
        assert_eq!(std::fs::read_to_string(&card).unwrap(), "same text\n");
        assert!(matches!(
            recovery::read_record(&record_path(&d.join(SYNC_DIR), path), path),
            Lookup::Found(DurablePath { kind: DurableKind::Deleted { .. }, .. })
        ));
        assert!(peer.full_state().is_empty());
        let replies = peer.retry_tick(&d, None);
        assert!(matches!(replies.first(), Some(SyncMsg::Restore { .. })));
        assert_ne!(text_origin(&replies, path).unwrap(), original);
        assert_eq!(std::fs::read_to_string(&card).unwrap(), "same text\n");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn recovery_native_failed_transition_does_not_leak_into_another_path_commit() {
        let d = dir("journal-path-isolation");
        let mut old = TreePeer::new();
        for path in ["a.md", "b.md"] {
            let full = d.join(path);
            std::fs::write(&full, path).unwrap();
            old.local_changes(&full, &d);
            std::fs::remove_file(full).unwrap();
        }
        let before = old.syncer.durable("a.md").unwrap();
        drop(old);
        let mut fresh = TreePeer::new();
        // Startup checks absent records in path order. The second path succeeds in the
        // same startup pass without accidentally saving the first path's failed plan.
        fresh.text.faults.insert(("a.md".into(), Barrier::WriteIntent));
        fresh.seed(&d);
        assert!(fresh.text_busy("a.md"));
        assert!(fresh.load_recovery(&d).unwrap().text_intents().is_empty());
        assert_eq!(recovery::read_record(&record_path(&fresh.records_dir(&d), "a.md"), "a.md"), Lookup::Found(before));
        assert!(matches!(&fresh.full_state()[..], [SyncMsg::Delete { path, .. }] if path == "b.md"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn recovery_native_unknown_journal_suppresses_text_until_rescan() {
        let d = dir("unknown-journal");
        let mut founder = TreePeer::new();
        save_text(&mut founder, &d, "before\n");
        let path = founder.records_dir(&d).join(recovery::RECOVERY_FILE);
        let good = std::fs::read(&path).unwrap();
        drop(founder);
        std::fs::write(&path, "unreadable journal").unwrap();
        std::fs::write(d.join("card.md"), "offline edit\n").unwrap();
        std::fs::write(d.join("other.bin"), "ordinary content").unwrap();
        let mut fresh = TreePeer::new();
        fresh.seed(&d);
        assert!(fresh.text.unknown);
        assert_eq!(fresh.full_state().iter().filter_map(SyncMsg::path).collect::<Vec<_>>(), vec!["other.bin"]);
        std::fs::write(&path, good).unwrap();
        assert!(fresh.periodic(&d).iter().any(|m| m.path() == Some("card.md")));
        assert!(!fresh.text.unknown);
        assert_eq!(std::fs::read_to_string(d.join("card.md")).unwrap(), "offline edit\n");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn regranting_clears_only_the_cut_and_new_writes_are_untouched() {
        let (mut founder, df, mut member, dm, mut revokee, dc, removed) = held_text_board("regrant-late", "hello evil world\n");
        founder.text.faults.insert(("card.md".into(), Barrier::Ready));
        hello_round(&mut founder, &df, &mut member, &dm);
        let intent = founder.load_recovery(&df).unwrap().text_intents()["card.md"].clone();
        for m in founder.grant_device(removed, &df) { member.authorize_and_apply(m, &dm); }
        let state = founder.load_recovery(&df).unwrap();
        assert!(state.cuts().is_empty(), "the durable re-grant dropped the cut");
        assert_eq!(state.text_intents()["card.md"], intent, "durable redo is not discarded");
        for m in founder.retry_tick(&df, None) { member.apply_and_persist(m, &dm); }
        for m in save_text(&mut revokee, &dc, "hello evil world\nmore\n") { member.apply_and_persist(m, &dm); }
        hello_round(&mut founder, &df, &mut member, &dm);
        assert_eq!(assert_text_record(&df, intent.undo()), "hello world\nmore\n");
        for d in [&df, &dm, &dc] { std::fs::remove_dir_all(d).unwrap(); }
    }

    #[test]
    fn only_one_process_per_dir_compensates() {
        let d = dir("recovery-lock");
        let mut a = restricted_peer(1);
        a.set_board(BoardBinding::legacy(BOARD));
        a.recover_auth(&d).unwrap();
        let mut b = restricted_peer(1);
        b.set_board(BoardBinding::legacy([0x44; 32]));
        assert!(b.recover_auth(&d).is_err(), "the directory lock also covers a different topic");
        drop(a);
        b.recover_auth(&d).unwrap();
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn recovery_native_ambiguous_finish_then_revoke_blocks_namespace_switch() {
        let (mut founder, df, _member, dm, mut revokee, dc) = restricted_board("ambiguous-finish-then-revoke");
        let path = "card.md";
        let removed = revokee.device_id().unwrap();
        for msg in save_text(&mut founder, &df, "hello world\n") { revokee.apply_and_persist(msg, &dc); }
        founder.text.faults.insert((path.into(), Barrier::Finished));
        for msg in save_text(&mut revokee, &dc, "world\n") {
            founder.authorize_and_apply(revokee.sign_mesh(msg).unwrap(), &df);
        }
        let state = founder.load_recovery(&df).unwrap();
        assert!(state.text_intents().is_empty() && state.cuts().is_empty());
        assert_eq!(std::fs::read_to_string(df.join(path)).unwrap(), "world\n");
        assert!(founder.text_busy(path));
        assert!(!founder.revoke_device(removed, &df).is_empty());
        assert!(founder.load_recovery(&df).unwrap().cuts()[&removed].cut.paths.is_empty());
        drop(founder);
        let mut link = TreePeer::new();
        let error = link.lock_recovery_namespace(&df).expect_err("unimported Finish must survive the later revoke");
        assert!(error.to_string().contains(path));
        drop(link);
        let fresh = restart_founder(&df);
        assert_eq!(assert_text_record(&df, &[]), "hello world\n");
        drop(fresh);
        for d in [df, dm, dc] { std::fs::remove_dir_all(d).unwrap(); }
    }

    #[test]
    fn recovery_native_undurable_regrant_keeps_reconciliation_pending() {
        let (mut founder, df, _member, dm, mut revokee, dc) = restricted_board("undurable-regrant");
        let path = "card.md";
        let removed = revokee.device_id().unwrap();
        for msg in save_text(&mut founder, &df, "hello world\n") { revokee.apply_and_persist(msg, &dc); }
        founder.text.faults.insert((path.into(), Barrier::Ready));
        for msg in save_text(&mut revokee, &dc, "world\n") {
            founder.authorize_and_apply(revokee.sign_mesh(msg).unwrap(), &df);
        }
        assert!(!founder.revoke_device(removed, &df).is_empty());
        founder.text.faults.insert((path.into(), Barrier::Finished));
        assert!(founder.retry_tick(&df, None).is_empty());
        let auth = auth_store::auth_path(&df, &BOARD);
        let backup = auth.with_extension("backup");
        std::fs::rename(&auth, &backup).unwrap();
        std::fs::create_dir(&auth).unwrap();
        founder.grant_device(removed, &df);
        assert!(founder.trust.is_authorized(&removed) && founder.auth_save_failing);
        assert!(founder.load_recovery(&df).unwrap().cuts().contains_key(&removed));
        founder.text.faults.insert((path.into(), Barrier::WriteIntent));
        assert!(founder.retry_tick(&df, None).is_empty(), "a volatile grant must not release the late bytes");
        std::fs::remove_dir(&auth).unwrap();
        std::fs::rename(backup, auth).unwrap();
        drop(founder);
        let mut link = TreePeer::new();
        assert!(link.lock_recovery_namespace(&df).is_err(), "a volatile grant must not clear the durable hold");
        drop(link);
        let fresh = restart_founder(&df);
        assert_eq!(assert_text_record(&df, &[]), "hello world\n");
        drop(fresh);
        for d in [df, dm, dc] { std::fs::remove_dir_all(d).unwrap(); }
    }

    #[test]
    fn recovery_native_folder_workspace_refuses_pending_tree_namespace() {
        use crate::sync::{manifest::Manifest, workspace::Workspace};
        let d = dir("pending-tree-folder-switch");
        let mut mesh = restricted_peer(1);
        mesh.set_board(BoardBinding::legacy(BOARD));
        mesh.lock_recovery_namespace(&d).unwrap();
        mesh.text.faults.insert(("card.md".into(), Barrier::Projected));
        assert!(save_text(&mut mesh, &d, "projected\n").is_empty());
        drop(mesh);
        let error = Workspace::new(&d, Manifest::default(), false).err().expect("folder open must refuse a pending tree journal");
        assert!(error.to_string().contains("card.md"));
        let mut mesh = restricted_peer(1);
        mesh.set_board(BoardBinding::legacy(BOARD));
        mesh.lock_recovery_namespace(&d).unwrap();
        mesh.seed(&d);
        drop(mesh);
        let workspace = Workspace::new(&d, Manifest::default(), false).unwrap();
        assert!(TreePeer::new().lock_recovery_namespace(&d).is_err(), "the folder session keeps the shared lock");
        drop(workspace);
        TreePeer::new().lock_recovery_namespace(&d).unwrap();
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn recovery_native_busy_confirmed_absence_precedes_recreation() {
        let d = dir("busy-recreation-after-confirmed-stat");
        let remote_dir = dir("busy-recreation-remote");
        let path = "card.md";
        let card = d.join(path);
        let mut peer = TreePeer::new();
        let mut remote = TreePeer::new();
        let first = save_text(&mut peer, &d, "original\n");
        let original = text_origin(&first, path).unwrap();
        for msg in first { remote.apply_and_persist(msg, &remote_dir); }
        peer.text.faults.insert((path.into(), Barrier::Projected));
        for msg in save_text(&mut remote, &remote_dir, "projected\n") {
            peer.apply_and_persist(msg, &d);
        }
        assert_eq!(std::fs::read_to_string(&card).unwrap(), "projected\n");
        assert!(peer.text_busy(path));
        std::fs::remove_file(&card).unwrap();
        assert!(peer.retry_tick(&d, None).is_empty());
        assert!(peer.load_recovery(&d).unwrap().text_intents().is_empty(), "exact redo finished");
        assert!(peer.detect_missing(&d).is_empty());
        assert!(peer.detect_missing(&d).is_empty());
        assert!(peer.text.confirmed_missing.contains(path));
        std::fs::write(&card, "projected\n").unwrap();
        let replies = peer.retry_tick(&d, None);
        assert!(matches!(replies.first(), Some(SyncMsg::Restore { .. })), "busy recovery must commit the confirmed deletion before recreation");
        assert_ne!(text_origin(&replies, path).unwrap(), original);
        assert_eq!(std::fs::read_to_string(&card).unwrap(), "projected\n");
        for d in [d, remote_dir] { std::fs::remove_dir_all(d).unwrap(); }
    }

    #[test]
    fn recovery_native_corrupt_namespace_requires_repair_or_clean_checkout() {
        let d = dir("corrupt-namespace-switch");
        let ns = d.join(SYNC_DIR);
        std::fs::create_dir_all(&ns).unwrap();
        std::fs::write(ns.join(recovery::RECOVERY_FILE), b"not a journal").unwrap();
        let mut mesh = restricted_peer(1);
        mesh.set_board(BoardBinding::legacy(BOARD));
        let error = mesh.lock_recovery_namespace(&d).unwrap_err().to_string();
        assert!(error.contains("unreadable") && error.contains("verified backup") && error.contains("clean checkout"), "{error}");
        assert!(!error.contains("resume"), "a corrupt journal cannot be resumed: {error}");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn recovery_native_absence_during_stalled_first_create_is_not_a_delete() {
        let d = dir("stalled-first-create");
        let remote_dir = dir("stalled-first-create-remote");
        let path = "card.md";
        let mut peer = TreePeer::new();
        let mut remote = TreePeer::new();
        let create = save_text(&mut remote, &remote_dir, "first checkout\n");
        let original = text_origin(&create, path).unwrap();
        peer.text.faults.insert((path.into(), Barrier::Project));
        for msg in create { peer.apply_and_persist(msg, &d); }
        assert!(peer.text_busy(path) && !d.join(path).exists());
        assert!(peer.detect_missing_in(&d, true).is_empty());
        assert!(peer.detect_missing_in(&d, true).is_empty());
        assert!(peer.text.confirmed_missing.contains(path));
        peer.retry_tick(&d, None);
        assert_eq!(std::fs::read_to_string(d.join(path)).unwrap(), "first checkout\n");
        assert_eq!(text_origin(&peer.full_state(), path).unwrap(), original,
            "a stalled first create must retain the remote origin after two misses");
        for dir in [d, remote_dir] { std::fs::remove_dir_all(dir).unwrap(); }
    }

    #[test]
    fn recovery_native_identical_recreation_after_stalled_first_projection_rebirths() {
        for barrier in [Barrier::Projected, Barrier::Finish] {
            let d = dir("stalled-first-projection");
            let remote_dir = dir("stalled-first-projection-remote");
            let path = "card.md";
            let card = d.join(path);
            let body = "first checkout\n";
            let mut peer = TreePeer::new();
            let mut remote = TreePeer::new();
            let create = save_text(&mut remote, &remote_dir, body);
            let original = text_origin(&create, path).unwrap();
            peer.text.faults.insert((path.into(), barrier));
            for msg in create { peer.apply_and_persist(msg, &d); }
            assert!(peer.text_busy(path) && !peer.seen.contains_key(path));
            assert_eq!(std::fs::read_to_string(&card).unwrap(), body);
            std::fs::remove_file(&card).unwrap();
            assert!(peer.detect_missing_in(&d, true).is_empty());
            assert!(peer.detect_missing_in(&d, true).is_empty());
            std::fs::write(&card, body).unwrap();
            let replies = peer.retry_tick(&d, None);
            assert!(matches!(replies.first(), Some(SyncMsg::Restore { .. })),
                "a projected checkout existed before the confirmed delete: {barrier:?}");
            assert_ne!(text_origin(&replies, path).unwrap(), original);
            assert_eq!(std::fs::read_to_string(&card).unwrap(), body);
            for dir in [d, remote_dir] { std::fs::remove_dir_all(dir).unwrap(); }
        }
    }

    #[test]
    fn recovery_native_observes_editor_save_after_projection_hold() {
        let d = dir("editor-save-after-hold");
        let remote_dir = dir("editor-save-after-hold-remote");
        let mut peer = TreePeer::new();
        let mut remote = TreePeer::new();
        for msg in save_text(&mut peer, &d, "alpha\nmiddle\nomega\n") {
            remote.apply_and_persist(msg, &remote_dir);
        }
        peer.text.save_after_projection_hold = Some("alpha\nmiddle\nOMEGA\n".into());
        for msg in save_text(&mut remote, &remote_dir, "ALPHA\nmiddle\nomega\n") {
            peer.apply_and_persist(msg, &d);
        }
        assert_eq!(std::fs::read_to_string(d.join("card.md")).unwrap(), "ALPHA\nmiddle\nOMEGA\n",
            "the rename save during projection preflight must be observed, not overwritten");
        for dir in [d, remote_dir] { std::fs::remove_dir_all(dir).unwrap(); }
    }

    #[cfg(unix)]
    #[test]
    fn recovery_native_unreadable_subtree_does_not_hold_reconciled_card() {
        use std::os::unix::fs::PermissionsExt;
        let d = crash_after_redo_finish_before_cut_reconciliation();
        let unreadable = d.join("unreadable");
        std::fs::create_dir(&unreadable).unwrap();
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(std::fs::read_dir(&unreadable).is_err());
        let fresh = restart_founder(&d);
        let held = fresh.text.blocks("card.md");
        let published = fresh.full_state().iter().any(|msg| msg.path() == Some("card.md"));
        std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(assert_text_record(&d, &[]), "hello world\n");
        assert!(!held && published, "an unrelated unreadable directory must not hold the reconciled card");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn recovery_native_truncate_save_to_hard_link_is_local_authorship() {
        let d = crash_after_redo_finish_before_cut_reconciliation();
        let card = d.join("card.md");
        let alias = d.join("preview.bin");
        let edited = "world\nfirst save\n";
        std::fs::hard_link(&card, &alias).unwrap();
        std::fs::write(&card, edited).unwrap(); // ordinary truncate-save changes both names
        for _ in 0..2 {
            let fresh = restart_founder(&d);
            assert_eq!(assert_text_record(&d, &[]), "hello world\nfirst save\n");
            assert_eq!(std::fs::read_to_string(&alias).unwrap(), edited);
            assert!(fresh.full_state().iter().any(|msg| matches!(msg,
                SyncMsg::Lww { path, bytes, .. } if path == "preview.bin" && bytes == edited.as_bytes()
            )), "the user's distinct name is an ordinary LWW file");
            assert!(!fresh.records_dir(&d).join("cut-reconciliation.bin").exists());
        }
        TreePeer::new().lock_recovery_namespace(&d).unwrap();
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn recovery_native_hard_linked_row_keeps_field_tombstones_during_recovery() {
        let d = crash_after_redo_finish_before_cut_reconciliation();
        let preview = d.join("preview.bin");
        std::fs::hard_link(d.join("card.md"), &preview).unwrap();
        let mut before = restart_founder(&d);
        write_row(&d, "keep = 1\nremoved = 2\n");
        before.local_changes(&d.join(ROW_P), &d);
        write_row(&d, "keep = 1\n");
        before.local_changes(&d.join(ROW_P), &d);
        let fields = record_fields(&before.full_state(), ROW_P);
        assert!(fields.iter().any(|(name, field)| name == "removed" && field.value.is_none()));
        std::fs::hard_link(d.join(ROW_P), d.join("row-copy.bin")).unwrap();
        drop(before);
        let mut fresh = restart_founder(&d);
        std::fs::remove_file(preview).unwrap();
        fresh.request_rescan();
        fresh.periodic(&d);
        assert_eq!(record_fields(&fresh.full_state(), ROW_P), fields, "same field clocks and tombstone");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn recovery_native_raw_link_does_not_drop_updates_to_user_hard_links() {
        let d = crash_after_redo_finish_before_cut_reconciliation();
        std::fs::hard_link(d.join("card.md"), d.join("preview.bin")).unwrap();
        let mut peer = restart_founder(&d);
        let path = "other.bin".to_owned();
        peer.apply_and_persist(SyncMsg::Lww { path: path.clone(), version: 1, bytes: b"old".to_vec() }, &d);
        std::fs::hard_link(d.join(&path), d.join("other-copy.bin")).unwrap();
        peer.apply_and_persist(SyncMsg::Lww { path: path.clone(), version: 2, bytes: b"new".to_vec() }, &d);
        assert_eq!(std::fs::read(d.join(&path)).unwrap(), b"new", "no reconnect or resync required");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn recovery_native_unreadable_canonical_path_stays_held_and_requests_raw_resync() {
        use std::os::unix::fs::PermissionsExt;
        let d = dir("unreadable-canonical-card");
        let path = "cards/card.md";
        let mut peer = TreePeer::new();
        let mut remote = Syncer::new("remote");
        peer.apply_and_persist(remote.local_text(path, "one\n").unwrap(), &d);
        peer.text.faults.insert((path.into(), Barrier::Finish));
        peer.apply_and_persist(remote.local_text(path, "one\ntwo\n").unwrap(), &d);
        assert!(peer.text_busy(path));
        let parent = d.join("cards");
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert!(std::fs::metadata(d.join(path)).is_err());
        let published = peer.full_state().iter().any(|msg| msg.path() == Some(path));
        peer.apply_and_persist(remote.local_text(path, "one\ntwo\nthree\n").unwrap(), &d);
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!published, "an unreadable canonical path still has a checked name reservation");
        let resync = peer.retry_tick(&d, None).into_iter().find(|msg| matches!(msg,
            SyncMsg::Resync { path: name } if name == path
        )).expect("a raw link must request the deferred update when canonical redo completes");
        for msg in remote.receive(resync).replies { peer.apply_and_persist(msg, &d); }
        assert_eq!(std::fs::read_to_string(d.join(path)).unwrap(), "one\ntwo\nthree\n");
        std::fs::remove_dir_all(d).unwrap();
    }
    #[test]
    fn server_auth_holdback_refuses_link_editor_fallback() {
        let founder = DeviceKey::from_seed(&[0x11; 32]);
        let server = DeviceKey::from_seed(&[0x22; 32]);
        let board = riftpipe_core::security::crypto::BoardSecret::Legacy([0x33; 32]);
        let binding = BoardBinding::from_secret(&board);

        let mut peer = TreePeer::new();
        peer.set_board(binding);
        peer.set_identity(server, true);
        peer.set_auth_caught_up(false);
        assert!(!peer.is_auth_caught_up());

        assert!(peer.add_trust(founder.genesis()));
        assert!(peer.add_trust(founder.set_access(AccessMode::LinkEditor, 1, [1; 16])));
        assert_eq!(
            peer.mode(),
            AccessMode::Restricted,
            "claimed board must not fall back to LinkEditor while !server_auth_caught_up"
        );

        peer.set_auth_caught_up(true);
        assert!(peer.is_auth_caught_up());
        assert_eq!(peer.mode(), AccessMode::LinkEditor);
    }

    #[test]
    fn ingest_request_limited_enforces_session_and_caller_caps_and_overflow() {
        let d = dir("request-limited");
        let mut peer = founder_peer();
        let mut by_caller = HashMap::new();
        let mut total = 0usize;

        let req = |seed: u8| {
            let k = DeviceKey::from_seed(&[seed; 32]);
            JoinRequest::create(&k, format!("dev{seed}"))
        };

        // Caller 1 gets 1 deposit; a second distinct device from caller 1 is rejected.
        peer.ingest_request_limited(req(10), [1; 32], &d, &mut by_caller, &mut total);
        peer.ingest_request_limited(req(11), [1; 32], &d, &mut by_caller, &mut total);
        assert_eq!(peer.pending_requests().len(), 1);
        assert_eq!(total, 1);

        // Callers 2..=4 bring total to 4; caller 5 hits the session cap of 4.
        peer.ingest_request_limited(req(12), [2; 32], &d, &mut by_caller, &mut total);
        peer.ingest_request_limited(req(13), [3; 32], &d, &mut by_caller, &mut total);
        peer.ingest_request_limited(req(14), [4; 32], &d, &mut by_caller, &mut total);
        peer.ingest_request_limited(req(15), [5; 32], &d, &mut by_caller, &mut total);
        assert_eq!(peer.pending_requests().len(), 4);
        assert_eq!(total, 4);

        // Fill inbox to 64 across subsequent wake sessions, then trigger overflow.
        for i in 4..REQUEST_INBOX_CAP {
            let mut c = HashMap::new();
            let mut t = 0usize;
            let mut seed = [0u8; 32];
            seed[0] = (i as u8).wrapping_add(50);
            seed[1] = (i >> 8) as u8;
            let k = DeviceKey::from_seed(&seed);
            peer.ingest_request_limited(
                JoinRequest::create(&k, format!("u{i}")),
                [i as u8; 32],
                &d,
                &mut c,
                &mut t,
            );
        }
        assert_eq!(peer.pending_requests().len(), REQUEST_INBOX_CAP);
        assert!(!peer.inbox_overflow());

        let mut c = HashMap::new();
        let mut t = 0usize;
        peer.ingest_request_limited(req(250), [0xFE; 32], &d, &mut c, &mut t);
        assert!(peer.inbox_overflow(), "65th request sets inbox_overflow");

        // Granting one device keeps inbox_overflow sticky; granting all clears it.
        let ids: Vec<[u8; 32]> = peer.pending_requests().iter().map(|r| r.request.device_id).collect();
        peer.approve_request(ids[0], &d);
        assert!(peer.inbox_overflow(), "sticky while requests remain");
        for id in &ids[1..] {
            peer.approve_request(*id, &d);
        }
        assert!(peer.pending_requests().is_empty());
        assert!(!peer.inbox_overflow(), "clears once inbox is drained empty");
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn inbox_overflow_message_verifies_and_sets_flag() {
        let d = dir("inbox-overflow-msg");
        let founder_key = DeviceKey::from_seed(&[0x41; 32]);
        let server_key = DeviceKey::from_seed(&[0x42; 32]);
        let intruder_key = DeviceKey::from_seed(&[0x43; 32]);
        let board = riftpipe_core::security::crypto::BoardSecret::Legacy([0x44; 32]);
        let topic = board.topic();
        let binding = BoardBinding::from_secret(&board);

        let mut admin = TreePeer::new();
        admin.set_board(binding);
        admin.set_identity(DeviceKey::from_seed(&[0x41; 32]), true);
        let genesis = founder_key.genesis();
        let grant_srv = founder_key.grant(server_key.id(), Role::Member, [7; 16]);
        assert!(admin.add_trust(genesis.clone()));
        assert!(admin.add_trust(grant_srv.clone()));
        assert!(!admin.inbox_overflow());

        // Unauthorized signer is ignored.
        let forged = sign_inbox_overflow(&intruder_key, &topic);
        admin.authorize_and_apply(forged, &d);
        assert!(!admin.inbox_overflow());

        // Authorized server member sets inbox_overflow.
        let mut srv = TreePeer::new();
        srv.set_board(binding);
        srv.set_identity(server_key, true);
        assert!(srv.add_trust(genesis));
        assert!(srv.add_trust(grant_srv));
        assert!(srv.make_inbox_overflow(&topic).is_none());
        srv.inbox_overflow = true;
        let msg = srv.make_inbox_overflow(&topic).expect("signed overflow");
        admin.authorize_and_apply(msg, &d);
        assert!(admin.inbox_overflow());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn bundle_snapshot_export_and_restore_roundtrip() {
        let d = dir("bundle-roundtrip");
        let founder_key = DeviceKey::from_seed(&[0x51; 32]);
        let server_key = DeviceKey::from_seed(&[0x52; 32]);
        let joiner_key = DeviceKey::from_seed(&[0x53; 32]);
        let board = riftpipe_core::security::crypto::BoardSecret::Legacy([0x54; 32]);
        let binding = BoardBinding::from_secret(&board);

        let mut peer1 = TreePeer::new();
        peer1.set_board(binding);
        peer1.set_identity(DeviceKey::from_seed(&[0x52; 32]), true);
        peer1.set_auth_caught_up(true);
        assert!(peer1.add_trust(founder_key.genesis()));
        let mut remote = Syncer::new("remote");
        peer1.apply_and_persist(remote.local_text("note.md", "hello\n").unwrap(), &d);
        let req = JoinRequest::create(&joiner_key, "Joiner");
        let mut by_c = HashMap::new();
        let mut tot = 0usize;
        peer1.ingest_request_limited(req.clone(), [9; 32], &d, &mut by_c, &mut tot);

        let snap = peer1.export_bundle_state();
        let bundle = crate::server::bundle::BoardBundleV1 {
            format: crate::server::bundle::FORMAT_V1,
            topic: board.topic(),
            bundle_gen: 1,
            board,
            claimed: snap.claimed,
            auth_caught_up: snap.auth_caught_up,
            inbox_overflow: snap.inbox_overflow,
            durable_paths: snap.durable_paths,
            files: snap.files,
            trust: snap.trust,
            epochs: snap.epochs,
            pending_requests: snap.pending_requests,
            peers: Vec::new(),
        };

        let mut peer2 = TreePeer::new();
        peer2.set_board(binding);
        peer2.set_identity(server_key, true);
        peer2.restore_bundle_state(&bundle);
        assert_eq!(peer2.trust_entries().len(), 1);
        assert_eq!(peer2.pending_requests().len(), 1);
        assert_eq!(peer2.pending_requests()[0].request.device_id, joiner_key.id());
        assert!(peer2.is_auth_caught_up());
        assert_eq!(peer2.export_bundle_state().durable_paths.len(), 1);
        // Materializing into a fresh scratch dir lets subsequent TextDeltas apply cleanly
        // without tripping text recovery ("committed text record disappeared").
        let d2 = dir("bundle-roundtrip-scratch");
        peer2.materialize_bundle_dir(&d2).unwrap();
        assert_eq!(std::fs::read_to_string(d2.join("note.md")).unwrap(), "hello\n");
        peer2.apply_and_persist(remote.local_text("note.md", "hello world\n").unwrap(), &d2);
        assert!(peer2.text.blocked.is_empty(), "restored text path must not be blocked");
        assert_eq!(std::fs::read_to_string(d2.join("note.md")).unwrap(), "hello world\n");
        std::fs::remove_dir_all(&d2).ok();
        std::fs::remove_dir_all(&d).ok();
    }
}
