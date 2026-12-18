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

mod auth;
mod bundle;
mod fs_watch;
mod io;
mod text_recovery;
mod wire;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use riftpipe_core::security::epoch::{AccessMode, AccessResend, AuthResend, EpochBook};
use riftpipe_core::security::identity::{BoardBinding, DeviceId, DeviceKey, TrustEntry, TrustLog};
use riftpipe_core::security::onboard::JoinRequest;
use riftpipe_core::sync::recovery::RebirthCounter;
use riftpipe_core::sync::{HelloCmp, MeshMsg, Syncer};

use crate::sync::recovery::TextRecovery;

#[cfg(test)]
use auth::RevokeStop;
use fs_watch::safety_scan_interval;

pub use auth::{AuthRestore, PendingRequest, StartupAccess, StartupGrant, REQUEST_INBOX_CAP};
pub use bundle::{BundleSnapshot, WAKE_DEPOSIT_CAP_PER_CALLER, WAKE_DEPOSIT_CAP_PER_SESSION};
pub use fs_watch::{prepare_dir, watch};
pub(crate) use fs_watch::{is_change, scan_files, DELETE_CHECK, SYNC_DIR};
pub use wire::{connect, run, run_over};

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
    /// How an applied Hello compared to our state (anti-entropy).
    pub(crate) hello: Option<HelloCmp>,
    /// Verified author of an admitted `SignedSync` (or `Sealed(SignedSync)`).
    pub(crate) author: Option<DeviceId>,
}

impl Outbound {
    pub(super) fn swarm(swarm: Vec<MeshMsg>) -> Self {
        Outbound { swarm, swarm_keys: Vec::new(), hello: None, author: None }
    }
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

    /// Allow dev/loopback server URLs in `TrustEntry::Server` (for hermetic tests).
    pub fn set_allow_dev_urls(&mut self, allow: bool) {
        self.trust.set_allow_dev_urls(allow);
    }

    /// Monotonic counter bumped on every `Syncer` state mutation (for wake settle quiet detection).
    pub fn syncer_generation(&self) -> u64 {
        self.syncer.generation()
    }

    /// Where this tree's durable records live under `dir`.
    pub(super) fn records_dir(&self, dir: &Path) -> PathBuf {
        match &self.board {
            Some(t) => dir.join(SYNC_DIR).join(t.iter().map(|b| format!("{b:02x}")).collect::<String>()),
            None => dir.join(SYNC_DIR),
        }
    }

    /// The syncer's change counter — the mesh driver feeds it to `AntiEntropy::poll`.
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
