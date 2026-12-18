//! Platform-agnostic per-file tree sync: the wire messages + merge state, shared
//! by the browser (`riftpipe-web`) and native (`riftpipe`), so both ends speak ONE
//! protocol over whatever transport (`TreeSync` on iroh or WebRTC).
//!
//! Text files (`*.md`) are eg-walker CRDTs synced as
//! **events**: peers exchange version vectors on connect, then ship only the ops
//! the other lacks (`ops_since` / `encode_delta`) — not the whole history every
//! edit. First-connect and reconnect are the same operation ("send me everything
//! since version X"; a fresh peer is X = empty). Structural (non-text) files are
//! last-writer-wins; the same connect handshake carries their `(path, version)`
//! inventory, so a peer that lacks or is stale on one receives it immediately —
//! no re-touch needed. No I/O, no clock — callers persist the result, and their
//! [`DurablePath`] records, and pass a millisecond `now` for LWW versions.

pub mod antientropy;
pub mod events;
pub mod head;
pub mod outqueue;
pub mod recovery;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::file_types::binary::image::{ImageSv, TileImage};
use crate::file_types::record::{self, Field, Fields};
use crate::sync::recovery::{
    ActiveCut, CutUpdate, DraftTextInput, IntentId, LateCut, OpSpan, PathCut, ProjectionPhase, TextDraft, TextIntent,
    VisibleBase,
};
use crate::file_types::text::EgWalkerText;

/// THE text-vs-LWW classification: `.md` files merge as text CRDTs, everything
/// else as whole-file LWW. Single-sourced here because every peer must agree —
/// the same path riding both channels (one peer pushing text deltas, another
/// LWW) gives two conflicting merge semantics for one file. Native drivers,
/// the browser's priming, and the browser's live-push entry all call this;
/// apps never pick a channel themselves.
pub fn is_text_path(path: &str) -> bool {
    path.ends_with(".md")
}

/// The append-only WAL channel (`docs/planned/wal-db.md`, tree dialect): a `*.wal` file is a
/// log of frames in one agreed order, never a text doc or an LWW file. Checked before
/// [`is_text_path`].
pub fn is_wal_path(path: &str) -> bool {
    path.ends_with(".wal")
}

/// THE record classification: a row's fields file (`row.toml`, exact case) merges per field over
/// [`SyncMsg::Record`]; checked inside the structural channel (`local_lww` dispatches). The
/// classes are disjoint by name — `.wal`, then `.png` image, then `row.toml` record, then `.md`
/// text, else LWW — so the order drivers test them in can't change a path's channel.
pub fn is_record_path(path: &str) -> bool {
    path == "row.toml" || path.ends_with("/row.toml")
}

/// Frames per outgoing [`SyncMsg::WalFrames`] (catch-up is split into batches of at most this
/// many frames and about [`WAL_BATCH_BYTES`]).
pub const WAL_BATCH_FRAMES: usize = 256;
/// Approximate encoded bytes per outgoing [`SyncMsg::WalFrames`] batch.
pub const WAL_BATCH_BYTES: usize = 64 * 1024;
/// Approximate WAL bytes one `Hello` reply (or one `full_state`) carries, lowest seqs first —
/// well under [`crate::sync::outqueue::OUT_QUEUE_MAX_BYTES`], so a catch-up larger than the
/// outbound queue isn't shed down to its highest frames (which would wait forever on the shed
/// ones); each anti-entropy round makes progress instead.
pub const WAL_REPLY_MAX_BYTES: usize = crate::sync::outqueue::OUT_QUEUE_MAX_BYTES / 16;
/// Receive cap: frames past this in one [`SyncMsg::WalFrames`] are dropped (a later
/// `Hello` round re-asks for them).
pub const WAL_MAX_FRAMES_PER_MSG: usize = 4096;

/// THE image classification, the third part of the single rule (text `.md`, image `.png`,
/// everything else LWW): `.png` files (any case) merge as tile images
/// ([`TileImage`]) on the strategy channel (`StratAdvert`/`StratDelta`), never as
/// whole-file `Lww`. Every peer must agree, so drivers and the browser call this.
pub fn is_image_path(path: &str) -> bool {
    path.to_ascii_lowercase().ends_with(".png")
}

/// The file name (no extension) a driver stores `path`'s durable record under:
/// 32 hex chars of blake3(path) — fixed length, filesystem-safe, no path structure.
pub fn record_name(path: &str) -> String {
    blake3::hash(path.as_bytes()).as_bytes()[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// One path's durable sync state — what a driver stores (in a never-synced dot-dir)
/// so a restarted peer resumes the SAME history: text keeps its eg-walker oplog (so
/// its origin is unchanged and concurrent edits still merge), LWW keeps its version
/// (so re-opening never re-stamps a stale file as newest). `disk` = blake3 of the
/// bytes this state materializes. Disk format (postcard): APPEND variants only —
/// pinned by `tests::durable_record_layout_is_pinned`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct DurablePath {
    pub path: String,
    pub kind: DurableKind,
    pub disk: [u8; 32],
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum DurableKind {
    Text { ops: Vec<u8> },
    Lww { version: u64 },
    /// APPENDED: the path is deleted — its tombstone, plus the deleted text doc's oplog (empty for LWW
    /// or a tombstone learned for a never-held path), so a stale copy arriving after a restart is
    /// still recognized and the delete is never undone by a restore.
    /// `past`: the earlier-round text tombstones the path was re-created after (see
    /// `Syncer::past`).
    Deleted { tomb: TreeTombstone, ops: Vec<u8>, past: Vec<PastTomb> },
    /// APPENDED: a text doc re-created after deletion(s) `superseded` (which it overrules); `past`
    /// as for `Deleted`. Empty `ops` with a zero disk digest represents a standalone Restore:
    /// the path is untombed, but has no document or file yet.
    TextReborn { ops: Vec<u8>, superseded: Vec<u64>, past: Vec<PastTomb> },
    /// APPENDED: an LWW file re-created after deletion(s) `superseded`.
    LwwReborn { version: u64, superseded: Vec<u64> },
    /// APPENDED (v7): an image path's tile state (`TileImage::encode_state`) plus the deletion
    /// ids it overrules (empty unless re-created). `disk` = blake3 of its canonical PNG.
    Image { state: Vec<u8>, superseded: Vec<u64> },
    /// APPENDED (v7): a row's per-field state (a record path, [`is_record_path`]).
    Record { fields: Vec<(String, Field)> },
    /// APPENDED (v7): a row re-created after deletion(s) `superseded`.
    RecordReborn { fields: Vec<(String, Field)>, superseded: Vec<u64> },
}

/// What [`Syncer::restore`] found.
pub enum Restored {
    /// The file matches the record: history restored, nothing new.
    Clean,
    /// The file changed while we were down: history restored + this local edit
    /// (already applied to our state; the driver re-saves the record).
    Changed(SyncMsg),
    /// No file, but a live record: the file was deleted while we were down — now tombstoned; this
    /// Delete (also in full_state) syncs it. The driver re-saves the record.
    Deleted(SyncMsg),
    /// A corrupt record, a kind/path mismatch, a dot-path, or the path already has state: nothing
    /// restored — treat the file as new (or drop the record).
    Unusable,
}

/// The riftpipe wire-protocol version, announced to peers so a mismatch can
/// be SURFACED (a warning in the app / on stderr) instead of silently
/// degrading. Bump on any protocol change worth telling users about.
/// v0 is implicit — peers that predate versioning never announce (detected
/// via [`VersionMonitor::on_presence`]). v1: the strategy channel
/// (`StratAdvert`/`StratDelta`), mesh chunking, and version announcements.
/// v2: mesh security (`crypto`) — topic = `H(secret)` and AEAD-sealed frames;
/// a v2 board's topic differs from v1's, so v1/v2 peers land on different
/// topics and simply don't meet (changing the rendezvous is inherent to
/// blinding it), rather than meeting and mismatching.
/// v3: device-linking auth wire types — `MeshMsg::Trust` (replicated trust log)
/// and `MeshMsg::SignedSync` (signed writes). Both APPENDED, so an open-mode
/// board stays wire-compatible; enforcement is opt-in per board.
/// v4: two APPENDED additions, one bump. (a) Epoch-sealed content for
/// restricted boards — `MeshMsg::Epoch` (admin-signed wrapped epoch keys) and
/// `MeshMsg::Sealed` (content under the current epoch key); open boards are
/// wire-identical. (b) Folder-mode deletes — `SyncMsg::StratDelete` (a v3
/// folder peer skips it and keeps deleted files). The bump surfaces both.
/// v5: passkey device-linking — two APPENDED `TrustEntry` variants (`Passkey`: an
/// Admin registers a WebAuthn credential; `PasskeyLink`: a device joins vouched for
/// by an assertion from it), carried in `MeshMsg::Trust`. A v4 peer fails to decode
/// those frames and skips them, so it never authorizes a passkey-linked device (and
/// drops its writes) — the bump surfaces that.
/// v6: tree/mesh deletes — two APPENDED SyncMsg variants, Delete (8, a tombstone) and Restore (9). A v5 peer fails to decode either and skips it, so it keeps deleted files and re-offers them on catch-up (v6 peers re-assert the delete) — the bump surfaces that.
/// v7 (one bump, four additions): (a) tree-dialect WAL — APPENDED SyncMsg::WalFrames (10); a `.wal` path's entry in Hello.versions carries its per-writer contiguous watermarks. A v6 peer skips WalFrames (gets no WAL appends) and reads the Hello entry as a text doc it lacks (bounded anti-entropy retries). (b) the general-access dial — one APPENDED TrustEntry variant (Access, index 5) carried in MeshMsg::Trust. A v6 peer fails to decode it and skips it, so it keeps treating a claimed board as Restricted (seals its writes, drops unsealed ones). (c) `.png` files (`is_image_path`) sync as tile images on the existing strategy-channel variants (`StratAdvert` = an `image::ImageSv`, `StratDelta` = a tile patch), which the tree/mesh dialect now speaks for image paths, instead of whole-file `Lww`. No new variants. A v6 peer ignores the strategy messages and still sends `Lww` for its `.png` writes, which v7 ignores, so images don't sync across v6/v7. (d) rows as documents — APPENDED SyncMsg::Record (11) + per-field merge for record paths (row.toml); a peer without it skips Record and treats row.toml as whole-file LWW (its Hello entry for a row is read as an LWW version), so such boards don't exchange rows. The bump surfaces all four.
/// v8: creator-bound claims — APPENDED `TrustEntry::BoundGenesis` (index 6) and
/// `MeshMsg::ClaimDelegation` (index 11). A v7 peer fails to decode either and skips it,
/// while remaining wire-compatible on legacy v1 boards (`BoardSecret::Legacy`). Creator-bound
/// v2 boards use `t2.` tickets and separate v2 topic/AEAD contexts, so v7 peers never join them.
/// v9: board server additions — APPENDED `TrustEntry::Server` (index 7) and
/// `MeshMsg::InboxOverflow` (index 12). A v8 peer fails to decode either and skips it cleanly.
pub const PROTOCOL_VERSION: u32 = 9;

/// Per-chunk payload budget for [`encode_mesh_frames`]. iroh-gossip's message
/// limit defaults to 4096 bytes and is enforced on SEND AND RECEIVE — so
/// rather than raising it (which would make every already-deployed peer error
/// on receiving a bigger frame, forcing reloads), we keep EVERY frame under
/// the default and split big messages into [`MeshMsg::Chunk`]s. A peer that
/// predates chunking skips the unknown variant cleanly — it just misses big
/// files, exactly as it always did. 3800 leaves room for the chunk envelope
/// (postcard varints + id) and the gossip header inside 4096.
pub const MESH_CHUNK_PAYLOAD: usize = 3800;
/// Reassembly cap: reject a `total` beyond this (~15 MiB) so a bogus header
/// can't balloon memory.
const MESH_MAX_CHUNKS: u32 = 4096;
/// Concurrent in-flight reassemblies per receiver, shared by all senders;
/// oldest is evicted beyond this.
const MESH_ASSEMBLY_SLOTS: usize = 64;

/// A compact per-document state vector: `(agent, seq)` tips (usually one or two).
type Vv = Vec<(String, usize)>;
/// A document's origin (root op id) — the reliable "same document?" identity.
type Origin = Option<(String, usize)>;

/// WIRE COMPAT: postcard encodes by variant index, so variant order and field
/// shapes are load-bearing — deployed peers already speak this layout. New
/// variants may only be APPENDED (an old peer fails to decode an unknown index
/// and skips the message — every driver already does); existing variants must
/// never change shape or position. Guarded by `wire_compat` tests below.
#[derive(Serialize, Deserialize)]
pub enum SyncMsg {
    /// Connect handshake: "here are the version vectors of the text docs I have,
    /// and the LWW versions of my structural files — reply with anything I'm
    /// missing or stale on." Sent by both peers on connect (empty lists are valid
    /// and still solicit the other's files). On the gossip mesh an anti-entropy
    /// `Hello` goes to direct neighbors, but the `NeighborUp` one, an escalated
    /// anti-entropy round, and every reply go swarm-wide: iroh-gossip delivers a
    /// neighbors-only message to plumtree-EAGER peers only, and the other side may
    /// already be lazy (pruned right after NeighborUp, or a stale entry after a
    /// same-key restart — both ends of an edge can be), so a neighbors-only message
    /// can miss it. For a record path ([`is_record_path`]) the `lww_versions` u64 is
    /// [`record::digest`] of its fields, not a version: a mismatch means "send me your full
    /// record" (merge is a join, so one exchange each way equalizes the digests).
    Hello { versions: Vec<(String, Vv)>, lww_versions: Vec<(String, u64)> },
    /// A text delta: the ops the recipient lacks for `path`, the sender's version
    /// vector (so the recipient learns what the sender has), and the doc's origin
    /// (so a same-path but independently-created doc is detected, not interleaved).
    TextDelta { path: String, ops: Vec<u8>, vv: Vv, origin: Origin },
    /// "I couldn't apply your delta for `path` (missing an ancestor) — send me the
    /// full self-contained state." The recovery path when a delta can't bridge.
    Resync { path: String },
    /// A whole-file last-writer-wins update; newest version wins.
    Lww { path: String, version: u64, bytes: Vec<u8> },
    /// The generic **strategy channel** (folder mode's multi-algorithm sync —
    /// rsync, wal-db, lww-record, …): an advertisement of what the sender holds
    /// for `path`, as the resource's algorithm encodes it (`sv` is opaque —
    /// a version vector, block checksums, a WAL watermark). `reply: true` asks
    /// the peer to advertise back (sent on connect, local change, heartbeat);
    /// `reply: false` is that answer, so the exchange can't ping-pong forever.
    /// [`Syncer`] ignores these except for image paths ([`is_image_path`]): the tree `Syncer`
    /// handles them for image paths only (`sv` = an `image::ImageSv`); otherwise the
    /// workspace/strategy layer drives them.
    StratAdvert { path: String, sv: Vec<u8>, reply: bool },
    /// A strategy-channel delta for `path`, opaque to the wire: whatever the
    /// resource's algorithm `merge`s (rsync token stream, WAL frames, …). The tree
    /// `Syncer` handles them for image paths only (`bytes` = a `TileImage` patch).
    StratDelta { path: String, bytes: Vec<u8> },
    /// "I speak protocol `proto`" — sent alongside the connect handshake so
    /// the driver can warn when the peer's version differs. [`Syncer`]
    /// ignores it; drivers intercept.
    Version { proto: u32 },
    /// Folder-mode **tombstone** on the strategy channel: "I deleted `path`".
    /// `ids` name the deletion(s) this tombstone stands for (oldest first;
    /// carried unchanged by every peer that adopts the tombstone, merged when
    /// two peers delete independently), so a peer that has since RE-CREATED
    /// the file can recognize — and reject — an old deletion: it keeps the file
    /// if ANY id is one it overrode. Receivers ignore ids beyond a small cap.
    /// `seen` is the
    /// deleter's recent content fingerprints (blake3-32 of what each replica
    /// materializes, oldest first): a peer applies the delete only if its own
    /// current fingerprint is one the deleter had already seen; otherwise it
    /// holds a concurrent edit, which wins (it answers with a self-contained
    /// `StratDelta` and the deleter resurrects the file). [`Syncer`] ignores it.
    /// APPENDED (wire index 7): peers that predate it skip it cleanly.
    StratDelete { path: String, ids: Vec<u64>, seen: Vec<[u8; 32]> },
    /// Tree-dialect **tombstone** (text CRDT or LWW file): "I deleted `path`". `ids`: deterministic
    /// deletion ids it stands for (oldest first; merged across independent deletes) — a peer that
    /// re-created the path after any of them answers `Restore`. `seen`: blake3 fingerprints of the
    /// content the deleters removed. `origin`/`vv`: the deleted text doc's origin + frontier (empty for
    /// LWW). `version`: the deleted LWW version (0 for text). A receiver deletes only if it provably
    /// holds nothing the deleter hadn't seen; otherwise its concurrent edit wins and it answers with
    /// its full state. APPENDED (wire index 8, v6). Folder sessions ignore it.
    Delete { path: String, ids: Vec<u64>, seen: Vec<[u8; 32]>, origin: Origin, vv: Vv, version: u64 },
    /// "My copy of `path` re-creates it after deletion(s) `ids` — they are overruled." Sent with the
    /// full state by a peer refusing a stale `Delete`; a peer whose tombstone shares an id drops it.
    /// APPENDED (wire index 9, v6).
    Restore { path: String, ids: Vec<u64> },
    /// A tree-dialect WAL append (`*.wal`, see [`is_wal_path`]): frames of `path`'s append-only
    /// log the recipient may lack — a live append, a `Hello` answer (frames past the asker's
    /// watermarks), or catch-up (`full_state`). Idempotent; receivers drop invalid frames
    /// (`wal::valid_frame`). APPENDED (wire index 10, v7): a v6 peer fails to decode it and skips it.
    WalFrames { path: String, frames: Vec<crate::file_types::wal::Frame> },
    /// A row's FULL per-field state (`record::Field` stamps, tombstoned fields included) for a
    /// record path ([`is_record_path`]); the receiver joins it per field. Always full, so a newer
    /// one supersedes a queued older one. APPENDED (wire index 11, v7): a peer without the record
    /// channel fails to decode it and skips it.
    Record { path: String, fields: Vec<(String, Field)> },
}

impl SyncMsg {
    /// A **read request**: asks for state and changes nothing (`Hello`, `Resync`). On an
    /// Anyone-with-link Viewer board a non-member may send these — answered via
    /// [`Syncer::receive_untrusted_read`] — but nothing else it sends is applied.
    pub fn is_read_request(&self) -> bool {
        matches!(self, SyncMsg::Hello { .. } | SyncMsg::Resync { .. })
    }

    /// Final publication filter, including the inventory of a Hello. Use it before signing
    /// or enqueueing, for both unsolicited messages and direct/read-only replies.
    pub fn without_blocked_paths(mut self, mut blocked: impl FnMut(&str) -> bool) -> Option<Self> {
        if let Self::Hello { versions, lww_versions } = &mut self {
            versions.retain(|(path, _)| !blocked(path));
            lww_versions.retain(|(path, _)| !blocked(path));
        } else if self.path().is_some_and(&mut blocked) {
            return None;
        }
        Some(self)
    }

    /// The single path this message names, if any.
    pub fn path(&self) -> Option<&str> {
        match self {
            Self::TextDelta { path, .. } | Self::Resync { path } | Self::Lww { path, .. }
            | Self::StratAdvert { path, .. } | Self::StratDelta { path, .. } | Self::StratDelete { path, .. }
            | Self::Delete { path, .. } | Self::Restore { path, .. } | Self::WalFrames { path, .. }
            | Self::Record { path, .. } => Some(path),
            Self::Hello { .. } | Self::Version { .. } => None,
        }
    }
}

/// How a peer's `Hello` compares to our state (anti-entropy).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HelloCmp {
    pub we_ahead: bool,
    pub they_ahead: bool,
}
impl HelloCmp {
    pub fn consistent(&self) -> bool {
        !self.we_ahead && !self.they_ahead
    }
    /// What a non-member's read request (`Admit::ReadOnly`) tells anti-entropy; `None` =
    /// don't count it as an answer. A reader can't give us anything, so it is never
    /// "ahead" of a member (a link-holder's held edits would keep the edge from ever
    /// settling). But a view-only peer whose neighbor reader is ahead of it must not count
    /// that as answered: its round then escalates swarm-wide and members fill in what it
    /// missed (LWW files, deletes).
    pub fn from_reader(mut self, view_only: bool) -> Option<Self> {
        if view_only && self.they_ahead {
            return None;
        }
        self.they_ahead = false;
        Some(self)
    }
}

/// What travels over a gossip-mesh topic: tree [`SyncMsg`]s plus periodic
/// presence, so peers can build a routing map for debugging.
///
/// This is the single wire type for the mesh: both the native transport
/// (`src/sync/mesh.rs`) and the browser (`web/src/network/gossip/mod.rs`) use it directly.
/// WIRE COMPAT: postcard encodes by variant index, so variant order and field
/// shapes are load-bearing — deployed browsers already speak this layout.
#[derive(Serialize, Deserialize)]
pub enum MeshMsg {
    /// A tree sync message, broadcast epidemically to the whole mesh.
    Sync(SyncMsg),
    /// "I am `id`, directly connected to `neighbors`." Aggregated into the map.
    Presence { id: [u8; 32], neighbors: Vec<[u8; 32]> },
    /// One piece of a message too big for a single gossip frame (the library
    /// caps frames at 4 KiB): `bytes` is `chunk_index`'th slice of an encoded
    /// `MeshMsg` split by [`encode_mesh_frames`]; [`MeshAssembler`] reassembles.
    /// `id` is a content hash, so a re-broadcast reuses the same reassembly
    /// slot. APPENDED variant: peers that predate it skip it cleanly.
    Chunk { id: u64, index: u32, total: u32, bytes: Vec<u8> },
    /// "Peer `id` speaks protocol `proto`" — broadcast right BEFORE every
    /// `Presence`, so a `Presence` from a peer that never announced marks a
    /// pre-versioning (v0) peer. Fed to [`VersionMonitor`]; drivers surface
    /// what it flags.
    Version { id: [u8; 32], proto: u32 },
    /// A signed trust-log entry (device-linking auth) — broadcast so every peer
    /// converges on the authorized device set. Fed to
    /// [`identity::TrustLog`](crate::security::identity::TrustLog). APPENDED: peers that
    /// predate auth skip it cleanly. `TrustEntry`'s own variants are append-only too
    /// (pinned in `wire_compat`).
    Trust(crate::security::identity::TrustEntry),
    /// A **signed** tree write: the payload is a postcard-encoded [`SyncMsg`]
    /// signed by its author (device-linking auth). A driver enforcing signing
    /// verifies it against the trust log before applying; an open-mode peer that
    /// predates auth skips the unknown variant. APPENDED.
    SignedSync(crate::security::identity::SignedWrite),
    /// A signed **request to join** a locked board, broadcast by a would-be
    /// writer (the Google-Docs "request access" flow). An admin peer collects it
    /// and — on approval — replies with a `Trust` grant. Self-authenticating via
    /// its signature; peers that predate it skip the unknown variant. APPENDED.
    Request(crate::security::onboard::JoinRequest),
    /// An Admin-signed epoch announcement carrying wrapped epoch keys (restricted
    /// boards). APPENDED (v4): older peers skip it.
    Epoch(crate::security::epoch::EpochAnnounce),
    /// Content (`Sync`/`SignedSync`) sealed under an epoch key — only devices
    /// wrapped into that epoch can open it. APPENDED (v4).
    Sealed(crate::security::epoch::SealedMsg),
    /// "Peer `id` holds the board's full auth log, and its genesis names `founder`
    /// (`None`: unclaimed)": it hosts the board, or caught up with a peer that does.
    /// Sent right after the sender's auth catch-up (trust log + epoch announces) and
    /// ahead of its `Hello`, so a link-joined browser may catch up with any such peer
    /// before it claims, not only with the link's host (SECURITY.md → *Known limits*).
    /// Counts only when it arrives straight from `id`. APPENDED: older peers skip it,
    /// and never send it, so they count only as the link's host. No protocol bump: an
    /// older peer loses nothing by skipping it.
    AuthComplete { id: [u8; 32], founder: Option<[u8; 32]> },
    /// "Send me your `AuthComplete` again": a link-joined browser that lost messages
    /// (gossip `Lagged`, a failed batch) while it waits to claim forgets every
    /// `AuthComplete` it held, and asks its neighbors. A neighbor that holds the board's
    /// full auth log answers one straight from its sender as it does a new neighbor: auth
    /// catch-up, `AuthComplete`, then its `Hello`. APPENDED: older peers skip it. No
    /// protocol bump.
    AuthCompleteRequest,
    /// Creator's signed delegation allowing one target device to sign `BoundGenesis`
    /// on an unclaimed creator-bound board (protocol v8, APPENDED at index 11).
    ClaimDelegation(crate::security::identity::ClaimDelegation),
    /// Server-signed notification that the board's `JoinRequest` inbox overflowed (protocol v9, APPENDED at index 12).
    InboxOverflow { by: crate::security::identity::DeviceId, sig: Vec<u8> },
}

fn inbox_overflow_msg(board: &[u8; 32], by: &crate::security::identity::DeviceId) -> Vec<u8> {
    postcard::to_allocvec(&("riftpipe-inbox-overflow-v1", board, by)).expect("encode")
}

/// Sign a [`MeshMsg::InboxOverflow`] notice scoped to `board` (its gossip topic).
pub fn sign_inbox_overflow(key: &crate::security::identity::DeviceKey, board: &[u8; 32]) -> MeshMsg {
    let by = key.id();
    let sig = key.sign(&inbox_overflow_msg(board, &by)).to_vec();
    MeshMsg::InboxOverflow { by, sig }
}

/// Verify a [`MeshMsg::InboxOverflow`] signature against `board` and current `trust` authorization.
pub fn verify_inbox_overflow(
    board: &[u8; 32],
    by: &crate::security::identity::DeviceId,
    sig: &[u8],
    trust: &crate::security::identity::TrustLog,
) -> bool {
    trust.is_authorized(by) && crate::security::identity::verify(by, &inbox_overflow_msg(board, by), sig)
}

/// The least time between two answers to one neighbor's `MeshMsg::AuthCompleteRequest`.
/// A waiting browser asks at most every `AUTH_COMPLETE_REQUEST_MS`, so an honest one is
/// always answered; a link-holder that asks faster gets no more re-sent auth logs.
pub const AUTH_COMPLETE_ANSWER_MS: u64 = 5_000;

/// How often a link-joined browser that waits to claim asks its neighbors for a fresh
/// `AuthComplete` after it lost messages, until it catches up.
pub const AUTH_COMPLETE_REQUEST_MS: u64 = 10_000;
const _: () = assert!(AUTH_COMPLETE_ANSWER_MS <= AUTH_COMPLETE_REQUEST_MS);

/// The neighbors whose `MeshMsg::AuthCompleteRequest` this peer answered in the last
/// `AUTH_COMPLETE_ANSWER_MS`, with when.
#[derive(Default)]
pub struct AuthCompleteAnswers(BTreeMap<[u8; 32], u64>);

impl AuthCompleteAnswers {
    /// Whether to answer `from`'s request at `now_ms`; if so, it is noted.
    pub fn due(&mut self, from: [u8; 32], now_ms: u64) -> bool {
        self.0.retain(|_, at| now_ms.saturating_sub(*at) < AUTH_COMPLETE_ANSWER_MS);
        if self.0.contains_key(&from) {
            return false;
        }
        self.0.insert(from, now_ms);
        true
    }
}

/// FNV-1a 64-bit — a tiny, dependency-free content hash for chunk ids. Not
/// cryptographic; a collision only merges two identical-id reassemblies, and
/// the resulting decode failure is dropped like any corrupt frame.
fn fnv64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    h
}

/// Encode `msg` as ready-to-broadcast gossip frames: one plain frame when it
/// fits the per-frame budget, else a series of [`MeshMsg::Chunk`]s. Every
/// returned frame stays under iroh-gossip's 4 KiB default, so no peer — however
/// old — ever receives an over-limit frame.
pub fn encode_mesh_frames(msg: &MeshMsg) -> Vec<Vec<u8>> {
    let Ok(encoded) = postcard::to_allocvec(msg) else { return Vec::new() };
    if encoded.len() <= MESH_CHUNK_PAYLOAD {
        return vec![encoded];
    }
    let id = fnv64(&encoded);
    let total = encoded.len().div_ceil(MESH_CHUNK_PAYLOAD) as u32;
    encoded
        .chunks(MESH_CHUNK_PAYLOAD)
        .enumerate()
        .filter_map(|(index, part)| {
            postcard::to_allocvec(&MeshMsg::Chunk {
                id,
                index: index as u32,
                total,
                bytes: part.to_vec(),
            })
            .ok()
        })
        .collect()
}

/// One in-flight chunked message being reassembled.
struct Assembly {
    total: u32,
    parts: Vec<Option<Vec<u8>>>,
    received: u32,
}

/// Turns incoming gossip frames back into [`MeshMsg`]s: plain messages pass
/// straight through; [`MeshMsg::Chunk`]s are buffered per content id and the
/// whole message is returned when the last piece lands. Bounded: at most
/// [`MESH_ASSEMBLY_SLOTS`] concurrent reassemblies — oldest evicted; the
/// eviction count lets the driver run an anti-entropy round — and a `total`
/// cap so a bogus header can't balloon memory.
#[derive(Default)]
pub struct MeshAssembler {
    slots: HashMap<u64, Assembly>,
    /// Insertion order for eviction (ids, oldest first).
    order: Vec<u64>,
    /// Count of dropped partial messages (oldest evicted beyond
    /// `MESH_ASSEMBLY_SLOTS`) — drivers trigger anti-entropy on change.
    evicted: u64,
}

impl MeshAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one received frame; returns a complete message if this frame
    /// finished one (or WAS one). Undecodable frames return `None`.
    pub fn feed(&mut self, frame: &[u8]) -> Option<MeshMsg> {
        let msg = postcard::from_bytes::<MeshMsg>(frame).ok()?;
        let MeshMsg::Chunk { id, index, total, bytes } = msg else {
            return Some(msg);
        };
        if total == 0 || total > MESH_MAX_CHUNKS || index >= total {
            return None;
        }
        if !self.slots.contains_key(&id) {
            if self.order.len() >= MESH_ASSEMBLY_SLOTS {
                let evict = self.order.remove(0);
                self.slots.remove(&evict);
                self.evicted += 1;
            }
            self.order.push(id);
            self.slots
                .insert(id, Assembly { total, parts: vec![None; total as usize], received: 0 });
        }
        let slot = self.slots.get_mut(&id)?;
        if slot.total != total {
            return None; // id collision with a different shape — drop
        }
        if slot.parts[index as usize].is_none() {
            slot.parts[index as usize] = Some(bytes);
            slot.received += 1;
        }
        if slot.received < slot.total {
            return None;
        }
        let assembly = self.slots.remove(&id)?;
        self.order.retain(|x| *x != id);
        let whole: Vec<u8> = assembly.parts.into_iter().flatten().flatten().collect();
        match postcard::from_bytes::<MeshMsg>(&whole).ok()? {
            // A chunked chunk is nonsense — refuse the recursion.
            MeshMsg::Chunk { .. } => None,
            inner => Some(inner),
        }
    }

    /// A dropped partial message — drivers trigger anti-entropy on change.
    pub fn evictions(&self) -> u64 {
        self.evicted
    }
}

/// One peer's announced protocol version (0 = never announced, i.e. a peer
/// that predates versioning).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerVersion {
    pub id: [u8; 32],
    pub proto: u32,
}

/// How long a peer may go announcement-less after its first `Presence` before
/// it is deemed pre-versioning (v0). Long enough that a reordered
/// Version/Presence pair can't false-flag; short enough to surface promptly.
pub const VERSION_GRACE_MS: u64 = 10_000;

/// Tracks peers' announced protocol versions and flags mismatches — shared by
/// the native and browser mesh drivers so the detection logic can't drift.
/// Pure state, no I/O or clock: callers pass a millisecond `now` and surface
/// what this returns (stderr line, browser event). Detection:
///   * a [`MeshMsg::Version`] announcing `proto != PROTOCOL_VERSION` flags
///     immediately;
///   * version-aware peers announce right BEFORE every `Presence`, so a peer
///     whose `Presence` arrives with no announcement on record is suspect —
///     flagged v0 on a SECOND bare presence (one gap tolerates gossip
///     reordering), or when [`VERSION_GRACE_MS`] passes without an
///     announcement (a quiet two-peer mesh may only ever see one presence) —
///     the driver calls [`tick`](Self::tick) periodically for that.
///
/// Each peer is flagged at most once.
#[derive(Default)]
pub struct VersionMonitor {
    /// Announced versions, per peer.
    versions: HashMap<[u8; 32], u32>,
    /// Peers seen via `Presence` only: (first-seen ms, presence count).
    presence_only: HashMap<[u8; 32], (u64, u8)>,
    /// Peers already reported — flag once.
    flagged: HashSet<[u8; 32]>,
}

impl VersionMonitor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record an announcement. Returns the peer the FIRST time it proves
    /// mismatched, for the driver to surface.
    pub fn on_version(&mut self, id: [u8; 32], proto: u32) -> Option<PeerVersion> {
        self.presence_only.remove(&id);
        self.versions.insert(id, proto);
        (proto != PROTOCOL_VERSION && self.flagged.insert(id)).then_some(PeerVersion { id, proto })
    }

    /// Record a `Presence` from `id` at `now` (ms). Returns the peer the first
    /// time it is deemed pre-versioning (v0).
    pub fn on_presence(&mut self, id: [u8; 32], now: u64) -> Option<PeerVersion> {
        if self.versions.contains_key(&id) {
            return None;
        }
        let (first, strikes) = self.presence_only.entry(id).or_insert((now, 0));
        *strikes = strikes.saturating_add(1);
        let overdue = now.saturating_sub(*first) >= VERSION_GRACE_MS;
        ((*strikes >= 2 || overdue) && self.flagged.insert(id))
            .then_some(PeerVersion { id, proto: 0 })
    }

    /// Flag every announcement-less peer whose grace expired by `now` (ms).
    /// Drivers call this on a periodic tick so a quiet mesh still surfaces a
    /// pre-versioning peer.
    pub fn tick(&mut self, now: u64) -> Vec<PeerVersion> {
        let overdue: Vec<[u8; 32]> = self
            .presence_only
            .iter()
            .filter(|(id, (first, _))| {
                now.saturating_sub(*first) >= VERSION_GRACE_MS && !self.flagged.contains(*id)
            })
            .map(|(id, _)| *id)
            .collect();
        overdue
            .into_iter()
            .filter(|id| self.flagged.insert(*id))
            .map(|id| PeerVersion { id, proto: 0 })
            .collect()
    }

    /// Every peer with a known-or-deduced version (announced, or flagged v0).
    /// Sorted by id for stable output.
    pub fn peers(&self) -> Vec<PeerVersion> {
        let mut v: Vec<PeerVersion> = self
            .versions
            .iter()
            .map(|(id, proto)| PeerVersion { id: *id, proto: *proto })
            .chain(
                self.flagged
                    .iter()
                    .filter(|id| !self.versions.contains_key(*id))
                    .map(|id| PeerVersion { id: *id, proto: 0 }),
            )
            .collect();
        v.sort_by_key(|p| p.id);
        v
    }

    /// The subset of [`peers`](Self::peers) whose version differs from ours.
    pub fn mismatched(&self) -> Vec<PeerVersion> {
        self.peers().into_iter().filter(|p| p.proto != PROTOCOL_VERSION).collect()
    }
}

/// While awaiting a resync, re-ask only after this many further failed merges:
/// the first failure is usually just the tail of the gapped-delta stream that
/// triggered the request; a second means the full state itself didn't land.
const RESYNC_FAILURES_PER_RETRY: u8 = 2;
/// Total full-resync requests per path (1 initial + 2 retries) before parking.
const MAX_RESYNC_REQUESTS: u8 = 3;

/// Progress of one path's full-resync recovery (see [`Syncer::resync`]).
#[derive(Clone, Copy)]
struct ResyncState {
    /// Resync requests sent so far for this path.
    requests: u8,
    /// Failed merges since the most recent request.
    failures: u8,
}

struct DraftResync {
    pending: Option<ResyncState>,
    parked: bool,
}

/// Most fingerprints a tree tombstone keeps in `seen` (oldest dropped).
pub const TREE_SEEN_CAP: usize = 16;
/// Most deletion ids a tree tombstone stands for (oldest dropped).
pub const TREE_DELETION_IDS_CAP: usize = 8;
/// Most overruled deletion ids a re-created path remembers (oldest dropped).
pub const TREE_SUPERSEDED_CAP: usize = 64;
/// Most `(agent, seq)` tips a tree tombstone's `vv` keeps (oldest dropped).
pub const TREE_VV_CAP: usize = 256;
/// Most earlier-round text tombstones a path remembers (`Syncer::past`; oldest dropped).
pub const TREE_PAST_CAP: usize = 4;

/// A 16-byte key for a list of deletion ids (dedupes answers to re-asserted `Delete`s).
fn hash16_of(ids: &[u64]) -> [u8; 16] {
    let mut h = blake3::Hasher::new();
    for id in ids {
        h.update(&id.to_le_bytes());
    }
    h.finalize().as_bytes()[..16].try_into().expect("16 bytes")
}

/// blake3 of a file's bytes — what `Delete::seen` / `DurablePath::disk` hold.
pub fn fingerprint(bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bytes).as_bytes()
}

/// Deterministic deletion id (two peers deleting the same content with the same history mint the
/// same id). Body = src/sync/workspace.rs::deletion_id with domain b"riftpipe/tree-delete/v1\0" and
/// `fp` in place of `seen.last()`.
pub fn tree_deletion_id(path: &str, fp: &[u8; 32], superseded: &[u64]) -> u64 {
    let mut h = blake3::Hasher::new();
    h.update(b"riftpipe/tree-delete/v1\0");
    h.update(path.as_bytes());
    h.update(&[0]);
    h.update(fp);
    let mut sup = superseded.to_vec();
    sup.sort_unstable();
    sup.dedup();
    for id in sup {
        h.update(&id.to_le_bytes());
    }
    u64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().expect("8 bytes"))
}

/// A path a tree delete may name: non-empty, relative, no empty or dot-leading component (so no
/// `..`, no hidden/sync-state dirs like `.riftpipe-sync`).
pub(crate) fn deletable_path(p: &str) -> bool {
    !p.is_empty() && p.split('/').all(|c| !c.is_empty() && !c.starts_with('.'))
}

/// A frame's approximate encoded size (budgeting only).
fn wal_frame_bytes(f: &crate::file_types::wal::Frame) -> usize {
    f.writer.len() + f.payload.len() + f.deps.iter().map(|(w, _)| w.len() + 6).sum::<usize>() + 12
}

/// `frames` of `path` as `WalFrames` batches of at most `WAL_BATCH_FRAMES` frames and about
/// `WAL_BATCH_BYTES` (none if empty).
fn wal_batches(path: &str, frames: Vec<&crate::file_types::wal::Frame>) -> Vec<SyncMsg> {
    let mut out = Vec::new();
    let mut batch: Vec<crate::file_types::wal::Frame> = Vec::new();
    let mut bytes = 0;
    for f in frames {
        let n = wal_frame_bytes(f);
        if !batch.is_empty() && (batch.len() == WAL_BATCH_FRAMES || bytes + n > WAL_BATCH_BYTES) {
            out.push(SyncMsg::WalFrames { path: path.to_string(), frames: std::mem::take(&mut batch) });
            bytes = 0;
        }
        bytes += n;
        batch.push(f.clone());
    }
    if !batch.is_empty() {
        out.push(SyncMsg::WalFrames { path: path.to_string(), frames: batch });
    }
    out
}

/// The lowest-seq-first prefix of `frames` that fits `budget` (approximate bytes), which it
/// spends; always at least one frame while any budget is left.
fn wal_capped<'a>(mut frames: Vec<&'a crate::file_types::wal::Frame>, budget: &mut usize) -> Vec<&'a crate::file_types::wal::Frame> {
    frames.sort_by(|a, b| (a.seq, &a.writer).cmp(&(b.seq, &b.writer)));
    let mut out = Vec::new();
    for f in frames {
        let n = wal_frame_bytes(f);
        if *budget == 0 || (n > *budget && !out.is_empty()) {
            break;
        }
        *budget = budget.saturating_sub(n);
        out.push(f);
    }
    out
}

/// What a peer whose `Hello` entry for a log is `vv` lacks: every frame past its contiguous
/// watermarks, plus our frames of each equivocated writer prefix ([`wal_equivocated`]).
fn wal_reply<'a>(r: &'a crate::file_types::wal::Replica, vv: &Vv) -> Vec<&'a crate::file_types::wal::Frame> {
    let mut out = r.missing_for(&wal_wm(vv));
    for (w, upto) in wal_equivocated(r, vv) {
        out.extend((0..=upto).filter_map(|s| r.get(&(w.clone(), s))));
    }
    out.sort_by_key(|a| a.id());
    out.dedup_by(|a, b| a.id() == b.id());
    out
}

/// A text/LWW/delete message naming a `.wal` path — ignored (e.g. a v6 peer's LWW copy).
fn names_wal_path(msg: &SyncMsg) -> bool {
    match msg {
        SyncMsg::TextDelta { path, .. }
        | SyncMsg::Resync { path }
        | SyncMsg::Lww { path, .. }
        | SyncMsg::Delete { path, .. }
        | SyncMsg::Restore { path, .. } => is_wal_path(path),
        _ => false,
    }
}

/// In a `.wal` path's `Hello.versions` entry, `("#<writer>", h)` carries the writer's
/// [`crate::file_types::wal::Replica::prefix_hash`] up to its watermark — `#` can't start a writer id.
const WAL_DIGEST_HASH: char = '#';

/// A `.wal` path's `Hello.versions` entry read back as per-writer watermarks.
fn wal_wm(vv: &Vv) -> BTreeMap<String, u64> {
    vv.iter().filter(|(w, _)| !w.starts_with(WAL_DIGEST_HASH)).map(|(w, s)| (w.clone(), *s as u64)).collect()
}

/// A `.wal` path's `Hello.versions` entry read back as per-writer prefix hashes.
fn wal_hashes(vv: &Vv) -> BTreeMap<String, u32> {
    vv.iter()
        .filter_map(|(w, h)| w.strip_prefix(WAL_DIGEST_HASH).map(|w| (w.to_string(), *h as u32)))
        .collect()
}

/// The writers whose frames `0..=their watermark` we hold but whose prefix hash differs from
/// theirs — an equivocation one side must repair (both re-send that prefix; the smaller
/// encoding wins on receipt).
fn wal_equivocated(r: &crate::file_types::wal::Replica, vv: &Vv) -> Vec<(String, u64)> {
    let hashes = wal_hashes(vv);
    wal_wm(vv)
        .into_iter()
        .filter(|(w, s)| {
            hashes.get(w).is_some_and(|h| r.prefix_hash(w, *s).is_some_and(|ours| ours != *h))
        })
        .collect()
}

/// Push `item` unless present; drop oldest beyond `cap`. True if it was added.
fn push_absent<T: PartialEq>(list: &mut Vec<T>, item: T, cap: usize) -> bool {
    if list.contains(&item) {
        return false;
    }
    list.push(item);
    while list.len() > cap {
        list.remove(0);
    }
    true
}

/// Add tips of `from` not already in `into` (exact pair); drop oldest beyond TREE_VV_CAP. True if changed.
fn union_tips(into: &mut Vv, from: &[(String, usize)]) -> bool {
    let mut changed = false;
    for tip in from {
        changed |= push_absent(into, tip.clone(), TREE_VV_CAP);
    }
    changed
}

/// A tree tombstone: what a peer needs to judge delete-vs-concurrent-edit (see `SyncMsg::Delete`).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TreeTombstone {
    pub ids: Vec<u64>,
    pub seen: Vec<[u8; 32]>,
    pub origin: Origin,
    pub vv: Vv,
    pub version: u64,
    /// Deletion ids the deleted file had itself overruled (local-only, never sent).
    pub prior: Vec<u64>,
}

/// Whether a deleter whose doc reached frontier `vv` had seen every op of `doc` (same doc, the
/// caller checks the origin): `doc.ops_since(vv)` is none, OR each tip `(agent, seq)` of `doc` has
/// some `(agent, s ≥ seq)` in `vv`. The per-agent half is what judges a doc that is BEHIND tips
/// `vv` names but `doc` lacks — `ops_since` drops unknown tips, so to it a lagging copy looks
/// ahead. Sound because one agent's ops form a causal chain: holding `(agent, s)` means holding
/// all of that agent's earlier ops and their history.
fn seen_by(doc: &EgWalkerText, vv: &Vv) -> bool {
    doc.ops_since(vv).is_none()
        || doc.version_vector().iter().all(|(a, seq)| vv.iter().any(|(b, s)| a == b && s >= seq))
}

/// `t` as the `Delete` for `path`.
fn delete_msg(path: &str, t: &TreeTombstone) -> SyncMsg {
    SyncMsg::Delete {
        path: path.to_string(),
        ids: t.ids.clone(),
        seen: t.seen.clone(),
        origin: t.origin.clone(),
        vv: t.vv.clone(),
        version: t.version,
    }
}

/// An earlier-round text tombstone a re-created path remembers (`Syncer::past`), with the deleted
/// doc's oplog (empty if this peer never held it) so an OLDER copy of it is recognized too.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct PastTomb {
    pub tomb: TreeTombstone,
    pub ops: Vec<u8>,
}

/// A deleted path's state: its tombstone plus, for text, the deleted doc (so a stale copy of the
/// same doc is recognized as already-seen, and genuinely new ops revive it with full history) and,
/// for an image, the deleted tile image (so a stale copy dominated by it only re-asserts).
struct Tomb {
    t: TreeTombstone,
    doc: Option<EgWalkerText>,
    img: Option<TileImage>,
    /// Image patches received for the tombstoned path that may revive it, accumulated until
    /// they form a complete image (a chunked full state arrives as several patches) or prove
    /// stale. Local-only, never persisted.
    pending: Option<TileImage>,
    /// Hello rounds `pending` has waited without proving stale or completing; dropped past
    /// [`TOMB_PENDING_ROUNDS`] (an incomplete holder never completes it, and it costs memory).
    pending_rounds: u8,
}

/// Hello rounds a tombstone keeps an incomplete set of image patches before dropping it.
const TOMB_PENDING_ROUNDS: u8 = 3;

/// A file-level effect of [`Syncer::receive`] for the driver to apply on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Write { path: String, bytes: Vec<u8> },
    Remove { path: String },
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
    agent: String,
    docs: HashMap<String, EgWalkerText>,
    /// Our best knowledge of what the peer already has, per text path — so we send
    /// only deltas. Advanced optimistically on send and from the peer's reported vv.
    peer_vv: HashMap<String, Vv>,
    /// Paths mid-resync: we've asked the peer for a full resync and count failed
    /// merges since, so a stream of un-appliable deltas can't storm — and a full
    /// state that itself fails to merge (corrupt transport) gets a bounded number
    /// of re-requests instead of looping forever. Cleared on the first success.
    resync: HashMap<String, ResyncState>,
    /// Paths that exhausted the resync retry budget — parked (quiet) until some
    /// merge for them succeeds. Core does no I/O, so the breadcrumb is exposed
    /// via [`Syncer::parked_paths`] for an I/O-owning driver to report.
    parked: HashSet<String>,
    /// Per structural path: the LWW `(version, bytes)` — bytes cached so a new mesh
    /// neighbor can be caught up with them (`full_state`).
    lww: HashMap<String, (u64, Vec<u8>)>,
    /// Bumped whenever held state actually changes — drivers feed it to
    /// `AntiEntropy::poll`.
    generation: u64,
    /// Per re-created path: the deletion ids it overrules (a `Delete` naming any is answered with
    /// `Restore` + full state instead of being applied).
    superseded: HashMap<String, Vec<u64>>,
    /// Per deleted path: its tombstone (and, for text, the deleted doc).
    tombs: HashMap<String, Tomb>,
    /// Local re-creations so far — each re-created text doc is authored under
    /// `"{agent}~{rebirths}"` so its op ids can't collide with the deleted doc's.
    rebirths: u64,
    /// Per path: the TEXT tombstones it was re-created after, newest last (capped). The latest
    /// tombstone describes the latest doc only, so a peer that was away since an EARLIER round and
    /// still holds that round's (different) doc can't be judged by it; a copy one of these covers
    /// is answered with that round's own `Delete`, which the holder can judge. Kept across later
    /// deletes and re-creations.
    past: HashMap<String, Vec<PastTomb>>,
    /// Per `.wal` path: its frames.
    wals: HashMap<String, crate::file_types::wal::Replica>,
    /// A view-only peer (it can't send its own docs) always adopts the remote doc on an
    /// origin conflict, so a doc it seeded locally can't win here and never reach anyone.
    defer_conflicts: bool,
    /// Per image path ([`is_image_path`]): its tile image, synced on the strategy channel.
    images: HashMap<String, TileImage>,
    /// Image adverts already answered — `(path, digest of what was advertised)` — so the many
    /// identical answers a swarm-wide `Hello` draws (one per holder) cost one reply here, not
    /// one each. Cleared on every received `Hello` and on every image change.
    image_answered: HashSet<(String, [u8; 16])>,
    /// Per record path ([`is_record_path`]): its per-field LWW state.
    records: HashMap<String, Fields>,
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
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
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

    fn doc(&mut self, path: &str) -> &mut EgWalkerText {
        let agent = &self.agent;
        self.docs
            .entry(path.to_string())
            .or_insert_with(|| EgWalkerText::new(agent))
    }

    /// Merge an incoming vv into our record of what the peer has (per-agent max, so
    /// an out-of-order or stale report never regresses what we know they hold).
    fn advance_peer_vv(&mut self, path: &str, incoming: &Vv) {
        let slot = self.peer_vv.entry(path.to_string()).or_default();
        for (agent, seq) in incoming {
            match slot.iter_mut().find(|(a, _)| a == agent) {
                Some(e) => e.1 = e.1.max(*seq),
                None => slot.push((agent.clone(), *seq)),
            }
        }
    }

    /// Messages to send on connect: advertise our text version vectors AND our
    /// LWW versions so the peer replies with what we're missing. Always send
    /// (even empty) so a fresh peer solicits the other's files.
    pub fn hello(&self) -> SyncMsg {
        let mut versions: Vec<(String, Vv)> = self
            .docs
            .iter()
            .map(|(path, doc)| (path.clone(), doc.version_vector()))
            .collect();
        for (path, r) in &self.wals {
            let wm = r.watermarks();
            if !wm.is_empty() {
                let mut entry: Vv = Vec::with_capacity(wm.len() * 2);
                for (w, s) in wm {
                    let h = r.prefix_hash(&w, s).unwrap_or_default();
                    entry.push((format!("{WAL_DIGEST_HASH}{w}"), h as usize));
                    entry.push((w, s as usize));
                }
                versions.push((path.clone(), entry));
            }
        }
        let mut lww_versions: Vec<(String, u64)> =
            self.lww.iter().map(|(path, (v, _))| (path.clone(), *v)).collect();
        lww_versions.extend(self.records.iter().map(|(p, r)| (p.clone(), record::digest(r))));
        SyncMsg::Hello { versions, lww_versions }
    }

    /// Turn origin-conflict deferral on/off (drivers set it to "this device is view-only").
    pub fn set_defer_conflicts(&mut self, on: bool) {
        self.defer_conflicts = on;
    }

    /// How `msg` (expected to be a `Hello`) compares to our own state —
    /// `None` unless `msg` is a `Hello`. A tombstoned path they still hold counts as `we_ahead`
    /// (we answer with its `Delete`), plus `they_ahead` if their copy may hold ops or a version
    /// past the delete.
    pub fn compare_hello(&self, msg: &SyncMsg) -> Option<HelloCmp> {
        self.compare_hello_excluding(msg, |_| false)
    }

    /// [`Self::compare_hello`] with every path `excluded` names left out on both sides, as if
    /// neither peer held it (a path held back from sync is neither ahead nor behind).
    pub fn compare_hello_excluding(&self, msg: &SyncMsg, excluded: impl Fn(&str) -> bool) -> Option<HelloCmp> {
        let SyncMsg::Hello { versions, lww_versions } = msg else { return None };
        let mut cmp = HelloCmp::default();
        let their: HashMap<String, Vv> = versions.iter().cloned().collect();

        // Text, their side.
        for (path, vv) in &their {
            if is_wal_path(path) || excluded(path) {
                continue;
            }
            if self.parked.contains(path) {
                continue;
            }
            if let Some(tomb) = self.tombs.get(path) {
                cmp.we_ahead = true;
                let known = tomb.doc.as_ref().is_some_and(|d| {
                    d.origin().is_some() && vv.iter().all(|(a, s)| d.knows(a, *s))
                });
                if !vv.is_empty() && !known {
                    cmp.they_ahead = true;
                }
                continue;
            }
            match self.docs.get(path) {
                None => {
                    if !vv.is_empty() {
                        cmp.they_ahead = true;
                    }
                }
                Some(doc) => {
                    if vv.iter().any(|(a, s)| !doc.knows(a, *s)) {
                        cmp.they_ahead = true;
                    }
                }
            }
        }
        // Text, our side.
        for (path, doc) in self.docs.iter().filter(|(p, _)| !excluded(p)) {
            let their_vv = their.get(path).cloned().unwrap_or_default();
            if doc.has_ops_since(&their_vv) {
                cmp.we_ahead = true;
            }
        }
        // LWW, their side.
        let their_lww: HashMap<String, u64> = lww_versions.iter().cloned().collect();
        for (path, v) in their_lww.iter().filter(|(p, _)| !excluded(p)) {
            // A `.wal` path's watermarks ride `versions`, never `lww_versions`; a v6 peer's
            // `.png` rides `Lww`, which v7 ignores: neither is "they_ahead".
            if is_wal_path(path) || is_image_path(path) {
                continue;
            }
            // A record path's entry is a digest: any mismatch means both sides exchange full
            // records (a join, so one round each way equalizes them).
            if is_record_path(path) {
                if self.tombs.contains_key(path) {
                    cmp.we_ahead = true;
                    cmp.they_ahead = true;
                    continue;
                }
                match self.records.get(path) {
                    None => cmp.they_ahead = true,
                    Some(r) if record::digest(r) != *v => {
                        cmp.we_ahead = true;
                        cmp.they_ahead = true;
                    }
                    Some(_) => {}
                }
                continue;
            }
            if let Some(tomb) = self.tombs.get(path) {
                cmp.we_ahead = true;
                cmp.they_ahead |= *v > tomb.t.version;
                continue;
            }
            if self.lww.get(path).is_none_or(|(mine, _)| v > mine) {
                cmp.they_ahead = true;
            }
        }
        // LWW, our side.
        for (path, (mine, _)) in self.lww.iter().filter(|(p, _)| !excluded(p)) {
            if their_lww.get(path).is_none_or(|t| mine > t) {
                cmp.we_ahead = true;
            }
        }
        // Records, our side.
        for (path, r) in self.records.iter().filter(|(p, _)| !excluded(p)) {
            if their_lww.get(path) != Some(&record::digest(r)) {
                cmp.we_ahead = true;
            }
        }
        // WAL, both sides: per-writer contiguous watermarks, plus a prefix hash per writer so
        // an equivocation (same ids, different frames) is not mistaken for agreement.
        for (path, vv) in their.iter().filter(|(p, _)| is_wal_path(p) && !excluded(p)) {
            let theirs = wal_wm(vv);
            let ours = self.wals.get(path).map(|r| r.watermarks()).unwrap_or_default();
            if theirs.iter().any(|(w, s)| ours.get(w).is_none_or(|o| s > o)) {
                cmp.they_ahead = true;
            }
            if self.wals.get(path).is_some_and(|r| !wal_equivocated(r, vv).is_empty()) {
                cmp.they_ahead = true;
                cmp.we_ahead = true;
            }
        }
        for (path, r) in self.wals.iter().filter(|(p, _)| !excluded(p)) {
            let theirs = their.get(path).map(wal_wm).unwrap_or_default();
            if r.watermarks().iter().any(|(w, s)| theirs.get(w).is_none_or(|t| s > t)) {
                cmp.we_ahead = true;
            }
        }
        Some(cmp)
    }

    /// The cached LWW entries a peer with inventory `their` (path → version)
    /// needs: every entry it lacks or holds an older version of, sorted by path. LWW-safe by
    /// construction — the receiver's `apply(Lww)` still drops anything that
    /// doesn't beat its local version, so a newer local file is never regressed.
    /// Then every record whose digest differs from theirs (or that they lack), sorted by path, as
    /// a full `Record` — the receiver joins it, so it never regresses a field either.
    fn lww_updates_for(&self, their: &HashMap<String, u64>) -> Vec<SyncMsg> {
        let mut lww_paths: Vec<&String> = self
            .lww
            .iter()
            .filter(|(path, (version, _))| their.get(*path).is_none_or(|tv| *version > *tv))
            .map(|(path, _)| path)
            .collect();
        lww_paths.sort();
        let mut record_paths: Vec<&String> = self
            .records
            .iter()
            .filter(|(p, r)| their.get(*p) != Some(&record::digest(r)))
            .map(|(p, _)| p)
            .collect();
        record_paths.sort();
        lww_paths
            .into_iter()
            .map(|path| {
                let (version, bytes) = &self.lww[path];
                SyncMsg::Lww { path: path.clone(), version: *version, bytes: bytes.clone() }
            })
            .chain(record_paths.into_iter().map(|p| SyncMsg::Record {
                path: p.clone(),
                fields: record::to_vec(&self.records[p]),
            }))
            .collect()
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

    /// Full self-contained state of every LWW file, record, text doc, WAL, image and tombstone (a
    /// `Delete` per deleted path, last, sorted) — broadcast to a newly-joined neighbor (gossip has
    /// no per-peer delta) so it catches up + merges. Structural/record files precede text deltas so
    /// small metadata isn't queued behind slow durable text commits on a loaded receiver. `.wal`
    /// logs contribute their lowest-seq frames up to `WAL_REPLY_MAX_BYTES`; `Hello` rounds bring
    /// the rest.
    pub fn full_state(&self) -> Vec<SyncMsg> {
        let mut msgs = self.lww_updates_for(&HashMap::new());
        let mut doc_paths: Vec<&String> = self.docs.keys().collect();
        doc_paths.sort();
        msgs.extend(doc_paths.into_iter().filter_map(|path| {
            let doc = &self.docs[path];
            doc.ops_since(&[]).map(|ops| SyncMsg::TextDelta {
                path: path.clone(),
                ops,
                vv: doc.version_vector(),
                origin: doc.origin(),
            })
        }));
        // WAL logs: capped at `WAL_REPLY_MAX_BYTES`, lowest seqs first — `Hello` rounds send
        // the rest.
        let mut wal_paths: Vec<&String> = self.wals.keys().collect();
        wal_paths.sort();
        let mut budget = WAL_REPLY_MAX_BYTES;
        for path in wal_paths {
            msgs.extend(wal_batches(path, wal_capped(self.wals[path].frames(), &mut budget)));
        }
        let mut images: Vec<&String> = self.images.keys().collect();
        images.sort();
        msgs.extend(images.into_iter().flat_map(|path| self.full_msgs(path)));
        let mut deleted: Vec<&String> = self.tombs.keys().collect();
        deleted.sort();
        msgs.extend(deleted.into_iter().map(|path| self.tomb_msg(path)));
        msgs
    }

    /// A peer has nothing newer for us, and the digest comparison didn't skip the board schema.
    pub fn has_caught_up_to(&self, cmp: HelloCmp) -> bool {
        !cmp.they_ahead && !self.parked.contains("board.md")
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
        let entry = self.lww.entry(path.to_string()).or_insert((0, Vec::new()));
        entry.0 = now.max(entry.0 + 1).max(floor);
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
    fn local_record(&mut self, path: &str, bytes: &[u8], now: u64) -> SyncMsg {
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

    /// The durable record for `path` (None if we hold no state for it). Call after
    /// every local change or persisted merge of `path`.
    pub fn durable(&self, path: &str) -> Option<DurablePath> {
        if is_wal_path(path) {
            return None; // the `.wal` file itself is the durable state
        }
        let superseded = self.superseded.get(path).filter(|s| !s.is_empty()).cloned();
        let past = self.past.get(path).cloned().unwrap_or_default();
        if let Some(doc) = self.docs.get(path) {
            let content = doc.content();
            let kind = if superseded.is_some() || !past.is_empty() {
                let superseded = superseded.unwrap_or_default();
                DurableKind::TextReborn { ops: doc.encode_full(), superseded, past }
            } else {
                DurableKind::Text { ops: doc.encode_full() }
            };
            return Some(DurablePath {
                path: path.to_string(),
                kind,
                disk: *blake3::hash(content.as_bytes()).as_bytes(),
            });
        }
        if let Some((version, bytes)) = self.lww.get(path) {
            let kind = match superseded {
                Some(superseded) => DurableKind::LwwReborn { version: *version, superseded },
                None => DurableKind::Lww { version: *version },
            };
            return Some(DurablePath {
                path: path.to_string(),
                kind,
                disk: *blake3::hash(bytes).as_bytes(),
            });
        }
        if let Some(img) = self.images.get(path) {
            return Some(DurablePath {
                path: path.to_string(),
                kind: DurableKind::Image { state: img.encode_state(), superseded: superseded.unwrap_or_default() },
                disk: *blake3::hash(&img.materialize()).as_bytes(),
            });
        }
        if let Some(r) = self.records.get(path) {
            let fields = record::to_vec(r);
            let kind = match superseded {
                Some(superseded) => DurableKind::RecordReborn { fields, superseded },
                None => DurableKind::Record { fields },
            };
            return Some(DurablePath { path: path.to_string(), kind, disk: fingerprint(&record::materialize(r)) });
        }
        if let Some(tomb) = self.tombs.get(path) {
            let ops = match (&tomb.img, &tomb.doc) {
                (Some(img), _) => img.encode_state(),
                (None, Some(d)) => d.encode_full(),
                (None, None) => Vec::new(),
            };
            return Some(DurablePath {
                path: path.to_string(),
                kind: DurableKind::Deleted { tomb: tomb.t.clone(), ops, past },
                disk: [0; 32],
            });
        }
        // Standalone Restore leaves only the overruled IDs and earlier-round history.
        if let Some(superseded) = superseded.filter(|_| is_text_path(path)) {
            return Some(DurablePath {
                path: path.into(),
                kind: DurableKind::TextReborn { ops: Vec::new(), superseded, past },
                disk: [0; 32],
            });
        }
        None
    }

    /// Every path's durable record (`docs`, `lww`, `records`, `images`, `tombs`, and
    /// standalone superseded markers), sorted by path. `.wal` paths return `None` from
    /// [`Self::durable`] and are materialized as files instead.
    pub fn all_durable(&self) -> Vec<DurablePath> {
        let mut paths: BTreeSet<&str> = BTreeSet::new();
        for p in self
            .docs
            .keys()
            .chain(self.wals.keys())
            .chain(self.lww.keys())
            .chain(self.records.keys())
            .chain(self.images.keys())
            .chain(self.tombs.keys())
            .chain(self.superseded.keys())
        {
            paths.insert(p.as_str());
        }
        paths.into_iter().filter_map(|p| self.durable(p)).collect()
    }

    /// Non-text file bytes (`lww`, `wals`, `records`, `images`) needed to restore a
    /// [`Syncer`] via [`Self::restore`] and [`Self::wal_observe`], sorted by path.
    pub fn materialize_files(&self) -> Vec<(String, Vec<u8>)> {
        let mut out: Vec<(String, Vec<u8>)> = Vec::new();
        for (path, (_, bytes)) in &self.lww {
            out.push((path.clone(), bytes.clone()));
        }
        for (path, r) in &self.wals {
            if !r.is_empty() {
                out.push((path.clone(), crate::file_types::wal::encode_lines(&r.frames()).into_bytes()));
            }
        }
        for (path, r) in &self.records {
            out.push((path.clone(), record::materialize(r)));
        }
        for (path, img) in &self.images {
            out.push((path.clone(), img.materialize()));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Canonical, deterministically sorted snapshot of replicated state for `core::head`.
    pub fn head_state_input(&self) -> HeadStateInput {
        let mut docs: Vec<(String, Origin, Vv)> = self
            .docs
            .iter()
            .map(|(path, doc)| {
                let mut vv = doc.version_vector();
                vv.sort();
                (path.clone(), doc.origin(), vv)
            })
            .collect();
        docs.sort_by(|a, b| a.0.cmp(&b.0));

        let mut wals: Vec<(String, Vec<HeadWalEntry>)> = self
            .wals
            .iter()
            .filter_map(|(path, r)| {
                let wm = r.watermarks();
                if wm.is_empty() {
                    return None;
                }
                let entries: Vec<(String, u64, u32)> = wm
                    .into_iter()
                    .map(|(w, s)| {
                        let h = r.prefix_hash(&w, s).unwrap_or_default();
                        (w, s, h)
                    })
                    .collect();
                Some((path.clone(), entries))
            })
            .collect();
        wals.sort_by(|a, b| a.0.cmp(&b.0));

        let mut lww: Vec<(String, u64, [u8; 32])> = self
            .lww
            .iter()
            .map(|(path, (version, bytes))| (path.clone(), *version, *blake3::hash(bytes).as_bytes()))
            .collect();
        lww.sort_by(|a, b| a.0.cmp(&b.0));

        let mut records: Vec<(String, u64)> =
            self.records.iter().map(|(path, r)| (path.clone(), record::digest(r))).collect();
        records.sort_by(|a, b| a.0.cmp(&b.0));

        let mut images: Vec<(String, Vec<u8>)> =
            self.images.iter().map(|(path, img)| (path.clone(), img.sv())).collect();
        images.sort_by(|a, b| a.0.cmp(&b.0));

        let mut tombs: Vec<(String, Vec<u64>, u64)> = self
            .tombs
            .iter()
            .map(|(path, tomb)| {
                let mut ids = tomb.t.ids.clone();
                ids.sort_unstable();
                ids.dedup();
                (path.clone(), ids, tomb.t.version)
            })
            .collect();
        tombs.sort_by(|a, b| a.0.cmp(&b.0));

        HeadStateInput { docs, wals, lww, records, images, tombs }
    }

    /// Install one validated committed text record without diffing tree bytes. Neither an
    /// unreadable record nor a record from an unfinished journal may be installed by the driver.
    pub fn import_committed_text(&mut self, record: &DurablePath) -> Result<(), &'static str> {
        let doc = recovery::record_history(record, &self.agent)?;
        let path = &record.path;
        let committed = self.durable(path);
        if committed.as_ref() == Some(record) {
            return Ok(());
        }
        // An admitted Delete can add IDs/tips to the same active tomb without
        // changing its history. Like remote_delete, don't reset the resync budget.
        if let (
            Some(DurableKind::Deleted { tomb: old, ops: kept, past: earlier }),
            DurableKind::Deleted { tomb, ops, past },
        ) = (committed.as_ref().map(|p| &p.kind), &record.kind)
        {
            if old.prior == tomb.prior
                && old.origin.as_ref().is_none_or(|origin| tomb.origin.as_ref() == Some(origin))
                && kept == ops
                && earlier == past
            {
                self.tombs.get_mut(path).expect("committed tomb").t = tomb.clone();
                self.generation += 1;
                return Ok(());
            }
        }
        // When live text overrules a Delete, only its deletion metadata changes. Importing
        // that update must not restart the retry budget for the same unmergeable deltas.
        let same_live_text = committed.as_ref().is_some_and(|current| {
            current.disk == record.disk
                && matches!((&current.kind, &record.kind),
                    (DurableKind::Text { ops: old } | DurableKind::TextReborn { ops: old, .. },
                     DurableKind::Text { ops: new } | DurableKind::TextReborn { ops: new, .. })
                    if !old.is_empty() && old == new)
        });
        let retry = same_live_text
            .then(|| DraftResync { pending: self.resync.get(path).copied(), parked: self.parked.contains(path) });
        self.drop_live(path);
        if let Some(DraftResync { pending, parked }) = retry {
            if let Some(pending) = pending {
                self.resync.insert(path.clone(), pending);
            }
            if parked {
                self.parked.insert(path.clone());
            }
        }
        self.records.remove(path);
        self.tombs.remove(path);
        self.superseded.remove(path);
        self.past.remove(path);
        match &record.kind {
            DurableKind::Text { .. } => {
                self.install_text_live(path, doc.expect("checked text history"), Vec::new(), Vec::new())
            }
            DurableKind::TextReborn { superseded, past, .. } => {
                self.install_text_reborn(path, doc, superseded.clone(), past.clone());
            }
            DurableKind::Deleted { tomb, past, .. } => self.install_text_tomb(path, tomb.clone(), doc, past.clone()),
            _ => unreachable!("checked text record kind"),
        }
        self.generation += 1;
        Ok(())
    }

    fn install_text_live(&mut self, path: &str, doc: EgWalkerText, superseded: Vec<u64>, past: Vec<PastTomb>) {
        self.install_text_reborn(path, Some(doc), superseded, past);
    }

    fn install_text_reborn(
        &mut self, path: &str, doc: Option<EgWalkerText>, superseded: Vec<u64>, past: Vec<PastTomb>,
    ) {
        if !superseded.is_empty() {
            self.superseded.insert(path.into(), superseded);
        }
        if !past.is_empty() {
            self.past.insert(path.into(), past);
        }
        if let Some(doc) = doc {
            self.docs.insert(path.into(), doc);
        }
    }

    fn install_text_tomb(&mut self, path: &str, tomb: TreeTombstone, doc: Option<EgWalkerText>, past: Vec<PastTomb>) {
        if !past.is_empty() {
            self.past.insert(path.into(), past);
        }
        self.bury(path, tomb, doc);
    }

    /// The record's projected base, not an observation of the file. Only use it once checked
    /// storage establishes that this record is what was installed; inspect the disk separately.
    pub fn committed_text_base(&self, path: &str) -> VisibleBase {
        match self.docs.get(path).and_then(recovery::portable_origin) {
            Some(origin) => {
                let d = &self.docs[path];
                VisibleBase::Present { origin, frontier: d.portable_frontier(&d.version()) }
            }
            None => VisibleBase::Missing,
        }
    }

    /// Materialize and frame a current path afresh. A native WAL retry must use its existing
    /// read/observe/merge writer before using any resulting frames; nothing here queues bytes.
    pub fn current_path_write(&self, path: &str) -> Applied {
        let bytes = if self.tombs.contains_key(path) {
            None
        } else if let Some(doc) = self.docs.get(path) {
            Some(doc.content().into_bytes())
        } else if let Some(row) = self.records.get(path) {
            Some(record::materialize(row))
        } else if let Some(img) = self.images.get(path) {
            Some(img.materialize())
        } else if let Some((_, bytes)) = self.lww.get(path) {
            Some(bytes.clone())
        } else if let Some(text) = self.wal_text(path) {
            Some(text.into_bytes())
        } else {
            return Applied::default();
        };
        let change = Some(match bytes {
            Some(bytes) => Change::Write { path: path.into(), bytes },
            None => Change::Remove { path: path.into() },
        });
        Applied { change, replies: self.current_path_reply(path), save: (!is_wal_path(path)).then(|| path.into()) }
    }

    /// Fresh full path state, including a Restore before a recreated doc's full state.
    /// In the recovery drivers this also answers Resync, including a dropped Restore.
    pub fn current_path_reply(&self, path: &str) -> Vec<SyncMsg> {
        if self.tombs.contains_key(path) {
            return vec![self.tomb_msg(path)];
        }
        if let Some(wal) = self.wals.get(path) {
            let mut budget = WAL_REPLY_MAX_BYTES;
            return wal_batches(path, wal_capped(wal.frames(), &mut budget));
        }
        let mut full = self.full_msgs(path);
        if !full.is_empty() {
            if let Some(ids) = self.superseded.get(path).filter(|ids| !ids.is_empty()) {
                full.insert(0, SyncMsg::Restore { path: path.into(), ids: ids.clone() });
            }
        }
        full
    }

    /// Restore `rec` given the file's current bytes (`None` if it is gone — an offline delete).
    /// Call BEFORE any apply/local_* for that path (drivers restore before the session starts).
    /// New local ops are authored under THIS syncer's agent; the record's ops (and so the origin)
    /// are kept as history. `peer_vv` is untouched. A missing file for a live record tombstones it
    /// (the id matches what a live `local_delete` would have produced); a `Deleted` record is never
    /// resurrected by a restore — only a file reappearing next to it counts as a re-creation.
    pub fn restore(&mut self, rec: DurablePath, file: Option<&[u8]>, now: u64) -> Restored {
        if is_wal_path(&rec.path) {
            return Restored::Unusable; // `.wal` files carry their own state: drop old-era records
        }
        if !deletable_path(&rec.path)
            || self.docs.contains_key(&rec.path)
            || self.lww.contains_key(&rec.path)
            || self.images.contains_key(&rec.path)
            || self.records.contains_key(&rec.path)
            || self.tombs.contains_key(&rec.path)
        {
            return Restored::Unusable;
        }
        if matches!(&rec.kind, DurableKind::TextReborn { ops, .. } if ops.is_empty()) {
            if self.import_committed_text(&rec).is_err() {
                return Restored::Unusable;
            }
            // Missing is the committed projection, not an offline deletion. If a local file
            // was created since, retain the overruled IDs as it starts an ordinary text doc.
            return file.filter(|bytes| !bytes.is_empty())
                .and_then(|bytes| self.local_text(&rec.path, &String::from_utf8_lossy(bytes)))
                .map_or(Restored::Clean, Restored::Changed);
        }
        match rec.kind {
            DurableKind::Text { ops } => self.restore_text(rec.path, ops, Vec::new(), Vec::new(), rec.disk, file),
            DurableKind::TextReborn { ops, superseded, past } => {
                self.restore_text(rec.path, ops, superseded, past, rec.disk, file)
            }
            DurableKind::Lww { version } => self.restore_lww(rec.path, version, Vec::new(), rec.disk, file, now),
            DurableKind::LwwReborn { version, superseded } => {
                self.restore_lww(rec.path, version, superseded, rec.disk, file, now)
            }
            DurableKind::Image { state, superseded } => self.restore_image(rec.path, state, superseded, rec.disk, file),
            DurableKind::Record { fields } => self.restore_record(rec.path, fields, Vec::new(), rec.disk, file, now),
            DurableKind::RecordReborn { fields, superseded } => {
                self.restore_record(rec.path, fields, superseded, rec.disk, file, now)
            }
            DurableKind::Deleted { tomb, ops, past } => {
                if is_image_path(&rec.path) {
                    if !past.is_empty() { self.past.insert(rec.path.clone(), past); }
                    let img = if ops.is_empty() { None } else { TileImage::decode_state(&ops) };
                    self.bury_image(&rec.path, tomb, img);
                } else {
                    let doc = if ops.is_empty() {
                        None
                    } else {
                        let mut d = EgWalkerText::new(&self.agent);
                        (d.merge(&ops) && d.origin().is_some()).then_some(d)
                    };
                    self.install_text_tomb(&rec.path, tomb, doc, past);
                }
                let Some(file) = file else {
                    self.generation += 1;
                    return Restored::Clean;
                };
                let msg = if is_text_path(&rec.path) {
                    self.local_text(&rec.path, &String::from_utf8_lossy(file))
                } else if is_image_path(&rec.path) {
                    self.local_image(&rec.path, file)
                } else {
                    Some(self.local_lww(&rec.path, file.to_vec(), now))
                };
                match msg {
                    Some(m) => Restored::Changed(m),
                    None => Restored::Clean,
                }
            }
        }
    }

    /// A restored `Text`/`TextReborn` record: rebuild the document from `ops`, then reconcile it
    /// with `file`. No file means the path was deleted while we were down: the document is
    /// installed and immediately tombstoned, as a live `local_delete` would.
    fn restore_text(
        &mut self,
        path: String,
        ops: Vec<u8>,
        superseded: Vec<u64>,
        past: Vec<PastTomb>,
        disk: [u8; 32],
        file: Option<&[u8]>,
    ) -> Restored {
        if !is_text_path(&path) {
            return Restored::Unusable;
        }
        let mut doc = EgWalkerText::new(&self.agent);
        if !doc.merge(&ops) || doc.origin().is_none() {
            return Restored::Unusable;
        }
        self.install_text_live(&path, doc, superseded, past);
        let Some(file) = file else {
            return match self.local_delete(&path) {
                Some(m) => Restored::Deleted(m),
                None => Restored::Unusable,
            };
        };
        if *blake3::hash(file).as_bytes() == disk {
            self.generation += 1;
            return Restored::Clean;
        }
        match self.local_text(&path, &String::from_utf8_lossy(file)) {
            Some(m) => Restored::Changed(m),
            None => Restored::Clean,
        }
    }

    /// A restored `Lww`/`LwwReborn` record: reconcile the cached version with `file`. No file means
    /// the path was deleted while we were down: bury a tombstone directly (there's no live entry to
    /// route through `local_delete`), with the same id a live delete would have produced.
    fn restore_lww(
        &mut self,
        path: String,
        version: u64,
        superseded: Vec<u64>,
        disk: [u8; 32],
        file: Option<&[u8]>,
        now: u64,
    ) -> Restored {
        // An image path's v6 `Lww` record is dropped (the file is treated as new); a record path's
        // `Lww` record isn't a row's state.
        if is_text_path(&path) || is_image_path(&path) || is_record_path(&path) {
            return Restored::Unusable;
        }
        let Some(file) = file else {
            let ids = vec![tree_deletion_id(&path, &disk, &superseded)];
            let t = TreeTombstone { ids, seen: vec![disk], origin: None, vv: Vec::new(), version, prior: superseded };
            self.bury(&path, t, None);
            self.generation += 1;
            return Restored::Deleted(self.tomb_msg(&path));
        };
        if !superseded.is_empty() {
            self.superseded.insert(path.clone(), superseded);
        }
        if *blake3::hash(file).as_bytes() == disk {
            self.lww.insert(path, (version, file.to_vec()));
            self.generation += 1;
            return Restored::Clean;
        }
        self.lww.insert(path.clone(), (version, Vec::new()));
        Restored::Changed(self.local_lww(&path, file.to_vec(), now))
    }

    /// A restored `Image` record: rebuild the tile image from `state`, then reconcile it with
    /// `file`. No file means the path was deleted while we were down (tombstoned as a live
    /// `local_delete` would). A file whose pixels match (even if its bytes don't — the record's
    /// `disk` is the canonical re-encode) is `Clean`.
    fn restore_image(
        &mut self,
        path: String,
        state: Vec<u8>,
        superseded: Vec<u64>,
        disk: [u8; 32],
        file: Option<&[u8]>,
    ) -> Restored {
        if !is_image_path(&path) {
            return Restored::Unusable;
        }
        let Some(img) = TileImage::decode_state(&state) else {
            return Restored::Unusable;
        };
        if !superseded.is_empty() {
            self.superseded.insert(path.clone(), superseded);
        }
        let complete = img.is_complete();
        self.images.insert(path.clone(), img);
        let Some(file) = file else {
            if !complete {
                // Never written: its tiles were still arriving (a chunked catch-up). Not an
                // offline delete — keep waiting for the rest.
                self.generation += 1;
                return Restored::Clean;
            }
            return match self.local_delete(&path) {
                Some(m) => Restored::Deleted(m),
                None => Restored::Unusable,
            };
        };
        if *blake3::hash(file).as_bytes() == disk {
            self.generation += 1;
            return Restored::Clean;
        }
        match self.local_image(&path, file) {
            Some(m) => Restored::Changed(m),
            None => {
                self.generation += 1;
                Restored::Clean
            }
        }
    }

    /// A restored `Record`/`RecordReborn` record: rebuild the row's fields, then reconcile them with
    /// `file` — the same values in any formatting are clean; changed values become a local write
    /// (only those fields get new stamps). No file means the row was deleted while we were down:
    /// bury a tombstone with the id a live `local_delete` would have produced.
    fn restore_record(
        &mut self,
        path: String,
        fields: Vec<(String, Field)>,
        superseded: Vec<u64>,
        disk: [u8; 32],
        file: Option<&[u8]>,
        now: u64,
    ) -> Restored {
        if !is_record_path(&path) {
            return Restored::Unusable;
        }
        let mut r = Fields::new();
        record::merge(&mut r, fields);
        let Some(file) = file else {
            let ids = vec![tree_deletion_id(&path, &disk, &superseded)];
            let version = record::max_version(&r);
            let t = TreeTombstone { ids, seen: vec![disk], origin: None, vv: Vec::new(), version, prior: superseded };
            self.bury(&path, t, None);
            self.generation += 1;
            return Restored::Deleted(self.tomb_msg(&path));
        };
        if !superseded.is_empty() {
            self.superseded.insert(path.clone(), superseded);
        }
        if record::parse(file) == record::live(&r) {
            self.records.insert(path, r);
            self.generation += 1;
            return Restored::Clean;
        }
        self.records.insert(path.clone(), r);
        Restored::Changed(self.local_lww(&path, file.to_vec(), now))
    }

    /// The live-state merge (no tombstones involved): returns `(bytes to persist, messages to send
    /// back)`. A `Hello` produces reply deltas; a `TextDelta`/`Lww` produces bytes.
    fn apply_live(&mut self, msg: SyncMsg, blocked: &impl Fn(&str) -> bool) -> (Option<(String, Vec<u8>)>, Vec<SyncMsg>) {
        match msg {
            SyncMsg::Hello { versions, lww_versions } => {
                let their: HashMap<String, Vv> = versions.into_iter().collect();
                for (path, vv) in &their {
                    if !is_wal_path(path) {
                        self.advance_peer_vv(path, vv);
                    }
                }
                // LWW and records first: small structural files ship ahead of text deltas so
                // receivers aren't waiting for rows behind slow durable text commits. One round,
                // no storms — a Hello never provokes another Hello, and applying Lww/Record
                // produces no replies.
                let their_lww: HashMap<String, u64> = lww_versions.into_iter().collect();
                let mut replies = self.lww_updates_for(&their_lww);
                // Reply with what the peer is missing from each of our docs, sorted by path.
                let mut paths: Vec<String> = self.docs.keys().filter(|path| !blocked(path)).cloned().collect();
                paths.sort();
                for path in paths {
                    let their_vv = their.get(&path).cloned().unwrap_or_default();
                    if let Some(ops) = self.docs.get(&path).unwrap().ops_since(&their_vv) {
                        let doc = self.docs.get(&path).unwrap();
                        let vv = doc.version_vector();
                        let origin = doc.origin();
                        self.advance_peer_vv(&path, &vv);
                        replies.push(SyncMsg::TextDelta { path, ops, vv, origin });
                    }
                }
                // WAL: every frame past the peer's contiguous watermarks, plus our copy of
                // any writer prefix whose hash differs from theirs (equivocation repair).
                // Capped at `WAL_REPLY_MAX_BYTES`, lowest seqs first; the next round sends more.
                let mut wal_paths: Vec<&String> = self.wals.keys().collect();
                wal_paths.sort();
                let mut budget = WAL_REPLY_MAX_BYTES;
                for path in wal_paths {
                    let empty = Vv::new();
                    let vv = their.get(path).unwrap_or(&empty);
                    let frames = wal_capped(wal_reply(&self.wals[path], vv), &mut budget);
                    replies.extend(wal_batches(path, frames));
                }
                (None, replies)
            }
            SyncMsg::TextDelta { path, ops, vv, origin } => {
                // A copy of a doc deleted in an earlier round (we re-created the path since):
                // answer with that round's Delete rather than take it in.
                let mine = self.docs.get(&path).and_then(|d| d.origin());
                if self.past.contains_key(&path) && origin.is_some() && mine != origin {
                    let mut fresh = EgWalkerText::new(&self.agent);
                    if fresh.merge(&ops) {
                        if let Some(old) = self.past_delete_covering(&path, &fresh) {
                            return (None, vec![old]);
                        }
                    }
                }
                // Independently-created conflict on a file we already hold: same
                // path, DIFFERENT origin (root op). Don't naively merge — that
                // interleaves two unrelated texts. Resolve deterministically by
                // origin agent id (higher wins; both converge to it). Distinct paths
                // never hit this, so separate documents union; a shared origin (normal
                // concurrent editing) falls through to a clean CRDT merge.
                if let (Some(mine), Some(theirs)) =
                    (self.docs.get(&path).and_then(|d| d.origin()), origin.as_ref())
                {
                    if mine != *theirs {
                        // Ours is itself an earlier round's deleted doc: never let it win.
                        let ours_deleted = self
                            .docs
                            .get(&path)
                            .is_some_and(|d| self.past_delete_covering(&path, d).is_some());
                        if self.defer_conflicts || ours_deleted || mine.0.as_str() < theirs.0.as_str() {
                            // We lose — adopt their version (their ops are a
                            // self-contained full on a fresh conflict).
                            let mut fresh = EgWalkerText::new(&self.agent);
                            if fresh.merge(&ops) {
                                let content = fresh.content().into_bytes();
                                self.docs.insert(path.clone(), fresh);
                                self.generation += 1;
                                self.advance_peer_vv(&path, &vv);
                                return (Some((path, content)), Vec::new());
                            }
                            return (None, vec![SyncMsg::Resync { path }]);
                        }
                        // We win — keep ours, ignore their ops (they adopt ours).
                        self.advance_peer_vv(&path, &vv);
                        return (None, Vec::new());
                    }
                }
                let before = self.docs.get(&path).map(|d| d.version());
                if !self.doc(&path).merge(&ops) {
                    // Missing a causal ancestor (or corrupt bytes). Ask for a full
                    // self-contained resync; suppress repeats while it's pending so
                    // a run of un-appliable deltas can't cause a resync storm. If
                    // the full state itself keeps failing to merge, re-ask a bounded
                    // number of times, then PARK the path (visible via
                    // `parked_paths`) instead of looping forever.
                    if self.merge_failed_should_request(&path) {
                        return (None, vec![SyncMsg::Resync { path }]);
                    }
                    return (None, Vec::new()); // suppressed, or parked: stay quiet
                }
                self.resync.remove(&path);
                self.parked.remove(&path); // any successful merge un-parks
                let after = self.docs.get(&path).map(|d| d.version());
                self.advance_peer_vv(&path, &vv);
                if after == before {
                    // A duplicate delta (common once anti-entropy makes several
                    // neighbours answer the same Hello): no new ops landed, so
                    // there's nothing to persist, log, or re-render.
                    return (None, Vec::new());
                }
                self.generation += 1;
                let content = self.doc(&path).content().into_bytes();
                (Some((path, content)), Vec::new())
            }
            SyncMsg::Resync { path } => match self.docs.get(&path) {
                // Answer with our full state; the peer merges it to recover no
                // matter what it was missing.
                Some(doc) => {
                    let ops = doc.encode_full();
                    let vv = doc.version_vector();
                    let origin = doc.origin();
                    self.advance_peer_vv(&path, &vv);
                    (None, vec![SyncMsg::TextDelta { path, ops, vv, origin }])
                }
                None => (None, Vec::new()),
            },
            SyncMsg::Lww { path, version, bytes } => {
                if is_record_path(&path) {
                    // A peer without the record channel ships a row as whole-file LWW: ignored
                    // (rows merge per field, over `Record` only).
                    return (None, Vec::new());
                }
                let entry = self.lww.entry(path.clone()).or_insert((0, Vec::new()));
                if version > entry.0 {
                    entry.0 = version;
                    entry.1 = bytes.clone();
                    self.generation += 1;
                    (Some((path, bytes)), Vec::new())
                } else {
                    (None, Vec::new())
                }
            }
            SyncMsg::Record { path, fields } => {
                if !is_record_path(&path) {
                    return (None, Vec::new());
                }
                let new = !self.records.contains_key(&path);
                let rec = self.records.entry(path.clone()).or_default();
                if !record::merge(rec, fields) && !new {
                    return (None, Vec::new());
                }
                // The stamps changed, so the durable record must be re-saved even when the
                // materialized bytes are identical.
                self.generation += 1;
                let bytes = record::materialize(rec);
                (Some((path, bytes)), Vec::new())
            }
            // The strategy channel belongs to the workspace/strategy layer
            // (folder mode), and version announcements to the driver; a
            // text/LWW syncer has nothing to do with either. Tree deletes
            // (`Delete`/`Restore`) are handled by `receive` before this.
            SyncMsg::StratAdvert { .. }
            | SyncMsg::StratDelta { .. }
            | SyncMsg::StratDelete { .. }
            | SyncMsg::Version { .. }
            | SyncMsg::Delete { .. }
            | SyncMsg::Restore { .. }
            | SyncMsg::WalFrames { .. } => {
                (None, Vec::new())
            }
        }
    }

    /// One failed merge for `path` under the bounded full-resync budget: true when the caller
    /// should (re-)ask for the full state now; false while suppressed or once parked.
    fn merge_failed_should_request(&mut self, path: &str) -> bool {
        if self.parked.contains(path) {
            return false; // gave up; stay quiet
        }
        let Some(st) = self.resync.get_mut(path) else {
            self.resync.insert(path.to_string(), ResyncState { requests: 1, failures: 0 });
            return true;
        };
        st.failures += 1;
        if st.failures < RESYNC_FAILURES_PER_RETRY {
            return false; // suppressed while awaiting
        }
        if st.requests >= MAX_RESYNC_REQUESTS {
            // Retry budget exhausted — park and go quiet.
            self.resync.remove(path);
            self.parked.insert(path.to_string());
            return false;
        }
        st.requests += 1;
        st.failures = 0;
        true
    }

    /// Apply a received message (tombstone-aware); see [`Applied`] for what the driver does with
    /// the result. A `Delete` removes our copy only if we provably hold nothing the deleter hadn't
    /// seen (else our edit wins: we answer with our full state); a tombstoned path answers stale
    /// copies, `Resync`s and `Hello`s naming it with its `Delete`, and revives on genuinely newer
    /// content. `generation` moves once per tombstone change (`save` set), never on a re-assert.
    pub fn receive(&mut self, msg: SyncMsg) -> Applied {
        self.receive_inner(msg, &|_| false)
    }

    /// Process admitted content while paths are reserved by recovery. In particular, a Hello
    /// neither learns their advertised tips nor optimistically advances tips for a reply.
    pub fn receive_with_blocked_paths(&mut self, msg: SyncMsg, blocked: impl Fn(&str) -> bool) -> Applied {
        let Some(msg) = msg.without_blocked_paths(&blocked) else {
            return Applied::default();
        };
        let mut applied = self.receive_inner(msg, &blocked);
        applied.replies = applied.replies.into_iter().filter_map(|r| r.without_blocked_paths(&blocked)).collect();
        applied
    }

    /// Plan from only this committed path and the exact checked visible base. Neither
    /// the publishing Syncer (including peer vectors) nor any committed cut is mutated.
    /// A local rebirth reserves a generation from the long-lived board writer's counter.
    // reason: public recovery API; bundling arguments would break external callers
    #[allow(clippy::too_many_arguments)]
    pub fn draft_text(
        &self,
        path: &str,
        visible: VisibleBase,
        input: DraftTextInput<'_>,
        cuts: &BTreeMap<crate::security::identity::DeviceId, ActiveCut>,
        can_plan_undo: bool,
        id: IntentId,
        rebirths: &mut recovery::RebirthCounter,
    ) -> Result<TextDraft, String> {
        self.draft_text_inner(path, visible, input, cuts, can_plan_undo, id, rebirths, None)
    }

    /// As [`Self::draft_text`], but preserve the admitted path's ephemeral full-resync
    /// budget across detached decode attempts. No ops, peer vectors or cuts are installed.
    // reason: public recovery API; bundling arguments would break external callers
    #[allow(clippy::too_many_arguments)]
    pub fn draft_text_with_resync(
        &mut self,
        path: &str,
        visible: VisibleBase,
        input: DraftTextInput<'_>,
        cuts: &BTreeMap<crate::security::identity::DeviceId, ActiveCut>,
        can_plan_undo: bool,
        id: IntentId,
        rebirths: &mut recovery::RebirthCounter,
    ) -> Result<TextDraft, String> {
        let mut progress = DraftResync { pending: self.resync.get(path).copied(), parked: self.parked.contains(path) };
        let result =
            self.draft_text_inner(path, visible, input, cuts, can_plan_undo, id, rebirths, Some(&mut progress));
        if let Some(pending) = progress.pending {
            self.resync.insert(path.into(), pending);
        } else {
            self.resync.remove(path);
        }
        if progress.parked {
            self.parked.insert(path.into());
        } else {
            self.parked.remove(path);
        }
        result
    }

    /// Copy only this path's ephemeral resync budget between an adapter cache and its scratch Syncer.
    pub fn copy_text_resync(&mut self, path: &str, from: &Syncer) {
        if let Some(pending) = from.resync.get(path).copied() {
            self.resync.insert(path.into(), pending);
        } else {
            self.resync.remove(path);
        }
        if from.parked.contains(path) {
            self.parked.insert(path.into());
        } else {
            self.parked.remove(path);
        }
    }

    // reason: mirrors draft_text_with_resync parameters plus optional resync state
    #[allow(clippy::too_many_arguments)]
    fn draft_text_inner(
        &self,
        path: &str,
        mut visible: VisibleBase,
        input: DraftTextInput<'_>,
        cuts: &BTreeMap<crate::security::identity::DeviceId, ActiveCut>,
        can_plan_undo: bool,
        id: IntentId,
        rebirths: &mut recovery::RebirthCounter,
        resync: Option<&mut DraftResync>,
    ) -> Result<TextDraft, String> {
        if !recovery::valid_text_path(path) {
            return Err("invalid recovery text path".into());
        }
        let original = self.durable(path);
        let confirmed_removal = matches!(input, DraftTextInput::SavedDelete);
        // Resolved Restore history is metadata, not a live text checkout or active tomb.
        let empty_file_allowed = match &original {
            Some(record) => recovery::is_restore_metadata(record),
            None => !self.past.contains_key(path) && !self.superseded.contains_key(path),
        };
        let mut scratch = Self::new(&self.agent);
        scratch.defer_conflicts = self.defer_conflicts;
        if let Some(record) = &original {
            scratch.import_committed_text(record)?;
        }
        match &visible {
            VisibleBase::Present { .. } => {
                scratch.visible_doc_frontier(path, &visible)?;
            }
            VisibleBase::EmptyUntracked if !empty_file_allowed => {
                return Err("an untracked empty file cannot cover live text or an active tomb".into());
            }
            VisibleBase::Missing if scratch.docs.contains_key(path) => {
                return Err("live text record has no proven installed checkout".into());
            }
            _ => {}
        }
        let mut replies = Vec::new();
        match input {
            DraftTextInput::Admitted(msg) => {
                if msg.path() != Some(path)
                    || !matches!(msg, SyncMsg::TextDelta { .. } | SyncMsg::Delete { .. } | SyncMsg::Restore { .. })
                {
                    return Err("message is not an admitted mutation for this text path".into());
                }
                // A checked empty file counts as a live checkout for replayed Delete IDs,
                // but has no document to advertise or persist.
                if let (VisibleBase::EmptyUntracked, SyncMsg::Delete { ids, .. }) = (&visible, &msg) {
                    if let Some(restore) = scratch.superseding_restore(path, ids) {
                        return Ok(TextDraft::Unchanged { replies: vec![restore] });
                    }
                }
                if let Some(progress) = &resync {
                    if let Some(pending) = progress.pending {
                        scratch.resync.insert(path.into(), pending);
                    }
                    if progress.parked {
                        scratch.parked.insert(path.into());
                    }
                }
                let applied = scratch.receive_inner(msg, &|_| false);
                if let Some(progress) = resync {
                    progress.pending = scratch.resync.remove(path);
                    progress.parked = scratch.parked.contains(path);
                }
                replies = applied.replies;
                // A failed decoder can leave scratch partially changed. Do not persist it.
                if applied.save.is_none() {
                    return Ok(TextDraft::Unchanged { replies });
                }
            }
            DraftTextInput::LocalSnapshot(text) | DraftTextInput::SavedSnapshot(text) => {
                if text.is_empty() && !matches!(visible, VisibleBase::Present { .. }) {
                    if !empty_file_allowed {
                        return Err("an untracked empty save cannot replace live text or an active tomb".into());
                    }
                    return Ok(
                        if matches!(input, DraftTextInput::LocalSnapshot(_)) && matches!(visible, VisibleBase::Missing)
                        {
                            TextDraft::CreateUntrackedEmpty
                        } else {
                            TextDraft::Unchanged { replies }
                        },
                    );
                }
                if matches!(visible, VisibleBase::Missing) && scratch.is_tombstoned(path) {
                    scratch.set_agent(rebirths.next_agent(&self.agent, id)?);
                }
                let saved_base = scratch.apply_recovery_snapshot(path, &visible, text)?;
                if matches!(input, DraftTextInput::SavedSnapshot(_)) {
                    visible = saved_base;
                }
            }
            DraftTextInput::LocalDelete | DraftTextInput::SavedDelete => {
                if matches!(input, DraftTextInput::LocalDelete) && matches!(visible, VisibleBase::EmptyUntracked) {
                    return Ok(TextDraft::RemoveUntrackedEmpty);
                }
                scratch.apply_recovery_delete(path, &visible)?;
                if confirmed_removal {
                    visible = VisibleBase::Missing;
                }
            }
            DraftTextInput::StartupScan => {}
        }
        let (undo, cut_updates) =
            if can_plan_undo { scratch.draft_compensation(path, cuts)? } else { Default::default() };
        let Some(initial) = scratch.durable(path) else {
            return Ok(TextDraft::Unchanged { replies });
        };
        if original.as_ref() == Some(&initial) && cut_updates.is_empty() {
            return Ok(TextDraft::Unchanged { replies });
        }
        let doc = recovery::record_history(&initial, "")?;
        let target_frontier = doc.as_ref().map(|d| d.portable_frontier(&d.version())).unwrap_or_default();
        let prior_visible = if (confirmed_removal && matches!(initial.kind, DurableKind::Deleted { .. }))
            || recovery::resolve_visible(&visible, doc.as_ref()).is_err()
        {
            original
        } else {
            None
        };
        let intent = TextIntent {
            id,
            path: path.into(),
            initial_visible: visible,
            initial,
            target_frontier,
            prior_visible,
            undo,
            cut_updates,
            phase: ProjectionPhase::Planned { previous: None },
        };
        // Refuse an independent replacement if neither history can establish the old checkout.
        intent.checkout(&intent.initial_visible, &intent.initial)?;
        Ok(TextDraft::Planned(Box::new(intent)))
    }

    fn draft_compensation(
        &mut self,
        path: &str,
        cuts: &BTreeMap<crate::security::identity::DeviceId, ActiveCut>,
    ) -> Result<(Vec<OpSpan>, BTreeMap<crate::security::identity::DeviceId, CutUpdate>), &'static str> {
        let Some(doc) = self.docs.get_mut(path) else {
            return Ok(Default::default());
        };
        let Some(origin) = recovery::portable_origin(doc) else {
            return Ok(Default::default());
        };
        let mut updates = BTreeMap::new();
        let mut late = vec![false; doc.op_count()];
        for (device, active) in cuts {
            let held = active.cut.paths.get(path).filter(|p| p.origin == origin);
            let tag = crate::security::provenance::device_tag(device);
            if doc.flag_late(&tag, held.map(|p| &p.ends), &mut late) {
                updates.insert(
                    *device,
                    CutUpdate {
                        revoke_id: active.revoke_id,
                        origin: origin.clone(),
                        sources: recovery::source_spans(doc, device, held),
                    },
                );
            }
        }
        if updates.is_empty() {
            return Ok(Default::default());
        }
        let agent = doc.agent_name();
        let start = doc.next_seq(&agent);
        doc.undo_late(&late).ok_or("cannot reproduce text history for late undo")?;
        let end = doc.next_seq(&agent);
        let undo = (start < end).then_some(OpSpan { agent, start, end }).into_iter().collect();
        Ok((undo, updates))
    }

    fn visible_doc_frontier(&self, path: &str, base: &VisibleBase) -> Result<Vec<usize>, String> {
        let VisibleBase::Present { origin, frontier } = base else {
            return Err("missing text checkout".into());
        };
        let doc = self.docs.get(path).or_else(|| self.tombs.get(path).and_then(|t| t.doc.as_ref()));
        let actual = doc.and_then(recovery::portable_origin);
        if actual.as_ref() != Some(origin) {
            return Err(format!("{path}: visible origin {origin:?} differs from candidate {actual:?}"));
        }
        doc.and_then(|d| d.resolve_frontier(frontier))
            .filter(|v| !v.is_empty())
            .ok_or_else(|| format!("{path}: unresolved visible frontier"))
    }

    pub(crate) fn apply_recovery_snapshot(
        &mut self,
        path: &str,
        base: &VisibleBase,
        text: &str,
    ) -> Result<VisibleBase, String> {
        if matches!(base, VisibleBase::Missing) {
            if self.docs.contains_key(path) {
                return Err("saved text has no proven visible base".into());
            }
            self.local_text(path, text);
            return Ok(self.committed_text_base(path));
        }
        let v = if matches!(base, VisibleBase::EmptyUntracked) {
            Vec::new()
        } else {
            self.visible_doc_frontier(path, base)?
        };
        if let Some(t) = self.tombs.get(path) {
            if matches!(base, VisibleBase::EmptyUntracked) {
                self.local_text(path, text);
                return Ok(self.committed_text_base(path));
            }
            let d = t.doc.as_ref().expect("validated tomb checkout");
            if d.content_at(&v) == text {
                return Ok(base.clone());
            }
            // A concurrent save at the deleted branch wins. Keep the original tomb metadata and
            // its earlier oplog in `past`, then grow the same origin rather than a fresh document.
            let doc = self.untomb(path).and_then(|t| t.doc).expect("validated tomb checkout");
            self.docs.insert(path.into(), doc);
        }
        let doc = self.doc(path);
        let edited = doc.edit_to_at_version(&v, text);
        Ok(VisibleBase::Present {
            origin: recovery::portable_origin(doc).ok_or("saved text has no operation origin")?,
            frontier: doc.portable_frontier(&edited),
        })
    }

    pub(crate) fn apply_recovery_delete(&mut self, path: &str, base: &VisibleBase) -> Result<(), String> {
        if !matches!(base, VisibleBase::Present { .. }) {
            return Ok(());
        }
        let v = self.visible_doc_frontier(path, base)?;
        let Some(doc) = self.docs.get(path) else {
            return Ok(());
        };
        if v == doc.version() {
            self.local_delete(path);
        } else {
            // Model a delete from the actual visible branch. Existing delete conflict rules
            // decide whether unseen CRDT edits win; do not delete as if the user saw the tip.
            let fp = fingerprint(doc.content_at(&v).as_bytes());
            let vv = doc.portable_frontier(&v).into_iter().map(|(a, s)| (a, s as usize)).collect();
            let id = tree_deletion_id(path, &fp, self.superseded.get(path).map(Vec::as_slice).unwrap_or_default());
            self.remote_delete(path.into(), vec![id], vec![fp], doc.origin(), vv, 0);
        }
        Ok(())
    }

    fn receive_inner(&mut self, msg: SyncMsg, blocked: &impl Fn(&str) -> bool) -> Applied {
        if names_wal_path(&msg) {
            return Applied::default(); // a `.wal` path is append-only: never a text/LWW doc, never deleted
        }
        let applied = match msg {
            // Image paths ride the strategy channel; a v6 sender's whole-file `Lww` is ignored.
            SyncMsg::StratDelta { path, bytes } if is_image_path(&path) => self.image_delta(path, &bytes),
            SyncMsg::StratAdvert { path, sv, reply } if is_image_path(&path) => self.image_advert(path, &sv, reply),
            SyncMsg::Lww { path, .. } if is_image_path(&path) => return Applied::default(),
            SyncMsg::WalFrames { path, frames } => return self.remote_wal(path, frames),
            SyncMsg::Delete { path, ids, seen, origin, vv, version } => {
                self.remote_delete(path, ids, seen, origin, vv, version)
            }
            SyncMsg::Restore { path, ids } => self.remote_restore(path, &ids),
            SyncMsg::TextDelta { path, ops, vv, origin } if self.tombs.contains_key(&path) => {
                self.text_for_tomb(path, ops, vv, origin)
            }
            SyncMsg::Lww { path, version, bytes } if self.tombs.contains_key(&path) && !is_record_path(&path) => {
                self.lww_for_tomb(path, version, bytes)
            }
            SyncMsg::Record { path, fields } if self.tombs.contains_key(&path) => self.record_for_tomb(path, fields),
            SyncMsg::Resync { path } if self.tombs.contains_key(&path) => return self.reassert(&path),
            SyncMsg::Hello { versions, lww_versions } => {
                let mut named: Vec<String> = versions
                    .iter()
                    .map(|(p, _)| p)
                    .chain(lww_versions.iter().map(|(p, _)| p))
                    .filter(|p| self.tombs.contains_key(*p))
                    .cloned()
                    .collect();
                named.sort();
                named.dedup();
                let (_, mut replies) = self.apply_live(SyncMsg::Hello { versions, lww_versions }, blocked);
                replies.extend(named.iter().map(|p| self.tomb_msg(p)));
                // Images aren't in the Hello inventory: answer with a digest per held image, naming
                // us, so a peer that differs asks us (only us) for the tiles it lacks — and a
                // dropped tile delta gets repaired. A new Hello round re-arms every answer, and
                // ages every tombstone's incomplete pending patches.
                self.image_answered.clear();
                for tomb in self.tombs.values_mut() {
                    if tomb.pending.is_some() {
                        tomb.pending_rounds += 1;
                        if tomb.pending_rounds > TOMB_PENDING_ROUNDS {
                            tomb.pending = None;
                            tomb.pending_rounds = 0;
                        }
                    }
                }
                let mut images: Vec<(&String, &TileImage)> =
                    self.images.iter().filter(|(_, img)| !img.is_empty()).collect();
                images.sort_by(|a, b| a.0.cmp(b.0));
                replies.extend(images.into_iter().map(|(p, img)| SyncMsg::StratAdvert {
                    path: p.clone(),
                    sv: img.sv_digest_from(&self.agent),
                    reply: true,
                }));
                return Applied { replies, ..Default::default() };
            }
            other => {
                let (persist, replies) = self.apply_live(other, blocked);
                return match persist {
                    Some((path, bytes)) => Applied {
                        change: Some(Change::Write { path: path.clone(), bytes }),
                        replies,
                        save: Some(path),
                    },
                    None => Applied { replies, ..Default::default() },
                };
            }
        };
        if applied.save.is_some() {
            self.generation += 1;
        }
        applied
    }

    /// Answer a read request ([`SyncMsg::is_read_request`]) from a peer that may read but not
    /// write: exactly like [`receive`](Self::receive), except that what it claims to hold never
    /// advances `peer_vv` (a lying reader can't make our later deltas skip ops). Anything that
    /// isn't a read request is ignored.
    pub fn receive_untrusted_read(&mut self, msg: SyncMsg) -> Applied {
        if !msg.is_read_request() {
            return Applied::default();
        }
        let saved = self.peer_vv.clone();
        let out = self.receive(msg);
        self.peer_vv = saved;
        out
    }

    /// Shorthand for [`receive`](Self::receive) that DROPS removals and `save` — tests only; drivers
    /// use `receive`.
    pub fn apply(&mut self, msg: SyncMsg) -> (Option<(String, Vec<u8>)>, Vec<SyncMsg>) {
        let Applied { change, replies, .. } = self.receive(msg);
        let write = match change {
            Some(Change::Write { path, bytes }) => Some((path, bytes)),
            _ => None,
        };
        (write, replies)
    }

    /// Record a local delete (the file is gone): tombstone `path` and return the `Delete` to send.
    /// `None` for a dot/escaping path or one we hold nothing for. An already-tombstoned path
    /// returns its current `Delete` (idempotent).
    pub fn local_delete(&mut self, path: &str) -> Option<SyncMsg> {
        if is_wal_path(path) {
            return None; // append-only: a log is never tombstoned
        }
        if !deletable_path(path) {
            return None;
        }
        if self.tombs.contains_key(path) {
            return Some(self.tomb_msg(path));
        }
        if !self.docs.contains_key(path)
            && !self.lww.contains_key(path)
            && !self.images.contains_key(path)
            && !self.records.contains_key(path)
        {
            return None;
        }
        let prior = self.superseded.remove(path).unwrap_or_default();
        // A record path never has text, LWW or image state: its row's tombstone is `origin: None`,
        // `vv: []`, `version` = the max field version.
        let (fp, origin, vv, version, doc, img) = if let Some(r) = self.records.remove(path) {
            (fingerprint(&record::materialize(&r)), None, Vec::new(), record::max_version(&r), None, None)
        } else {
            match self.drop_live(path) {
                (Some(d), _, _) => {
                    (fingerprint(d.content().as_bytes()), d.origin(), d.version_vector(), 0, Some(d), None)
                }
                (None, Some((version, bytes)), _) => (fingerprint(&bytes), None, Vec::new(), version, None, None),
                (None, None, Some(img)) => (img.fingerprint(), None, Vec::new(), img.clock(), None, Some(img)),
                (None, None, None) => unreachable!("held state checked above"),
            }
        };
        let ids = vec![tree_deletion_id(path, &fp, &prior)];
        let t = TreeTombstone { ids, seen: vec![fp], origin, vv, version, prior };
        match img {
            Some(img) => self.bury_image(path, t, Some(img)),
            None => self.bury(path, t, doc),
        }
        self.generation += 1;
        Some(self.tomb_msg(path))
    }

    /// This syncer's WAL writer id: the agent when it is a valid writer id, else a stable
    /// `w<hex>` derived from it.
    fn wal_writer(&self) -> String {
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
        let out = crate::file_types::wal::encode_lines(&r.linearize()) + parsed.tail.as_str();
        if r.is_empty() {
            self.wals.remove(path);
        }
        if !new.is_empty() {
            self.generation += 1;
        }
        let msg = (!new.is_empty()).then(|| SyncMsg::WalFrames { path: path.to_string(), frames: new });
        WalObserved { msg, rewrite: out != text, text: out, rejected, junk: parsed.junk }
    }

    /// The `.wal` file text for `path` — every linearizable frame in agreed order — or `None`
    /// if we hold no frames for it.
    pub fn wal_text(&self, path: &str) -> Option<String> {
        self.wals.get(path).map(|r| crate::file_types::wal::encode_lines(&r.linearize()))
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

    /// Take in a peer's `WalFrames`: valid frames are merged (at most
    /// `WAL_MAX_FRAMES_PER_MSG`); the file is rewritten only when the agreed order changed
    /// (frames still waiting on a dep change nothing visible).
    fn remote_wal(&mut self, path: String, mut frames: Vec<crate::file_types::wal::Frame>) -> Applied {
        if !is_wal_path(&path) || !deletable_path(&path) {
            return Applied::default();
        }
        frames.truncate(WAL_MAX_FRAMES_PER_MSG);
        let r = self.wals.entry(path.clone()).or_default();
        let before = crate::file_types::wal::encode_lines(&r.linearize());
        let mut changed = false;
        for f in frames {
            if crate::file_types::wal::valid_frame(&f) {
                changed |= r.add(f);
            }
        }
        if !changed {
            if r.is_empty() {
                self.wals.remove(&path);
            }
            return Applied::default();
        }
        self.generation += 1;
        let after = crate::file_types::wal::encode_lines(&r.linearize());
        if after == before {
            return Applied::default();
        }
        Applied { change: Some(Change::Write { path, bytes: after.into_bytes() }), replies: vec![], save: None }
    }

    pub fn is_tombstoned(&self, path: &str) -> bool {
        self.tombs.contains_key(path)
    }

    /// Every tombstoned path, sorted.
    pub fn tombstoned_paths(&self) -> Vec<String> {
        let mut v: Vec<String> = self.tombs.keys().cloned().collect();
        v.sort();
        v
    }

    /// Drop `path`'s tombstone; its id chain (`prior`, then `ids`) becomes overruled by whatever
    /// re-creates the path.
    fn untomb(&mut self, path: &str) -> Option<Tomb> {
        let tomb = self.tombs.remove(path)?;
        let ops = tomb.doc.as_ref().map(|d| d.encode_full()).unwrap_or_default();
        self.overrule(path, &tomb.t, ops);
        self.resync.remove(path);
        self.parked.remove(path);
        Some(tomb)
    }

    /// Record that `path`'s copy overrules tombstone `t` (`ops`: the deleted doc's oplog, empty if
    /// never held): its id chain joins `superseded`, and a text tombstone joins `past`. True if
    /// anything was new.
    fn overrule(&mut self, path: &str, t: &TreeTombstone, ops: Vec<u8>) -> bool {
        let sup = self.superseded.entry(path.to_string()).or_default();
        let mut changed = false;
        for id in t.prior.iter().chain(&t.ids) {
            changed |= push_absent(sup, *id, TREE_SUPERSEDED_CAP);
        }
        if t.origin.is_some() {
            let past = PastTomb { tomb: t.clone(), ops };
            changed |= push_absent(self.past.entry(path.to_string()).or_default(), past, TREE_PAST_CAP);
        }
        changed
    }

    /// Forget `path`'s live state; returns the dropped text doc, LWW entry and tile image.
    // reason: internal tuple of dropped text, LWW, and tile-image state
    #[allow(clippy::type_complexity)]
    fn drop_live(&mut self, path: &str) -> (Option<EgWalkerText>, Option<(u64, Vec<u8>)>, Option<TileImage>) {
        self.peer_vv.remove(path);
        self.resync.remove(path);
        self.parked.remove(path);
        (self.docs.remove(path), self.lww.remove(path), self.images.remove(path))
    }

    fn bury(&mut self, path: &str, t: TreeTombstone, doc: Option<EgWalkerText>) {
        self.tombs.insert(path.to_string(), Tomb { t, doc, img: None, pending: None, pending_rounds: 0 });
    }

    fn bury_image(&mut self, path: &str, t: TreeTombstone, img: Option<TileImage>) {
        self.tombs.insert(path.to_string(), Tomb { t, doc: None, img, pending: None, pending_rounds: 0 });
    }

    fn superseding_restore(&self, path: &str, ids: &[u64]) -> Option<SyncMsg> {
        let superseded = self.superseded.get(path)?;
        (!ids.is_empty() && ids.iter().rev().take(TREE_DELETION_IDS_CAP).all(|id| superseded.contains(id)))
            .then(|| SyncMsg::Restore { path: path.into(), ids: superseded.clone() })
    }

    /// `path`'s `Delete`; the caller ensures `path` is tombstoned.
    fn tomb_msg(&self, path: &str) -> SyncMsg {
        delete_msg(path, &self.tombs.get(path).expect("tomb_msg of a tombstoned path").t)
    }

    /// The `Delete` of an earlier-round text tombstone of `path` (newest first) that covers `doc`:
    /// same origin, and every op of `doc` was in that round's deleted doc (or `doc` is at that
    /// round's frontier). Its `vv` gains `doc`'s tips, so the holder's own stale check accepts
    /// it, exactly like a deleter re-asserting to a peer that is behind. Causal only (no
    /// fingerprint): a revived doc has ops past the deletion and a re-created one has a new
    /// origin, so neither is ever covered and this can't ping-pong with their `Restore`.
    fn past_delete_covering(&self, path: &str, doc: &EgWalkerText) -> Option<SyncMsg> {
        let origin = doc.origin()?;
        let tips = doc.version_vector();
        self.past.get(path)?.iter().rev().find_map(|p| {
            if p.tomb.origin.as_ref() != Some(&origin) {
                return None;
            }
            let covered = seen_by(doc, &p.tomb.vv) || {
                let mut deleted = EgWalkerText::new(&self.agent);
                !p.ops.is_empty() && deleted.merge(&p.ops) && tips.iter().all(|(a, s)| deleted.knows(a, *s))
            };
            covered.then(|| {
                let mut t = p.tomb.clone();
                union_tips(&mut t.vv, &tips);
                delete_msg(path, &t)
            })
        })
    }

    /// Answer with `path`'s `Delete` again (no state change).
    fn reassert(&self, path: &str) -> Applied {
        Applied { replies: vec![self.tomb_msg(path)], ..Default::default() }
    }

    /// `path`'s full self-contained live state (empty if we hold none). An image is one
    /// patch per ~1 MiB of tiles, each carrying its size.
    fn full_msgs(&self, path: &str) -> Vec<SyncMsg> {
        if let Some(img) = self.images.get(path) {
            return img
                .full_patches()
                .into_iter()
                .map(|bytes| SyncMsg::StratDelta { path: path.to_string(), bytes })
                .collect();
        }
        self.full_msg(path).into_iter().collect()
    }

    /// `path`'s full self-contained text/LWW state, if we hold it.
    fn full_msg(&self, path: &str) -> Option<SyncMsg> {
        if let Some(doc) = self.docs.get(path) {
            return Some(SyncMsg::TextDelta {
                path: path.to_string(),
                ops: doc.encode_full(),
                vv: doc.version_vector(),
                origin: doc.origin(),
            });
        }
        if let Some(r) = self.records.get(path) {
            return Some(SyncMsg::Record { path: path.to_string(), fields: record::to_vec(r) });
        }
        let (version, bytes) = self.lww.get(path)?;
        Some(SyncMsg::Lww { path: path.to_string(), version: *version, bytes: bytes.clone() })
    }

    /// Bring a deleted text path back as `doc` (already untombed); reply with the ops the sender
    /// (at `their_vv`) lacks.
    fn revive_text(&mut self, path: String, doc: EgWalkerText, their_vv: &Vv) -> Applied {
        let reply = doc.ops_since(their_vv).map(|ops| SyncMsg::TextDelta {
            path: path.clone(),
            ops,
            vv: doc.version_vector(),
            origin: doc.origin(),
        });
        let content = doc.content().into_bytes();
        self.docs.insert(path.clone(), doc);
        self.advance_peer_vv(&path, their_vv);
        Applied {
            change: Some(Change::Write { path: path.clone(), bytes: content }),
            replies: reply.into_iter().collect(),
            save: Some(path),
        }
    }

    /// A content merge for a tombstoned path failed: re-assert the `Delete` under the same bounded
    /// budget as a live path's resync requests (so unmergeable content can't loop forever).
    fn tomb_merge_failed(&mut self, path: &str) -> Applied {
        if self.merge_failed_should_request(path) {
            self.reassert(path)
        } else {
            Applied::default()
        }
    }

    fn remote_delete(
        &mut self,
        path: String,
        mut ids: Vec<u64>,
        mut seen: Vec<[u8; 32]>,
        origin: Origin,
        mut vv: Vv,
        version: u64,
    ) -> Applied {
        if !deletable_path(&path) || ids.is_empty() {
            return Applied::default();
        }
        // A hostile huge version can't overflow a re-creation's clock (images cap there too).
        let version = version.min(crate::file_types::binary::image::MAX_VERSION);
        if ids.len() > TREE_DELETION_IDS_CAP {
            ids.drain(..ids.len() - TREE_DELETION_IDS_CAP);
        }
        if seen.len() > TREE_SEEN_CAP {
            seen.drain(..seen.len() - TREE_SEEN_CAP);
        }
        vv.truncate(TREE_VV_CAP);

        // Already tombstoned: merge what's new; a duplicate changes (and answers) nothing.
        if let Some(tomb) = self.tombs.get_mut(&path) {
            let t = &mut tomb.t;
            let mut changed = false;
            for id in ids {
                // An id this delete's own chain already overruled (`prior`) is an older round's
                // deletion — merging it would let a stale re-creator's `Restore` cancel this one.
                if !t.prior.contains(&id) {
                    changed |= push_absent(&mut t.ids, id, TREE_DELETION_IDS_CAP);
                }
            }
            for fp in seen {
                changed |= push_absent(&mut t.seen, fp, TREE_SEEN_CAP);
            }
            if t.origin.is_none() && origin.is_some() {
                t.origin = origin;
                changed = true;
                changed |= union_tips(&mut t.vv, &vv);
            } else if t.origin == origin {
                changed |= union_tips(&mut t.vv, &vv);
            }
            if version > t.version {
                t.version = version;
                changed = true;
            }
            return Applied { save: changed.then_some(path), ..Default::default() };
        }

        // We re-created the path after ALL of these deletions: they're overruled. (Any overlap is
        // not enough — a tombstone merged with an older, already-overruled deletion still carries
        // a newer one.) Only a copy we still hold overrules anything: after a `Restore` dropped our
        // tombstone and its content never took, we hold nothing, and a content-less `Restore`
        // would cancel this delete everywhere, leaving no copy and no tombstone.
        let live = self.docs.contains_key(&path)
            || self.lww.contains_key(&path)
            || self.images.contains_key(&path)
            || self.records.contains_key(&path);
        if live {
            if let Some(restore) = self.superseding_restore(&path, &ids) {
                let mut replies = vec![restore];
                replies.extend(self.full_msgs(&path));
                return Applied { replies, ..Default::default() };
            }
        }

        // Never held (or no longer): remember the tombstone, leave the disk alone.
        if !live {
            let prior = self.superseded.remove(&path).unwrap_or_default();
            self.bury(&path, TreeTombstone { ids, seen, origin, vv, version, prior }, None);
            return Applied { save: Some(path), ..Default::default() };
        }

        // Live: delete only if we provably hold nothing the deleter hadn't seen. An empty doc
        // (no ops, no origin) holds nothing at all.
        let stale = if let Some(d) = self.docs.get(&path) {
            d.origin().is_none()
                || (d.origin() == origin && seen_by(d, &vv))
                || seen.contains(&fingerprint(d.content().as_bytes()))
        } else if let Some(r) = self.records.get(&path) {
            record::max_version(r) <= version || seen.contains(&fingerprint(&record::materialize(r)))
        } else if let Some((mine, bytes)) = self.lww.get(&path) {
            *mine <= version || seen.contains(&fingerprint(bytes))
        } else {
            // An image is judged by its pixels only: its tile clock says nothing about what the
            // deleter saw (a stale holder answers with its state and the deleter re-asserts).
            let img = &self.images[&path];
            img.is_empty() || seen.contains(&img.fingerprint())
        };
        if !stale {
            // Our concurrent edit wins: answer with it. A DIFFERENT doc than the one deleted (same
            // path, other origin) overrules that deletion as a re-creation does — the deleter
            // concludes the same when our state reaches it (`text_for_tomb` → `untomb`). Remember
            // it: once our doc is deleted in turn, a returning copy of the doc deleted here must
            // meet this round's `Delete` (`past`), not pass as new content against the later
            // tombstone, which knows only our doc.
            // An image holder hears the same `Delete` re-asserted by every tombstoned peer: answer
            // each deletion once per Hello round (its state can be megabytes).
            if self.images.contains_key(&path) {
                let key = (path.clone(), hash16_of(&ids));
                if !self.image_answered.insert(key) {
                    return Applied::default();
                }
            }
            let other_doc = origin.is_some()
                && self.docs.get(&path).is_some_and(|d| d.origin().is_some() && d.origin() != origin);
            let recorded = other_doc && {
                let t = TreeTombstone { ids, seen, origin, vv, version, prior: Vec::new() };
                self.overrule(&path, &t, Vec::new())
            };
            return Applied { replies: self.full_msgs(&path), save: recorded.then_some(path), ..Default::default() };
        }
        let prior = self.superseded.remove(&path).unwrap_or_default();
        let mut t = TreeTombstone { ids, seen, origin, vv, version, prior };
        let kept = if let Some(r) = self.records.remove(&path) {
            push_absent(&mut t.seen, fingerprint(&record::materialize(&r)), TREE_SEEN_CAP);
            t.version = t.version.max(record::max_version(&r));
            None
        } else {
            match self.drop_live(&path) {
                (None, None, Some(img)) => {
                    push_absent(&mut t.seen, img.fingerprint(), TREE_SEEN_CAP);
                    t.version = t.version.max(img.clock());
                    self.bury_image(&path, t, Some(img));
                    return Applied {
                        change: Some(Change::Remove { path: path.clone() }),
                        replies: Vec::new(),
                        save: Some(path),
                    };
                }
                (Some(d), _, _) => {
                    push_absent(&mut t.seen, fingerprint(d.content().as_bytes()), TREE_SEEN_CAP);
                    if d.origin().is_some() && d.origin() == t.origin {
                        union_tips(&mut t.vv, &d.version_vector());
                        Some(d)
                    } else {
                        None
                    }
                }
                (None, Some((mine, bytes)), _) => {
                    push_absent(&mut t.seen, fingerprint(&bytes), TREE_SEEN_CAP);
                    t.version = t.version.max(mine);
                    None
                }
                (None, None, None) => None,
            }
        };
        self.bury(&path, t, kept);
        Applied { change: Some(Change::Remove { path: path.clone() }), replies: Vec::new(), save: Some(path) }
    }

    /// Drop `path`'s tombstone only if the restorer overrules EVERY deletion it stands for — a
    /// tombstone merged with a later deletion survives a `Restore` of just the earlier one.
    fn remote_restore(&mut self, path: String, ids: &[u64]) -> Applied {
        let overruled = self.tombs.get(&path).is_some_and(|t| t.t.ids.iter().all(|id| ids.contains(id)));
        if !overruled {
            return Applied::default();
        }
        self.untomb(&path);
        Applied { save: Some(path), ..Default::default() }
    }

    /// Text content for a tombstoned path: re-assert the `Delete` if it holds nothing the delete
    /// hadn't seen, else bring the path back with it.
    fn text_for_tomb(&mut self, path: String, ops: Vec<u8>, vv: Vv, origin: Origin) -> Applied {
        let tomb = self.tombs.get_mut(&path).expect("caller checked the tombstone");
        if let Some(doc) = tomb.doc.as_mut().filter(|d| origin.is_some() && d.origin() == origin) {
            // The deleted doc itself: merge into it.
            let before = doc.version();
            if !doc.merge(&ops) {
                return self.tomb_merge_failed(&path);
            }
            if doc.version() == before {
                // Nothing new: learn the sender's tips (so a sender that is behind can prove it's
                // stale next round) and re-assert.
                let changed = union_tips(&mut tomb.t.vv, &vv);
                self.resync.remove(&path);
                self.parked.remove(&path);
                let mut a = self.reassert(&path);
                a.save = changed.then_some(path);
                return a;
            }
            // New ops for us — but maybe not past the delete: our kept doc can be behind `t.vv`
            // (we accepted a re-asserted `Delete`, or merged another deleter's tips), so a late or
            // reordered delta the deleter had already seen must not undo it.
            if seen_by(doc, &tomb.t.vv)
                || tomb.t.seen.contains(&fingerprint(doc.content().as_bytes()))
            {
                union_tips(&mut tomb.t.vv, &vv);
                self.resync.remove(&path);
                self.parked.remove(&path);
                let mut a = self.reassert(&path);
                a.save = Some(path); // the kept doc grew
                return a;
            }
            let doc = self.untomb(&path).and_then(|t| t.doc).expect("the tomb's doc just merged");
            return self.revive_text(path, doc, &vv);
        }
        let mut fresh = EgWalkerText::new(&self.agent);
        if !fresh.merge(&ops) {
            return self.tomb_merge_failed(&path);
        }
        self.resync.remove(&path);
        self.parked.remove(&path);
        let t = &self.tombs[&path].t;
        let causally_seen =
            t.origin.is_some() && fresh.origin() == t.origin && seen_by(&fresh, &t.vv);
        // An empty doc (no origin) holds nothing to bring back.
        if fresh.origin().is_none()
            || causally_seen
            || t.seen.contains(&fingerprint(fresh.content().as_bytes()))
        {
            return self.reassert(&path);
        }
        if let Some(old) = self.past_delete_covering(&path, &fresh) {
            // A doc deleted in an earlier round (its holder was away since): that round's Delete
            // lets the holder see it is stale; ours follows.
            return Applied { replies: vec![old, self.tomb_msg(&path)], ..Default::default() };
        }
        self.untomb(&path);
        self.revive_text(path, fresh, &vv)
    }

    /// A tile patch for an image path: merge it; write the file only when the pixels changed
    /// and the image is complete (a chunked full state writes once its last patch lands, never
    /// a picture with holes).
    fn image_delta(&mut self, path: String, bytes: &[u8]) -> Applied {
        if !deletable_path(&path) {
            return Applied::default();
        }
        if self.tombs.contains_key(&path) {
            return self.image_for_tomb(path, bytes);
        }
        let img = self.images.entry(path.clone()).or_default();
        let before = img.fingerprint();
        if !img.merge(bytes) {
            if img.is_blank() {
                self.images.remove(&path);
            }
            return Applied::default();
        }
        let change = (img.fingerprint() != before && img.is_complete())
            .then(|| Change::Write { path: path.clone(), bytes: img.materialize() });
        self.image_answered.clear();
        Applied { change, replies: Vec::new(), save: Some(path) }
    }

    /// An image state advertisement. A digest that differs from ours (or names a path we don't
    /// hold) is answered with our grid — addressed to the digest's sender, once per digest per
    /// Hello round (every holder answers a swarm-wide Hello with the same digest). A grid is
    /// answered with the tiles it lacks (plus our own grid when it asks for a reply), unless
    /// it is addressed to someone else. Never creates state.
    fn image_advert(&mut self, path: String, sv: &[u8], reply: bool) -> Applied {
        if !deletable_path(&path) {
            return Applied::default();
        }
        let Some(theirs) = TileImage::parse_sv(sv) else {
            return Applied::default();
        };
        if self.tombs.contains_key(&path) {
            // Re-assert the delete — once per advertised state per round.
            let key = (path.clone(), crate::file_types::binary::image::sv_key(sv));
            return if self.image_answered.insert(key) { self.reassert(&path) } else { Applied::default() };
        }
        let own = self.images.get(&path);
        let mut replies = Vec::new();
        match theirs {
            ImageSv::Digest(d) | ImageSv::DigestFrom { digest: d, .. } => {
                if own.is_some_and(|img| img.digest() == d) || !self.image_answered.insert((path.clone(), d)) {
                    return Applied::default();
                }
                let blank = TileImage::new();
                let mine = own.unwrap_or(&blank);
                let sv = match TileImage::parse_sv(sv) {
                    Some(ImageSv::DigestFrom { from, .. }) => mine.sv_grid_to(&from, &self.agent),
                    _ => mine.sv(),
                };
                replies.push(SyncMsg::StratAdvert { path, sv, reply: true });
            }
            ImageSv::Grid(_) | ImageSv::GridTo { .. } => {
                let back_to = match TileImage::parse_sv(sv) {
                    Some(ImageSv::GridTo { to, from, .. }) => {
                        if to != self.agent {
                            return Applied::default();
                        }
                        Some(from)
                    }
                    _ => None,
                };
                if let Some(img) = own {
                    replies.extend(
                        img.deltas_since(sv).into_iter().map(|bytes| SyncMsg::StratDelta { path: path.clone(), bytes }),
                    );
                }
                if reply {
                    let blank = TileImage::new();
                    let mine = own.unwrap_or(&blank);
                    let sv = match &back_to {
                        Some(from) => mine.sv_grid_to(from, &self.agent),
                        None => mine.sv(),
                    };
                    replies.push(SyncMsg::StratAdvert { path, sv, reply: false });
                }
            }
        }
        Applied { replies, ..Default::default() }
    }

    /// A tile patch for a tombstoned image path. Patches accumulate (a full state may come in
    /// several) until they either prove stale or add something new to a COMPLETE image.
    /// Stale: nothing past the delete's version (the delete is later in Lamport order — the
    /// same rule as `lww_for_tomb`), or dominated by the deleted image we kept, or a complete
    /// picture (the patches alone, or merged with the kept image) whose pixels the deleter had
    /// seen. A stale complete copy's fingerprint joins `seen` and the `Delete` is re-asserted,
    /// so its holder deletes it next round. New: the path revives as the union, re-stamped past
    /// the tombstone's version as a fresh write (so every peer accepts it, by any rule).
    fn image_for_tomb(&mut self, path: String, bytes: &[u8]) -> Applied {
        if !TileImage::is_patch(bytes) {
            return self.tomb_merge_failed(&path);
        }
        let tomb = self.tombs.get_mut(&path).expect("caller checked the tombstone");
        let first_piece = tomb.pending.is_none();
        if first_piece {
            tomb.pending_rounds = 0;
        }
        let mut pending = tomb.pending.take().unwrap_or_default();
        if !pending.merge(bytes) && pending.is_blank() {
            return self.tomb_merge_failed(&path);
        }
        let mut union = tomb.img.clone().unwrap_or_default();
        union.merge_image(&pending);
        let seen_complete = |img: &TileImage| img.is_complete() && tomb.t.seen.contains(&img.fingerprint());
        let stale = pending.max_version() <= tomb.t.version
            || tomb.img.as_ref().is_some_and(|kept| pending.dominated_by(kept))
            || seen_complete(&pending)
            || seen_complete(&union);
        if stale {
            if pending.is_complete() {
                let changed = push_absent(&mut tomb.t.seen, pending.fingerprint(), TREE_SEEN_CAP);
                self.resync.remove(&path);
                self.parked.remove(&path);
                let mut a = self.reassert(&path);
                a.save = changed.then_some(path);
                return a;
            }
            // A piece of a stale copy: ask its holder for the whole (once), then wait.
            tomb.pending = Some(pending);
            return if first_piece { self.reassert(&path) } else { Applied::default() };
        }
        if !union.is_complete() {
            // Something new, but not a whole picture yet: wait for the rest.
            tomb.pending = Some(pending);
            return Applied::default();
        }
        let deleted_at = self.untomb(&path).map_or(0, |t| t.t.version);
        union.raise_clock(deleted_at);
        union.restamp();
        union.take_pushes(); // the full state below carries every tile
        let replies = union
            .full_patches()
            .into_iter()
            .map(|bytes| SyncMsg::StratDelta { path: path.clone(), bytes })
            .collect();
        let bytes = union.materialize();
        self.images.insert(path.clone(), union);
        self.image_answered.clear();
        Applied { change: Some(Change::Write { path: path.clone(), bytes }), replies, save: Some(path) }
    }

    /// LWW content for a tombstoned path: re-assert unless it's newer than the delete and unseen.
    fn lww_for_tomb(&mut self, path: String, version: u64, bytes: Vec<u8>) -> Applied {
        let t = &self.tombs[&path].t;
        if version <= t.version || t.seen.contains(&fingerprint(&bytes)) {
            return self.reassert(&path);
        }
        self.untomb(&path);
        self.lww.insert(path.clone(), (version, bytes.clone()));
        Applied { change: Some(Change::Write { path: path.clone(), bytes }), replies: Vec::new(), save: Some(path) }
    }

    /// A row for a tombstoned record path: re-assert unless some field is newer than the delete
    /// and the content is unseen; otherwise the row comes back with exactly the incoming fields.
    fn record_for_tomb(&mut self, path: String, fields: Vec<(String, Field)>) -> Applied {
        if !is_record_path(&path) {
            return Applied::default(); // never revive a tombstoned text/LWW path as a record
        }
        let mut inc = Fields::new();
        record::merge(&mut inc, fields);
        let t = &self.tombs[&path].t;
        if record::max_version(&inc) <= t.version || t.seen.contains(&fingerprint(&record::materialize(&inc))) {
            return self.reassert(&path);
        }
        self.untomb(&path);
        let bytes = record::materialize(&inc);
        self.records.insert(path.clone(), inc);
        Applied { change: Some(Change::Write { path: path.clone(), bytes }), replies: Vec::new(), save: Some(path) }
    }
}

#[cfg(test)]
mod wire_compat {
    use super::*;

    /// Postcard encodes an enum as a varint of its variant index, so the FIRST
    /// byte of every encoded `SyncMsg` is its wire index (all twelve fit in one
    /// varint byte). Deployed peers already speak indexes 0–3 — this pins the
    /// full table so a reorder/insertion fails loudly, not on live browsers.
    #[test]
    fn variant_indexes_are_pinned() {
        let cases: Vec<(SyncMsg, u8)> = vec![
            (SyncMsg::Hello { versions: vec![], lww_versions: vec![] }, 0),
            (SyncMsg::TextDelta { path: "p".into(), ops: vec![], vv: vec![], origin: None }, 1),
            (SyncMsg::Resync { path: "p".into() }, 2),
            (SyncMsg::Lww { path: "p".into(), version: 1, bytes: vec![] }, 3),
            (SyncMsg::StratAdvert { path: "p".into(), sv: vec![], reply: true }, 4),
            (SyncMsg::StratDelta { path: "p".into(), bytes: vec![] }, 5),
            (SyncMsg::Version { proto: 1 }, 6),
            (SyncMsg::StratDelete { path: "p".into(), ids: vec![1], seen: vec![] }, 7),
            (SyncMsg::Delete { path: "p".into(), ids: vec![1], seen: vec![], origin: None, vv: vec![], version: 0 }, 8),
            (SyncMsg::Restore { path: "p".into(), ids: vec![1] }, 9),
            (SyncMsg::WalFrames { path: "p".into(), frames: vec![] }, 10),
            (SyncMsg::Record { path: "p".into(), fields: vec![] }, 11),
        ];
        for (msg, index) in cases {
            let bytes = postcard::to_allocvec(&msg).unwrap();
            assert_eq!(bytes[0], index, "variant index moved — deployed peers would misdecode");
        }
    }

    /// An old peer (built before the strategy channel) decodes the appended
    /// variants as an ERROR, not as garbage — and every driver skips messages
    /// that fail to decode, so mixed-version meshes stay safe.
    #[test]
    fn legacy_decoder_rejects_appended_variants_cleanly() {
        /// The wire enum exactly as deployed peers know it.
        #[derive(serde::Deserialize)]
        enum LegacySyncMsg {
            #[allow(dead_code)]
            Hello { versions: Vec<(String, Vv)>, lww_versions: Vec<(String, u64)> },
            #[allow(dead_code)]
            TextDelta { path: String, ops: Vec<u8>, vv: Vv, origin: Origin },
            #[allow(dead_code)]
            Resync { path: String },
            #[allow(dead_code)]
            Lww { path: String, version: u64, bytes: Vec<u8> },
        }

        let advert = SyncMsg::StratAdvert { path: "a.bin".into(), sv: vec![1, 2], reply: true };
        let delta = SyncMsg::StratDelta { path: "a.bin".into(), bytes: vec![3] };
        let del = SyncMsg::StratDelete { path: "a.bin".into(), ids: vec![9], seen: vec![[7u8; 32]] };
        for msg in [advert, delta, del] {
            let bytes = postcard::to_allocvec(&msg).unwrap();
            assert!(
                postcard::from_bytes::<LegacySyncMsg>(&bytes).is_err(),
                "legacy peers must reject (and thus skip) strategy-channel messages",
            );
        }
        // And a legacy-shaped message still round-trips through the new enum.
        let hello = postcard::to_allocvec(&SyncMsg::Hello { versions: vec![], lww_versions: vec![] }).unwrap();
        assert!(matches!(
            postcard::from_bytes::<SyncMsg>(&hello),
            Ok(SyncMsg::Hello { .. })
        ));
    }

    /// `StratDelete` round-trips its fields (path, ids, seen).
    #[test]
    fn strat_delete_round_trips() {
        let msg = SyncMsg::StratDelete {
            path: "d/x.bin".into(),
            ids: vec![u64::MAX, 3],
            seen: vec![[1; 32], [2; 32]],
        };
        let bytes = postcard::to_allocvec(&msg).unwrap();
        match postcard::from_bytes::<SyncMsg>(&bytes).unwrap() {
            SyncMsg::StratDelete { path, ids, seen } => {
                assert_eq!(path, "d/x.bin");
                assert_eq!(ids, vec![u64::MAX, 3]);
                assert_eq!(seen, vec![[1; 32], [2; 32]]);
            }
            _ => panic!("expected StratDelete"),
        }
    }

    /// A v5 peer (built before tree/mesh deletes) decodes `Delete`/`Restore` as an
    /// ERROR, not as garbage, so it skips them and keeps the deleted file instead of
    /// misreading the bytes as something else; `Hello` still decodes fine.
    #[test]
    fn v5_peers_skip_tree_deletes() {
        /// The wire enum exactly as a v5 peer knows it (indexes 0–7).
        #[derive(serde::Deserialize)]
        enum LegacyV5SyncMsg {
            #[allow(dead_code)]
            Hello { versions: Vec<(String, Vv)>, lww_versions: Vec<(String, u64)> },
            #[allow(dead_code)]
            TextDelta { path: String, ops: Vec<u8>, vv: Vv, origin: Origin },
            #[allow(dead_code)]
            Resync { path: String },
            #[allow(dead_code)]
            Lww { path: String, version: u64, bytes: Vec<u8> },
            #[allow(dead_code)]
            StratAdvert { path: String, sv: Vec<u8>, reply: bool },
            #[allow(dead_code)]
            StratDelta { path: String, bytes: Vec<u8> },
            #[allow(dead_code)]
            Version { proto: u32 },
            #[allow(dead_code)]
            StratDelete { path: String, ids: Vec<u64>, seen: Vec<[u8; 32]> },
        }

        let del = SyncMsg::Delete {
            path: "p".into(),
            ids: vec![1],
            seen: vec![],
            origin: None,
            vv: vec![],
            version: 0,
        };
        let restore = SyncMsg::Restore { path: "p".into(), ids: vec![1] };
        for msg in [del, restore] {
            let bytes = postcard::to_allocvec(&msg).unwrap();
            assert!(
                postcard::from_bytes::<LegacyV5SyncMsg>(&bytes).is_err(),
                "a v5 peer must reject (and thus skip) tree/mesh deletes",
            );
        }
        let hello = postcard::to_allocvec(&SyncMsg::Hello { versions: vec![], lww_versions: vec![] }).unwrap();
        assert!(postcard::from_bytes::<LegacyV5SyncMsg>(&hello).is_ok());
    }

    /// A v6 peer (built before the tree-dialect WAL) decodes `WalFrames` as an ERROR, not as
    /// garbage, so it skips WAL appends; `Hello` still decodes fine.
    #[test]
    fn v6_peers_skip_wal_frames() {
        /// The wire enum exactly as a v6 peer knows it (indexes 0–9).
        #[derive(serde::Deserialize)]
        enum LegacyV6SyncMsg {
            #[allow(dead_code)]
            Hello { versions: Vec<(String, Vv)>, lww_versions: Vec<(String, u64)> },
            #[allow(dead_code)]
            TextDelta { path: String, ops: Vec<u8>, vv: Vv, origin: Origin },
            #[allow(dead_code)]
            Resync { path: String },
            #[allow(dead_code)]
            Lww { path: String, version: u64, bytes: Vec<u8> },
            #[allow(dead_code)]
            StratAdvert { path: String, sv: Vec<u8>, reply: bool },
            #[allow(dead_code)]
            StratDelta { path: String, bytes: Vec<u8> },
            #[allow(dead_code)]
            Version { proto: u32 },
            #[allow(dead_code)]
            StratDelete { path: String, ids: Vec<u64>, seen: Vec<[u8; 32]> },
            #[allow(dead_code)]
            Delete { path: String, ids: Vec<u64>, seen: Vec<[u8; 32]>, origin: Origin, vv: Vv, version: u64 },
            #[allow(dead_code)]
            Restore { path: String, ids: Vec<u64> },
        }

        let frames = SyncMsg::WalFrames {
            path: "log.wal".into(),
            frames: vec![crate::file_types::wal::Frame { writer: "w".into(), seq: 0, deps: vec![], payload: b"x".to_vec() }],
        };
        let bytes = postcard::to_allocvec(&frames).unwrap();
        assert!(
            postcard::from_bytes::<LegacyV6SyncMsg>(&bytes).is_err(),
            "a v6 peer must reject (and thus skip) WAL frames",
        );
        let hello = postcard::to_allocvec(&SyncMsg::Hello { versions: vec![], lww_versions: vec![] }).unwrap();
        assert!(postcard::from_bytes::<LegacyV6SyncMsg>(&hello).is_ok());
    }

    /// A v7 peer built before rows as documents decodes `Record` as an ERROR, not as garbage, so
    /// it skips row merges; `Hello` still decodes fine.
    #[test]
    fn v7_peers_skip_records() {
        /// The wire enum exactly as a pre-rows v7 peer knows it (indexes 0–10).
        #[derive(serde::Deserialize)]
        enum LegacyV7SyncMsg {
            #[allow(dead_code)]
            Hello { versions: Vec<(String, Vv)>, lww_versions: Vec<(String, u64)> },
            #[allow(dead_code)]
            TextDelta { path: String, ops: Vec<u8>, vv: Vv, origin: Origin },
            #[allow(dead_code)]
            Resync { path: String },
            #[allow(dead_code)]
            Lww { path: String, version: u64, bytes: Vec<u8> },
            #[allow(dead_code)]
            StratAdvert { path: String, sv: Vec<u8>, reply: bool },
            #[allow(dead_code)]
            StratDelta { path: String, bytes: Vec<u8> },
            #[allow(dead_code)]
            Version { proto: u32 },
            #[allow(dead_code)]
            StratDelete { path: String, ids: Vec<u64>, seen: Vec<[u8; 32]> },
            #[allow(dead_code)]
            Delete { path: String, ids: Vec<u64>, seen: Vec<[u8; 32]>, origin: Origin, vv: Vv, version: u64 },
            #[allow(dead_code)]
            Restore { path: String, ids: Vec<u64> },
            #[allow(dead_code)]
            WalFrames { path: String, frames: Vec<crate::file_types::wal::Frame> },
        }

        let rec = SyncMsg::Record {
            path: "t/r1/row.toml".into(),
            fields: vec![("k".into(), Field { value: Some("v".into()), version: 3 })],
        };
        let bytes = postcard::to_allocvec(&rec).unwrap();
        assert!(
            postcard::from_bytes::<LegacyV7SyncMsg>(&bytes).is_err(),
            "a pre-rows peer must reject (and thus skip) records",
        );
        let hello = postcard::to_allocvec(&SyncMsg::Hello { versions: vec![], lww_versions: vec![] }).unwrap();
        assert!(postcard::from_bytes::<LegacyV7SyncMsg>(&hello).is_ok());
    }

    /// `WalFrames` round-trips its path and frames.
    #[test]
    fn wal_frames_round_trip() {
        let frame = crate::file_types::wal::Frame { writer: "w".into(), seq: 1, deps: vec![("v".into(), 0)], payload: b"x".to_vec() };
        let msg = SyncMsg::WalFrames { path: "log.wal".into(), frames: vec![frame.clone()] };
        let bytes = postcard::to_allocvec(&msg).unwrap();
        match postcard::from_bytes::<SyncMsg>(&bytes).unwrap() {
            SyncMsg::WalFrames { path, frames } => {
                assert_eq!(path, "log.wal");
                assert_eq!(frames, vec![frame]);
            }
            _ => panic!("expected WalFrames"),
        }
    }

    /// A WAL `Frame`'s postcard layout is wire format: field order and types are pinned.
    #[test]
    fn wal_frame_layout_is_pinned() {
        let frame = crate::file_types::wal::Frame { writer: "w".into(), seq: 1, deps: vec![("v".into(), 0)], payload: b"x".to_vec() };
        assert_eq!(
            postcard::to_allocvec(&frame).unwrap(),
            vec![0x01, 0x77, 0x01, 0x01, 0x01, 0x76, 0x00, 0x01, 0x78],
        );
    }

    /// `Delete` and `Restore` round-trip every field.
    #[test]
    fn tree_delete_round_trips() {
        let msg = SyncMsg::Delete {
            path: "d/x.bin".into(),
            ids: vec![u64::MAX, 3],
            seen: vec![[1; 32]],
            origin: Some(("a".into(), 0)),
            vv: vec![("a".into(), 3)],
            version: 7,
        };
        let bytes = postcard::to_allocvec(&msg).unwrap();
        match postcard::from_bytes::<SyncMsg>(&bytes).unwrap() {
            SyncMsg::Delete { path, ids, seen, origin, vv, version } => {
                assert_eq!(path, "d/x.bin");
                assert_eq!(ids, vec![u64::MAX, 3]);
                assert_eq!(seen, vec![[1; 32]]);
                assert_eq!(origin, Some(("a".into(), 0)));
                assert_eq!(vv, vec![("a".into(), 3)]);
                assert_eq!(version, 7);
            }
            _ => panic!("expected Delete"),
        }

        let restore = SyncMsg::Restore { path: "d/x.bin".into(), ids: vec![u64::MAX, 3] };
        let bytes = postcard::to_allocvec(&restore).unwrap();
        match postcard::from_bytes::<SyncMsg>(&bytes).unwrap() {
            SyncMsg::Restore { path, ids } => {
                assert_eq!(path, "d/x.bin");
                assert_eq!(ids, vec![u64::MAX, 3]);
            }
            _ => panic!("expected Restore"),
        }
    }

    /// Pin `MeshMsg`'s variant indexes too (Sync=0, Presence=1, Chunk=2) and
    /// prove a pre-chunking peer skips `Chunk` frames cleanly — that's what
    /// lets deployed browser tabs coexist with chunking peers, no reload.
    #[test]
    fn mesh_msg_indexes_pinned_and_legacy_peers_skip_chunks() {
        use crate::security::identity::{DeviceKey, SignedWrite};
        let k = DeviceKey::from_seed(&[5u8; 32]);
        let cases: Vec<(MeshMsg, u8)> = vec![
            (MeshMsg::Sync(SyncMsg::Resync { path: "p".into() }), 0),
            (MeshMsg::Presence { id: [0; 32], neighbors: vec![] }, 1),
            (MeshMsg::Chunk { id: 1, index: 0, total: 2, bytes: vec![9] }, 2),
            (MeshMsg::Version { id: [0; 32], proto: 1 }, 3),
            (MeshMsg::Trust(k.genesis()), 4),
            (MeshMsg::SignedSync(SignedWrite { author: [0; 32], sig: vec![], payload: vec![] }), 5),
            (MeshMsg::Request(crate::security::onboard::JoinRequest::create(&k, "x")), 6),
            (MeshMsg::Epoch(crate::security::epoch::EpochAnnounce::create(&k, 1, [0; 8], vec![])), 7),
            (MeshMsg::Sealed(crate::security::epoch::SealedMsg { seq: 1, id: [0; 8], body: vec![] }), 8),
            (MeshMsg::AuthComplete { id: [0; 32], founder: None }, 9),
            (MeshMsg::AuthCompleteRequest, 10),
            (MeshMsg::ClaimDelegation(k.delegate_claim(&[1; 32], [2; 32], [3; 16])), 11),
        ];
        for (msg, index) in cases {
            let bytes = postcard::to_allocvec(&msg).unwrap();
            assert_eq!(bytes[0], index, "MeshMsg variant index moved");
        }

        /// The mesh wire enum exactly as pre-chunking peers know it.
        #[derive(serde::Deserialize)]
        enum LegacyMeshMsg {
            #[allow(dead_code)]
            Sync(SyncMsg),
            #[allow(dead_code)]
            Presence { id: [u8; 32], neighbors: Vec<[u8; 32]> },
        }
        let chunk = MeshMsg::Chunk { id: 7, index: 0, total: 1, bytes: vec![1, 2] };
        let version = MeshMsg::Version { id: [1; 32], proto: 1 };
        let trust = MeshMsg::Trust(k.genesis());
        let signed = MeshMsg::SignedSync(SignedWrite { author: [1; 32], sig: vec![1], payload: vec![2] });
        for msg in [chunk, version, trust, signed] {
            let bytes = postcard::to_allocvec(&msg).unwrap();
            assert!(
                postcard::from_bytes::<LegacyMeshMsg>(&bytes).is_err(),
                "legacy peers must reject (and thus skip) post-v0 frames",
            );
        }
    }

    /// A v3 peer (device-linking auth, no epoch support) rejects the APPENDED
    /// `Epoch`/`Sealed` variants and skips them, rather than misdecoding.
    #[test]
    fn v3_peers_skip_epoch_and_sealed() {
        use crate::security::identity::{DeviceKey, SignedWrite};
        let k = DeviceKey::from_seed(&[6u8; 32]);

        /// The mesh wire enum exactly as v3 peers know it.
        #[derive(serde::Deserialize)]
        enum LegacyV3MeshMsg {
            #[allow(dead_code)]
            Sync(SyncMsg),
            #[allow(dead_code)]
            Presence { id: [u8; 32], neighbors: Vec<[u8; 32]> },
            #[allow(dead_code)]
            Chunk { id: u64, index: u32, total: u32, bytes: Vec<u8> },
            #[allow(dead_code)]
            Version { id: [u8; 32], proto: u32 },
            #[allow(dead_code)]
            Trust(crate::security::identity::TrustEntry),
            #[allow(dead_code)]
            SignedSync(SignedWrite),
            #[allow(dead_code)]
            Request(crate::security::onboard::JoinRequest),
        }

        let epoch = MeshMsg::Epoch(crate::security::epoch::EpochAnnounce::create(&k, 1, [0; 8], vec![]));
        let sealed = MeshMsg::Sealed(crate::security::epoch::SealedMsg { seq: 1, id: [0; 8], body: vec![1] });
        for msg in [epoch, sealed] {
            let bytes = postcard::to_allocvec(&msg).unwrap();
            assert!(
                postcard::from_bytes::<LegacyV3MeshMsg>(&bytes).is_err(),
                "v3 peers must reject (and thus skip) epoch-sealed frames",
            );
        }
    }

    /// Protocol v5: two APPENDED `TrustEntry` variants (`Passkey`, `PasskeyLink`).
    /// Pin their postcard discriminants, and prove a v4 peer — which doesn't know
    /// about either — fails to decode (and thus skips) a `Trust` frame carrying one.
    #[test]
    fn trust_entry_indexes_pinned_and_v4_peers_skip_passkey_entries() {
        use crate::security::identity::{DeviceKey, Role, TrustEntry};
        use crate::security::passkey::{PasskeyAssertion, PasskeyCredential, ALG_ES256};
        let k = DeviceKey::from_seed(&[7u8; 32]);
        let cred =
            PasskeyCredential { id: vec![1; 16], alg: ALG_ES256, public_key: vec![4; 65], rp_id: "localhost".into() };
        let link = TrustEntry::PasskeyLink {
            device: [2; 32],
            cred_id: vec![1; 16],
            nonce: [3; 16],
            assertion: PasskeyAssertion {
                authenticator_data: vec![0; 37],
                client_data_json: b"{}".to_vec(),
                signature: vec![1],
            },
        };

        let cases: Vec<(TrustEntry, u8)> = vec![
            (k.genesis(), 0),
            (k.grant([1; 32], Role::Member, [0; 16]), 1),
            (k.revoke([1; 32], [0; 16]), 2),
            (k.register_passkey(cred.clone(), Role::Admin, [0; 16]), 3),
            (link.clone(), 4),
        ];
        for (e, index) in cases {
            assert_eq!(postcard::to_allocvec(&e).unwrap()[0], index, "TrustEntry variant index moved");
            let bytes = postcard::to_allocvec(&MeshMsg::Trust(e)).unwrap();
            assert_eq!(&bytes[..2], [4, index], "MeshMsg::Trust(..) wire prefix moved");
        }

        /// The `TrustEntry` enum exactly as v4 peers know it (no Passkey/PasskeyLink).
        #[derive(serde::Deserialize)]
        enum LegacyV4TrustEntry {
            #[allow(dead_code)]
            Genesis { founder: [u8; 32], sig: Vec<u8> },
            #[allow(dead_code)]
            Grant { device: [u8; 32], role: Role, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
            #[allow(dead_code)]
            Revoke { device: [u8; 32], by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
        }

        /// The mesh wire enum exactly as v4 peers know it.
        #[derive(serde::Deserialize)]
        enum LegacyV4MeshMsg {
            #[allow(dead_code)]
            Sync(SyncMsg),
            #[allow(dead_code)]
            Presence { id: [u8; 32], neighbors: Vec<[u8; 32]> },
            #[allow(dead_code)]
            Chunk { id: u64, index: u32, total: u32, bytes: Vec<u8> },
            #[allow(dead_code)]
            Version { id: [u8; 32], proto: u32 },
            #[allow(dead_code)]
            Trust(LegacyV4TrustEntry),
        }

        let reg = k.register_passkey(cred, Role::Admin, [0; 16]);
        for e in [reg, link] {
            let bytes = postcard::to_allocvec(&MeshMsg::Trust(e)).unwrap();
            assert!(
                postcard::from_bytes::<LegacyV4MeshMsg>(&bytes).is_err(),
                "v4 peers must reject (and thus skip) passkey entries",
            );
        }

        // Sanity check: the legacy enum matches on an entry it does know.
        let bytes = postcard::to_allocvec(&MeshMsg::Trust(k.genesis())).unwrap();
        assert!(postcard::from_bytes::<LegacyV4MeshMsg>(&bytes).is_ok());
    }

    /// Protocol v7: one APPENDED `TrustEntry` variant (`Access`), carried in
    /// `MeshMsg::Trust`. Pin its postcard discriminant and `AccessMode`'s, and prove a v6
    /// peer — which doesn't know about `Access` — fails to decode (and thus skips) a
    /// `Trust` frame carrying one.
    #[test]
    fn access_entry_and_mode_indexes_pinned_and_v6_peers_skip_them() {
        use crate::security::epoch::AccessMode;
        use crate::security::identity::{DeviceKey, Role};
        use crate::security::passkey::{PasskeyAssertion, PasskeyCredential};

        assert_eq!(postcard::to_allocvec(&AccessMode::LinkEditor).unwrap(), vec![0]);
        assert_eq!(postcard::to_allocvec(&AccessMode::LinkViewer).unwrap(), vec![1]);
        assert_eq!(postcard::to_allocvec(&AccessMode::Restricted).unwrap(), vec![2]);

        let k = DeviceKey::from_seed(&[7u8; 32]);
        let access = k.set_access(AccessMode::LinkViewer, 1, [0; 16]);
        let bytes = postcard::to_allocvec(&access).unwrap();
        assert_eq!(bytes[0], 5, "TrustEntry::Access variant index moved");
        let mesh_bytes = postcard::to_allocvec(&MeshMsg::Trust(access)).unwrap();
        assert_eq!(&mesh_bytes[..2], [4, 5], "MeshMsg::Trust(Access) wire prefix moved");

        /// The `TrustEntry` enum exactly as v6 peers know it (no Access).
        #[derive(serde::Deserialize)]
        enum LegacyV6TrustEntry {
            #[allow(dead_code)]
            Genesis { founder: [u8; 32], sig: Vec<u8> },
            #[allow(dead_code)]
            Grant { device: [u8; 32], role: Role, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
            #[allow(dead_code)]
            Revoke { device: [u8; 32], by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
            #[allow(dead_code)]
            Passkey { cred: PasskeyCredential, role: Role, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
            #[allow(dead_code)]
            PasskeyLink { device: [u8; 32], cred_id: Vec<u8>, nonce: [u8; 16], assertion: PasskeyAssertion },
        }

        assert!(postcard::from_bytes::<LegacyV6TrustEntry>(&bytes).is_err(), "v6 peers must skip Access entries");

        // Sanity check: the legacy enum matches on an entry it does know.
        let genesis_bytes = postcard::to_allocvec(&k.genesis()).unwrap();
        assert!(postcard::from_bytes::<LegacyV6TrustEntry>(&genesis_bytes).is_ok());
    }

    /// `MeshMsg::AuthComplete` (index 9, pinned above) is APPENDED: a peer built before it
    /// fails to decode the frame, and every driver skips a frame that won't decode, so an
    /// older peer ignores it (and, never sending it, counts for a joiner's claim only as the
    /// link's host). The same goes for `MeshMsg::AuthCompleteRequest` (index 10), which
    /// such a peer never answers.
    #[test]
    fn peers_before_auth_complete_skip_it() {
        use crate::security::identity::{DeviceKey, SignedWrite};

        /// The mesh wire enum exactly as peers before `AuthComplete` know it.
        #[derive(serde::Deserialize)]
        enum LegacyMeshMsg {
            #[allow(dead_code)]
            Sync(SyncMsg),
            #[allow(dead_code)]
            Presence { id: [u8; 32], neighbors: Vec<[u8; 32]> },
            #[allow(dead_code)]
            Chunk { id: u64, index: u32, total: u32, bytes: Vec<u8> },
            #[allow(dead_code)]
            Version { id: [u8; 32], proto: u32 },
            #[allow(dead_code)]
            Trust(crate::security::identity::TrustEntry),
            #[allow(dead_code)]
            SignedSync(SignedWrite),
            #[allow(dead_code)]
            Request(crate::security::onboard::JoinRequest),
            #[allow(dead_code)]
            Epoch(crate::security::epoch::EpochAnnounce),
            #[allow(dead_code)]
            Sealed(crate::security::epoch::SealedMsg),
        }

        let k = DeviceKey::from_seed(&[8u8; 32]);
        for founder in [None, Some(k.id())] {
            let bytes = postcard::to_allocvec(&MeshMsg::AuthComplete { id: [1; 32], founder }).unwrap();
            assert!(postcard::from_bytes::<LegacyMeshMsg>(&bytes).is_err(), "older peers must skip AuthComplete");
            assert!(MeshAssembler::new().feed(&bytes).is_some(), "a current peer reads it");
        }
        let bytes = postcard::to_allocvec(&MeshMsg::AuthCompleteRequest).unwrap();
        assert!(postcard::from_bytes::<LegacyMeshMsg>(&bytes).is_err(), "older peers must skip AuthCompleteRequest");
        assert!(MeshAssembler::new().feed(&bytes).is_some(), "a current peer reads it");
        // Sanity check: the legacy enum reads a frame it does know.
        let bytes = postcard::to_allocvec(&MeshMsg::Trust(k.genesis())).unwrap();
        assert!(postcard::from_bytes::<LegacyMeshMsg>(&bytes).is_ok());
    }

    /// Protocol v8: APPENDED `TrustEntry::BoundGenesis` (index 6) and `MeshMsg::ClaimDelegation`
    /// (index 11). Pin their discriminants and prove a v7 peer skips them cleanly while still
    /// decoding all v7 frames on legacy boards.
    #[test]
    fn v8_bound_genesis_and_claim_delegation_pinned_and_v7_peers_skip_them() {
        use crate::security::epoch::AccessMode;
        use crate::security::identity::{DeviceKey, Role};
        use crate::security::passkey::{PasskeyAssertion, PasskeyCredential};

        let creator = DeviceKey::from_seed(&[9u8; 32]);
        let delegate = DeviceKey::from_seed(&[10u8; 32]);
        let topic = [0xab; 32];
        let delegation = creator.delegate_claim(&topic, delegate.id(), [7; 16]);
        let bound_genesis = delegate.bound_genesis(&topic, Some(delegation.clone()));

        let bound_genesis_bytes = postcard::to_allocvec(&bound_genesis).unwrap();
        assert_eq!(bound_genesis_bytes[0], 6, "TrustEntry::BoundGenesis variant index moved");
        let mesh_bound_genesis_bytes = postcard::to_allocvec(&MeshMsg::Trust(bound_genesis)).unwrap();
        assert_eq!(&mesh_bound_genesis_bytes[..2], [4, 6], "MeshMsg::Trust(BoundGenesis) wire prefix moved");

        let mesh_delegation_bytes = postcard::to_allocvec(&MeshMsg::ClaimDelegation(delegation)).unwrap();
        assert_eq!(mesh_delegation_bytes[0], 11, "MeshMsg::ClaimDelegation variant index moved");

        #[derive(serde::Deserialize)]
        enum LegacyV7TrustEntry {
            #[allow(dead_code)]
            Genesis { founder: [u8; 32], sig: Vec<u8> },
            #[allow(dead_code)]
            Grant { device: [u8; 32], role: Role, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
            #[allow(dead_code)]
            Revoke { device: [u8; 32], by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
            #[allow(dead_code)]
            Passkey { cred: PasskeyCredential, role: Role, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
            #[allow(dead_code)]
            PasskeyLink { device: [u8; 32], cred_id: Vec<u8>, nonce: [u8; 16], assertion: PasskeyAssertion },
            #[allow(dead_code)]
            Access { mode: AccessMode, clock: u64, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
        }

        #[derive(serde::Deserialize)]
        enum LegacyV7MeshMsg {
            #[allow(dead_code)]
            Sync(SyncMsg),
            #[allow(dead_code)]
            Presence { id: [u8; 32], neighbors: Vec<[u8; 32]> },
            #[allow(dead_code)]
            Chunk { id: u64, index: u32, total: u32, bytes: Vec<u8> },
            #[allow(dead_code)]
            Version { id: [u8; 32], proto: u32 },
            #[allow(dead_code)]
            Trust(LegacyV7TrustEntry),
            #[allow(dead_code)]
            SignedSync(crate::security::identity::SignedWrite),
            #[allow(dead_code)]
            Request(crate::security::onboard::JoinRequest),
            #[allow(dead_code)]
            Epoch(crate::security::epoch::EpochAnnounce),
            #[allow(dead_code)]
            Sealed(crate::security::epoch::SealedMsg),
            #[allow(dead_code)]
            AuthComplete { id: [u8; 32], founder: Option<[u8; 32]> },
            #[allow(dead_code)]
            AuthCompleteRequest,
        }

        assert!(postcard::from_bytes::<LegacyV7TrustEntry>(&bound_genesis_bytes).is_err());
        assert!(postcard::from_bytes::<LegacyV7MeshMsg>(&mesh_bound_genesis_bytes).is_err());
        assert!(postcard::from_bytes::<LegacyV7MeshMsg>(&mesh_delegation_bytes).is_err());

        // v7 peers still decode all v7 frames cleanly from a v8 peer on a legacy board.
        for msg in [
            MeshMsg::Trust(creator.genesis()),
            MeshMsg::Trust(creator.set_access(AccessMode::LinkViewer, 1, [0; 16])),
            MeshMsg::AuthComplete { id: [1; 32], founder: Some(creator.id()) },
            MeshMsg::Sync(SyncMsg::Hello { versions: vec![], lww_versions: vec![] }),
        ] {
            let bytes = postcard::to_allocvec(&msg).unwrap();
            assert!(postcard::from_bytes::<LegacyV7MeshMsg>(&bytes).is_ok());
        }
    }

    /// Pin all 13 `MeshMsg` variant indexes (0..=12, including v8 `ClaimDelegation` = 11 and v9 `InboxOverflow` = 12).
    #[test]
    fn mesh_msg_variant_indexes_are_pinned() {
        use crate::security::identity::{DeviceKey, SignedWrite};
        let k = DeviceKey::from_seed(&[5u8; 32]);
        let cases: Vec<(MeshMsg, u8)> = vec![
            (MeshMsg::Sync(SyncMsg::Resync { path: "p".into() }), 0),
            (MeshMsg::Presence { id: [0; 32], neighbors: vec![] }, 1),
            (MeshMsg::Chunk { id: 1, index: 0, total: 2, bytes: vec![9] }, 2),
            (MeshMsg::Version { id: [0; 32], proto: 1 }, 3),
            (MeshMsg::Trust(k.genesis()), 4),
            (MeshMsg::SignedSync(SignedWrite { author: [0; 32], sig: vec![], payload: vec![] }), 5),
            (MeshMsg::Request(crate::security::onboard::JoinRequest::create(&k, "x")), 6),
            (MeshMsg::Epoch(crate::security::epoch::EpochAnnounce::create(&k, 1, [0; 8], vec![])), 7),
            (MeshMsg::Sealed(crate::security::epoch::SealedMsg { seq: 1, id: [0; 8], body: vec![] }), 8),
            (MeshMsg::AuthComplete { id: [0; 32], founder: None }, 9),
            (MeshMsg::AuthCompleteRequest, 10),
            (MeshMsg::ClaimDelegation(k.delegate_claim(&[1; 32], [2; 32], [3; 16])), 11),
            (sign_inbox_overflow(&k, &[1; 32]), 12),
        ];
        for (msg, index) in cases {
            let bytes = postcard::to_allocvec(&msg).unwrap();
            assert_eq!(bytes[0], index, "MeshMsg variant index moved");
        }
    }

    /// Pin all 8 `TrustEntry` variant indexes (0..=7, including v8 `BoundGenesis` = 6 and v9 `Server` = 7).
    #[test]
    fn trust_entry_variant_indexes_are_pinned() {
        use crate::security::epoch::AccessMode;
        use crate::security::identity::{DeviceKey, Role, ServerSpec, TrustEntry};
        use crate::security::passkey::{PasskeyAssertion, PasskeyCredential, ALG_ES256};
        let k = DeviceKey::from_seed(&[7u8; 32]);
        let cred = PasskeyCredential { id: vec![1; 16], alg: ALG_ES256, public_key: vec![4; 65], rp_id: "localhost".into() };
        let link = TrustEntry::PasskeyLink {
            device: [2; 32],
            cred_id: vec![1; 16],
            nonce: [3; 16],
            assertion: PasskeyAssertion {
                authenticator_data: vec![0; 37],
                client_data_json: b"{}".to_vec(),
                signature: vec![1],
            },
        };
        let spec = ServerSpec {
            wake_url: "https://wake.example.com/wake".into(),
            head_base_url: Some("https://heads.example.com".into()),
            endpoint_id: [9; 32],
            device_id: [8; 32],
        };
        let cases: Vec<(TrustEntry, u8)> = vec![
            (k.genesis(), 0),
            (k.grant([1; 32], Role::Member, [0; 16]), 1),
            (k.revoke([1; 32], [0; 16]), 2),
            (k.register_passkey(cred, Role::Admin, [0; 16]), 3),
            (link, 4),
            (k.set_access(AccessMode::LinkViewer, 1, [0; 16]), 5),
            (k.bound_genesis(&[1; 32], None), 6),
            (k.set_server(&[1; 32], Some(spec), 1, [0; 16]), 7),
        ];
        for (e, index) in cases {
            assert_eq!(postcard::to_allocvec(&e).unwrap()[0], index, "TrustEntry variant index moved");
            let mesh_bytes = postcard::to_allocvec(&MeshMsg::Trust(e)).unwrap();
            assert_eq!(&mesh_bytes[..2], [4, index], "MeshMsg::Trust(..) wire prefix moved");
        }
    }
    /// Protocol v9: APPENDED `TrustEntry::Server` (index 7) and `MeshMsg::InboxOverflow` (index 12).
    /// Prove a v8 decoder skips both cleanly while decoding v8 frames, and test `sign_inbox_overflow` / `verify_inbox_overflow`.
    #[test]
    fn v8_decoder_rejects_v9_variants_cleanly() {
        use crate::security::epoch::AccessMode;
        use crate::security::identity::{BoardBinding, ClaimDelegation, DeviceKey, Role, ServerSpec, TrustLog};
        use crate::security::passkey::{PasskeyAssertion, PasskeyCredential};

        #[derive(serde::Deserialize)]
        enum LegacyV8TrustEntry {
            #[allow(dead_code)]
            Genesis { founder: [u8; 32], sig: Vec<u8> },
            #[allow(dead_code)]
            Grant { device: [u8; 32], role: Role, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
            #[allow(dead_code)]
            Revoke { device: [u8; 32], by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
            #[allow(dead_code)]
            Passkey { cred: PasskeyCredential, role: Role, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
            #[allow(dead_code)]
            PasskeyLink { device: [u8; 32], cred_id: Vec<u8>, nonce: [u8; 16], assertion: PasskeyAssertion },
            #[allow(dead_code)]
            Access { mode: AccessMode, clock: u64, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
            #[allow(dead_code)]
            BoundGenesis { founder: [u8; 32], delegation: Option<ClaimDelegation>, sig: Vec<u8> },
        }

        #[derive(serde::Deserialize)]
        enum LegacyV8MeshMsg {
            #[allow(dead_code)]
            Sync(SyncMsg),
            #[allow(dead_code)]
            Presence { id: [u8; 32], neighbors: Vec<[u8; 32]> },
            #[allow(dead_code)]
            Chunk { id: u64, index: u32, total: u32, bytes: Vec<u8> },
            #[allow(dead_code)]
            Version { id: [u8; 32], proto: u32 },
            #[allow(dead_code)]
            Trust(LegacyV8TrustEntry),
            #[allow(dead_code)]
            SignedSync(crate::security::identity::SignedWrite),
            #[allow(dead_code)]
            Request(crate::security::onboard::JoinRequest),
            #[allow(dead_code)]
            Epoch(crate::security::epoch::EpochAnnounce),
            #[allow(dead_code)]
            Sealed(crate::security::epoch::SealedMsg),
            #[allow(dead_code)]
            AuthComplete { id: [u8; 32], founder: Option<[u8; 32]> },
            #[allow(dead_code)]
            AuthCompleteRequest,
            #[allow(dead_code)]
            ClaimDelegation(ClaimDelegation),
        }

        let founder = DeviceKey::from_seed(&[11u8; 32]);
        let srv = DeviceKey::from_seed(&[12u8; 32]);
        let topic = [0x55; 32];
        let spec = ServerSpec {
            wake_url: "https://wake.example.com/wake".into(),
            head_base_url: None,
            endpoint_id: [1; 32],
            device_id: srv.id(),
        };
        let server_entry = founder.set_server(&topic, Some(spec), 1, [2; 16]);
        let server_bytes = postcard::to_allocvec(&server_entry).unwrap();
        let mesh_server_bytes = postcard::to_allocvec(&MeshMsg::Trust(server_entry)).unwrap();
        let overflow_msg = sign_inbox_overflow(&srv, &topic);
        let overflow_bytes = postcard::to_allocvec(&overflow_msg).unwrap();

        assert!(postcard::from_bytes::<LegacyV8TrustEntry>(&server_bytes).is_err());
        assert!(postcard::from_bytes::<LegacyV8MeshMsg>(&mesh_server_bytes).is_err());
        assert!(postcard::from_bytes::<LegacyV8MeshMsg>(&overflow_bytes).is_err());

        // Sanity: v8 still decodes v8 frames.
        let bound_bytes = postcard::to_allocvec(&MeshMsg::Trust(founder.bound_genesis(&topic, None))).unwrap();
        assert!(postcard::from_bytes::<LegacyV8MeshMsg>(&bound_bytes).is_ok());

        // Verify sign_inbox_overflow / verify_inbox_overflow authorization + board scoping.
        let mut trust = TrustLog::new();
        trust.set_board(BoardBinding::legacy(topic));
        trust.apply(founder.genesis());
        if let MeshMsg::InboxOverflow { by, sig } = overflow_msg {
            assert!(!verify_inbox_overflow(&topic, &by, &sig, &trust), "unauthorized device rejected");
            trust.apply(founder.grant(srv.id(), Role::Member, [3; 16]));
            assert!(verify_inbox_overflow(&topic, &by, &sig, &trust), "authorized member verifies");
            assert!(!verify_inbox_overflow(&[0x99; 32], &by, &sig, &trust), "wrong board rejected");
            trust.apply(founder.revoke(srv.id(), [4; 16]));
            assert!(!verify_inbox_overflow(&topic, &by, &sig, &trust), "revoked member rejected");
        } else {
            panic!("expected InboxOverflow");
        }
    }

    /// A peer answers each neighbor's `AuthCompleteRequest` at most once per
    /// `AUTH_COMPLETE_ANSWER_MS`, so a waiting browser that asks every
    /// `AUTH_COMPLETE_REQUEST_MS` always gets an answer.
    #[test]
    fn auth_complete_answers_once_per_window_per_neighbor() {
        let mut answers = AuthCompleteAnswers::default();
        let (a, b) = ([1; 32], [2; 32]);
        assert!(answers.due(a, 1_000));
        assert!(!answers.due(a, 1_000 + AUTH_COMPLETE_ANSWER_MS - 1), "asked again too soon");
        assert!(answers.due(b, 1_500), "another neighbor has its own window");
        assert!(answers.due(a, 1_000 + AUTH_COMPLETE_ANSWER_MS));
        assert!(answers.due(b, 1_500 + AUTH_COMPLETE_REQUEST_MS), "an honest asker's next request");
    }

    /// The mismatch detector: an announced different version flags once;
    /// presence-without-announcement flags v0 on the second strike OR after
    /// the grace period; matching versions never flag; an announcement clears
    /// suspicion.
    #[test]
    fn version_monitor_flags_mismatches_and_v0_peers() {
        let mut m = VersionMonitor::new();
        let (a, b, c) = ([1u8; 32], [2u8; 32], [3u8; 32]);

        // Matching version: never flagged.
        assert!(m.on_version(a, PROTOCOL_VERSION).is_none());
        assert!(m.on_presence(a, 0).is_none() && m.on_presence(a, 0).is_none());

        // Different version: flagged exactly once.
        assert_eq!(m.on_version(b, 99), Some(PeerVersion { id: b, proto: 99 }));
        assert!(m.on_version(b, 99).is_none(), "flag once");

        // Presence-only peer: first strike tolerated (reordering), second flags v0.
        assert!(m.on_presence(c, 0).is_none());
        assert_eq!(m.on_presence(c, 1), Some(PeerVersion { id: c, proto: 0 }));
        assert!(m.on_presence(c, 2).is_none(), "flag once");

        assert_eq!(
            m.mismatched(),
            vec![PeerVersion { id: b, proto: 99 }, PeerVersion { id: c, proto: 0 }],
        );
        assert_eq!(m.peers().len(), 3);

        // A late announcement upgrades a suspect before the second strike.
        let mut m2 = VersionMonitor::new();
        assert!(m2.on_presence(a, 0).is_none());
        assert!(m2.on_version(a, PROTOCOL_VERSION).is_none());
        assert!(m2.on_presence(a, 1).is_none(), "announced peer never strikes");
        assert!(m2.mismatched().is_empty());
    }

    /// A quiet two-peer mesh sees only ONE presence from an old host — the
    /// grace tick must still flag it, and must not flag inside the grace.
    #[test]
    fn version_monitor_grace_tick_flags_quiet_v0_peer() {
        let mut m = VersionMonitor::new();
        let old = [7u8; 32];
        assert!(m.on_presence(old, 1_000).is_none(), "single presence: not yet");
        assert!(m.tick(1_000 + VERSION_GRACE_MS - 1).is_empty(), "inside grace");
        assert_eq!(
            m.tick(1_000 + VERSION_GRACE_MS),
            vec![PeerVersion { id: old, proto: 0 }],
            "grace expiry flags the quiet pre-versioning peer",
        );
        assert!(m.tick(1_000 + 2 * VERSION_GRACE_MS).is_empty(), "flag once");

        // An announcement inside the grace prevents the flag entirely.
        let mut m2 = VersionMonitor::new();
        let new = [8u8; 32];
        assert!(m2.on_presence(new, 1_000).is_none());
        assert!(m2.on_version(new, PROTOCOL_VERSION).is_none());
        assert!(m2.tick(1_000 + 2 * VERSION_GRACE_MS).is_empty(), "announced in time");
    }

    /// The text/LWW `Syncer` ignores the strategy channel: no persist, no reply.
    #[test]
    fn syncer_ignores_strategy_channel_messages() {
        let mut s = Syncer::new("a");
        s.local_text("note.md", "hi\n");
        let (persist, replies) =
            s.apply(SyncMsg::StratAdvert { path: "x.bin".into(), sv: vec![], reply: true });
        assert!(persist.is_none() && replies.is_empty());
        let (persist, replies) =
            s.apply(SyncMsg::StratDelta { path: "x.bin".into(), bytes: vec![1] });
        assert!(persist.is_none() && replies.is_empty());
        let (persist, replies) =
            s.apply(SyncMsg::StratDelete { path: "x.bin".into(), ids: vec![1], seen: vec![] });
        assert!(persist.is_none() && replies.is_empty());
    }
}

#[cfg(test)]
mod chunking {
    use super::*;

    fn big_sync_msg() -> MeshMsg {
        // ~20 KiB of low-compressibility payload rides an Lww so the encoded
        // frame decisively exceeds one chunk.
        let mut bytes = Vec::with_capacity(20_000);
        let mut x: u32 = 0x1234_5678;
        for _ in 0..20_000 {
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            bytes.push((x >> 24) as u8);
        }
        MeshMsg::Sync(SyncMsg::Lww { path: "big.bin".into(), version: 9, bytes })
    }

    #[test]
    fn small_messages_stay_plain_frames() {
        let msg = MeshMsg::Sync(SyncMsg::Resync { path: "p".into() });
        let frames = encode_mesh_frames(&msg);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0], postcard::to_allocvec(&msg).unwrap(), "byte-identical to plain");
        assert!(matches!(
            MeshAssembler::new().feed(&frames[0]),
            Some(MeshMsg::Sync(SyncMsg::Resync { .. }))
        ));
    }

    #[test]
    fn big_message_chunks_under_the_limit_and_reassembles() {
        let msg = big_sync_msg();
        let frames = encode_mesh_frames(&msg);
        assert!(frames.len() > 1, "a 20 KiB message must chunk");
        for f in &frames {
            assert!(f.len() <= 4096, "every frame under iroh-gossip's default: {}", f.len());
        }
        let mut asm = MeshAssembler::new();
        let mut out = None;
        for f in &frames {
            let got = asm.feed(f);
            assert!(out.is_none() || got.is_none(), "completes exactly once");
            out = out.or(got);
        }
        match out.expect("reassembled") {
            MeshMsg::Sync(SyncMsg::Lww { path, version, bytes }) => {
                assert_eq!((path.as_str(), version, bytes.len()), ("big.bin", 9, 20_000));
            }
            _ => panic!("wrong message out"),
        }
    }

    #[test]
    fn out_of_order_and_interleaved_senders_reassemble() {
        let a = big_sync_msg();
        let b = MeshMsg::Sync(SyncMsg::Lww {
            path: "other.bin".into(),
            version: 1,
            bytes: vec![0xAB; 10_000],
        });
        let (mut fa, fb) = (encode_mesh_frames(&a), encode_mesh_frames(&b));
        fa.reverse(); // out of order
        let mut asm = MeshAssembler::new();
        let mut done = 0;
        // Interleave the two chunk streams.
        let mut it_a = fa.iter();
        let mut it_b = fb.iter();
        loop {
            let (na, nb) = (it_a.next(), it_b.next());
            for f in [na, nb].into_iter().flatten() {
                if asm.feed(f).is_some() {
                    done += 1;
                }
            }
            if na.is_none() && nb.is_none() {
                break;
            }
        }
        assert_eq!(done, 2, "both interleaved messages reassemble");
    }

    #[test]
    fn duplicate_chunks_and_rebroadcasts_are_idempotent() {
        let frames = encode_mesh_frames(&big_sync_msg());
        let mut asm = MeshAssembler::new();
        // Feed the first chunk twice, then the rest — still completes once.
        assert!(asm.feed(&frames[0]).is_none());
        assert!(asm.feed(&frames[0]).is_none());
        let mut out = 0;
        for f in &frames[1..] {
            if asm.feed(f).is_some() {
                out += 1;
            }
        }
        assert_eq!(out, 1);
        // A full re-broadcast (same content hash id) reassembles again fine.
        let mut again = 0;
        for f in &frames {
            if asm.feed(f).is_some() {
                again += 1;
            }
        }
        assert_eq!(again, 1, "re-broadcast reuses the id and still completes");
    }

    #[test]
    fn bogus_headers_and_junk_are_dropped() {
        let mut asm = MeshAssembler::new();
        assert!(asm.feed(b"\xff\xff\xff").is_none(), "junk frame");
        let zero = MeshMsg::Chunk { id: 1, index: 0, total: 0, bytes: vec![] };
        assert!(asm.feed(&postcard::to_allocvec(&zero).unwrap()).is_none(), "total=0");
        let huge = MeshMsg::Chunk { id: 2, index: 0, total: u32::MAX, bytes: vec![1] };
        assert!(asm.feed(&postcard::to_allocvec(&huge).unwrap()).is_none(), "total cap");
        let oob = MeshMsg::Chunk { id: 3, index: 5, total: 2, bytes: vec![1] };
        assert!(asm.feed(&postcard::to_allocvec(&oob).unwrap()).is_none(), "index >= total");
    }

    #[test]
    fn eviction_is_counted() {
        fn payload(i: usize) -> MeshMsg {
            let mut bytes = vec![0u8; 10_000];
            let mut x: u32 = 0x1234_5678 ^ i as u32;
            for b in &mut bytes {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *b = (x >> 24) as u8;
            }
            MeshMsg::Sync(SyncMsg::Lww { path: format!("f{i}.bin"), version: 1, bytes })
        }

        let messages: Vec<Vec<Vec<u8>>> = (0..65).map(|i| encode_mesh_frames(&payload(i))).collect();
        for frames in &messages {
            assert!(frames.len() > 1, "a 10 KB payload must chunk");
        }

        let mut asm = MeshAssembler::new();
        for frames in &messages {
            asm.feed(&frames[0]);
        }
        assert_eq!(asm.evictions(), 1);

        // Message #1 kept its slot — its remaining frames complete it. Checked
        // FIRST: completing it removes its slot from tracking, so it can't be
        // knocked out by the eviction that re-touching #0 below triggers.
        let mut completed1 = false;
        for f in &messages[1][1..] {
            if asm.feed(f).is_some() {
                completed1 = true;
            }
        }
        assert!(completed1, "message #1 still had its slot and completes");

        // Message #0's slot was evicted — its remaining frames can't complete it.
        let mut completed0 = false;
        for f in &messages[0][1..] {
            if asm.feed(f).is_some() {
                completed0 = true;
            }
        }
        assert!(!completed0, "an evicted message cannot be completed by its remaining frames");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drive a message into `dst`, persisting + forwarding replies until quiescent.
    /// Returns the last persisted bytes for `path`, if any.
    fn deliver(dst: &mut Syncer, src_to_dst: SyncMsg) -> Vec<SyncMsg> {
        let (_, replies) = dst.apply(src_to_dst);
        replies
    }

    #[test]
    fn first_edit_transfers_then_edits_are_small_deltas() {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");

        // High-entropy content so the "full" encode doesn't just compress away
        // (the encoder compresses content, which would mask the delta size).
        let mut big = String::with_capacity(4000);
        let mut x: u32 = 0x9e3779b9;
        for _ in 0..4000 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            big.push(char::from(33 + (x % 94) as u8));
        }

        // First edit: peer has nothing, so the delta carries the whole doc.
        let m1 = a.local_text("note.md", &big).unwrap();
        let first_len = match &m1 {
            SyncMsg::TextDelta { ops, .. } => ops.len(),
            _ => panic!("expected delta"),
        };
        assert_eq!(b.apply(m1).0.unwrap().1, big.as_bytes());

        // A second small edit AFTER the peer is caught up must ship a tiny delta,
        // not the whole 4000-char document again.
        let m2 = a.local_text("note.md", &(big.clone() + "Y")).unwrap();
        let second_len = match &m2 {
            SyncMsg::TextDelta { ops, .. } => ops.len(),
            _ => panic!("expected delta"),
        };
        assert!(
            second_len < first_len / 10,
            "steady-state edit should be a small delta: {second_len} vs first {first_len}",
        );
        assert_eq!(b.apply(m2).0.unwrap().1, (big + "Y").into_bytes());
    }

    #[test]
    fn duplicate_delta_persists_nothing() {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        let m = a.local_text("note.md", "hello").unwrap();
        let bytes = postcard::to_allocvec(&m).unwrap();
        let dup: SyncMsg = postcard::from_bytes(&bytes).unwrap();

        let (persisted, _) = b.apply(m);
        assert!(persisted.is_some());
        let g = b.generation();

        let (persisted, replies) = b.apply(dup);
        assert_eq!(persisted, None);
        assert!(replies.is_empty());
        assert_eq!(b.generation(), g, "a duplicate delta does not bump generation");
    }

    #[test]
    fn concurrent_edits_converge() {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        // Shared base.
        let m = a.local_text("index.md", "# B\n\n- Todo\n").unwrap();
        b.apply(m);

        // Concurrent edits from the same base.
        let ma = a.local_text("index.md", "# B\n\n- Todo\n- A\n").unwrap();
        let mb = b.local_text("index.md", "# B\n\n- Todo\n- Bee\n").unwrap();
        let on_b = b.apply(ma).0.unwrap().1;
        let on_a = a.apply(mb).0.unwrap().1;
        assert_eq!(on_a, on_b, "concurrent edits converge");
    }

    #[test]
    fn hello_transfers_existing_tree_to_a_fresh_peer() {
        // A already has a tree; B connects fresh and must receive it via the
        // version-vector handshake (no edit needed).
        let mut a = Syncer::new("a");
        a.local_text("note.md", "# existing note\n");

        let mut b = Syncer::new("b");
        // B says hello (empty) → A replies with the deltas B lacks.
        let replies = deliver(&mut a, b.hello());
        assert_eq!(replies.len(), 1, "A offers its one doc");
        let (persisted, _) = b.apply(replies.into_iter().next().unwrap());
        assert_eq!(persisted.unwrap().1, b"# existing note\n");
    }

    #[test]
    fn reconnect_replays_only_the_gap() {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        b.apply(a.local_text("note.md", "line 1\n").unwrap()); // synced

        // "Disconnect": A makes several edits B never sees.
        a.local_text("note.md", "line 1\nline 2\n");
        a.local_text("note.md", "line 1\nline 2\nline 3\n");
        let full = a.docs.get("note.md").unwrap().encode_full().len();

        // Reconnect: B advertises its (stale) version vector; A replies with only
        // the ops since then — smaller than the whole history.
        let replies = deliver(&mut a, b.hello());
        let gap = match &replies[0] {
            SyncMsg::TextDelta { ops, .. } => ops.len(),
            _ => panic!(),
        };
        assert!(gap < full, "reconnect ships only the gap ({gap}) not full ({full})");
        b.apply(replies.into_iter().next().unwrap());
        assert_eq!(
            b.docs.get("note.md").unwrap().content(),
            "line 1\nline 2\nline 3\n",
            "B caught up to A after reconnect",
        );
    }

    #[test]
    fn lww_newest_wins() {
        let mut b = Syncer::new("b");
        let mut a = Syncer::new("a");
        let newer = a.local_lww("state.bin", b"new".to_vec(), 1000);
        assert_eq!(b.apply(newer).0.unwrap().1, b"new");
        let stale = SyncMsg::Lww { path: "state.bin".into(), version: 1, bytes: b"old".to_vec() };
        assert!(b.apply(stale).0.is_none(), "stale LWW ignored");
    }

    #[test]
    fn hello_transfers_existing_lww_to_a_fresh_peer() {
        // A already holds a structural file; B joins fresh over the point-to-point
        // handshake and must receive it through hello/apply alone — no re-touch.
        let mut a = Syncer::new("a");
        a.local_lww("tickets/tk_1/meta.toml", b"column = \"Doing\"\n".to_vec(), 1000);

        let mut b = Syncer::new("b");
        let replies = deliver(&mut a, b.hello());
        assert_eq!(replies.len(), 1, "A offers its one LWW file");
        let (persisted, more) = b.apply(replies.into_iter().next().unwrap());
        assert_eq!(persisted.unwrap().1, b"column = \"Doing\"\n");
        assert!(more.is_empty(), "applying an Lww never produces replies (no storm)");
    }

    #[test]
    fn hello_updates_stale_lww_peer() {
        // B holds an old version of meta.toml; A's is newer. B's hello advertises
        // its version, so A ships only the fresher payload and B adopts it.
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        b.apply(a.local_lww("meta.toml", b"column = \"Todo\"\n".to_vec(), 1000));
        a.local_lww("meta.toml", b"column = \"Done\"\n".to_vec(), 2000); // B never sees this

        let replies = deliver(&mut a, b.hello());
        assert_eq!(replies.len(), 1, "A ships the newer LWW payload");
        let (persisted, _) = b.apply(replies.into_iter().next().unwrap());
        assert_eq!(persisted.unwrap().1, b"column = \"Done\"\n", "stale peer caught up");
    }

    #[test]
    fn hello_never_clobbers_newer_local_lww() {
        // B's local meta.toml is NEWER than A's. Neither direction of the
        // handshake may regress it — and A must end up adopting B's.
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        b.apply(a.local_lww("meta.toml", b"old\n".to_vec(), 1000)); // shared base
        b.local_lww("meta.toml", b"newer on B\n".to_vec(), 2000);

        // B hello → A: A's copy is not newer than B's advertised version, so A
        // sends nothing for it.
        let from_a = deliver(&mut a, b.hello());
        assert!(from_a.is_empty(), "A must not ship an LWW the peer already beats");

        // A hello → B: B ships its newer copy back; A adopts it. Even if an older
        // payload did arrive, apply(Lww) drops it — assert that too.
        let from_b = deliver(&mut b, a.hello());
        assert_eq!(from_b.len(), 1, "B offers its newer copy");
        let (persisted, _) = a.apply(from_b.into_iter().next().unwrap());
        assert_eq!(persisted.unwrap().1, b"newer on B\n", "A converges to B's newer file");
        let stale = SyncMsg::Lww { path: "meta.toml".into(), version: 1500, bytes: b"stale\n".to_vec() };
        assert!(b.apply(stale).0.is_none(), "an older payload never regresses B");
        assert_eq!(b.lww["meta.toml"].1, b"newer on B\n");
    }

    #[test]
    fn full_state_catches_up_text_and_lww() {
        // A fresh mesh neighbor is caught up with both the text docs AND the LWW
        // structural (LWW) files via full_state.
        let mut a = Syncer::new("a");
        a.local_text("notes/x/doc.md", "# hi\n");
        a.local_lww("notes/x/state.bin", b"state=doing\n".to_vec(), 1000);

        let mut b = Syncer::new("b");
        for m in a.full_state() {
            b.apply(m);
        }
        assert_eq!(b.docs["notes/x/doc.md"].content(), "# hi\n");
        assert_eq!(
            b.lww.get("notes/x/state.bin").map(|(_, by)| by.as_slice()),
            Some(&b"state=doing\n"[..]),
            "neighbor caught up the LWW meta too",
        );
    }

    #[test]
    fn gapped_delta_triggers_resync_and_recovers() {
        use crate::file_types::text::EgWalkerText;

        // Craft a delta that skips an ancestor (as a lost message would): edit 2's
        // ops without edit 1. `src` (a full syncer) will answer the resync.
        let mut probe = EgWalkerText::new("s");
        probe.edit_to("one\n");
        let v1 = probe.version();
        probe.edit_to("one\ntwo\n");
        let gapped = SyncMsg::TextDelta {
            path: "note.md".into(),
            ops: probe.encode_delta(&v1), // parent (edit 1) is missing
            vv: probe.version_vector(),
            origin: probe.origin(),
        };

        let mut src = Syncer::new("s");
        src.local_text("note.md", "one\n");
        src.local_text("note.md", "one\ntwo\n");

        // A fresh peer can't apply the gapped delta → asks for a resync.
        let mut dst = Syncer::new("d");
        let (persist, replies) = dst.apply(gapped);
        assert!(persist.is_none());
        assert!(
            matches!(replies.as_slice(), [SyncMsg::Resync { .. }]),
            "a gapped delta must trigger a resync request",
        );

        // A second un-appliable delta while awaiting the resync must NOT ask again.
        let (_, again) = dst.apply(SyncMsg::TextDelta {
            path: "note.md".into(),
            ops: probe.encode_delta(&v1),
            vv: probe.version_vector(),
            origin: probe.origin(),
        });
        assert!(again.is_empty(), "repeated gapped deltas are suppressed");

        // The source answers with full state → the peer recovers.
        let (_, full) = src.apply(replies.into_iter().next().unwrap());
        let (persist, _) = dst.apply(full.into_iter().next().unwrap());
        assert_eq!(persist.unwrap().1, b"one\ntwo\n", "peer recovered via full resync");
    }

    #[test]
    fn corrupt_full_state_parks_after_bounded_retries() {
        use crate::file_types::text::EgWalkerText;

        // A delta stream that never merges (a corrupt full state behaves the
        // same: merge returns false every time).
        let mut probe = EgWalkerText::new("s");
        probe.edit_to("one\n");
        let v1 = probe.version();
        probe.edit_to("one\ntwo\n");
        let bad = |probe: &EgWalkerText| SyncMsg::TextDelta {
            path: "note.md".into(),
            ops: probe.encode_delta(&v1),
            vv: probe.version_vector(),
            origin: probe.origin(),
        };

        let mut dst = Syncer::new("d");
        let (_, first) = dst.apply(bad(&probe));
        assert!(matches!(first.as_slice(), [SyncMsg::Resync { .. }]), "initial request");

        // Keep failing: the syncer re-asks a bounded number of times, then parks.
        let mut requests = 1;
        let mut fed = 0;
        while dst.parked_paths().is_empty() {
            let (_, r) = dst.apply(bad(&probe));
            if matches!(r.as_slice(), [SyncMsg::Resync { .. }]) {
                requests += 1;
            }
            fed += 1;
            assert!(fed < 32, "must park after the cap, not loop forever");
        }
        assert_eq!(requests, 3, "1 initial + 2 bounded retries, no more");
        assert_eq!(dst.parked_paths(), vec!["note.md".to_string()]);

        // Parked paths stay quiet — no further requests, still reported parked.
        let (_, after) = dst.apply(bad(&probe));
        assert!(after.is_empty(), "a parked path never re-requests");
        assert_eq!(dst.parked_paths(), vec!["note.md".to_string()]);
    }

    #[test]
    fn detached_text_drafts_park_after_bounded_resync_retries() {
        const PATH: &str = "note.md";
        let mut source = EgWalkerText::new("sender");
        source.edit_to("one\n");
        let first = source.version();
        source.edit_to("one\ntwo\n");
        let missing_parent = || SyncMsg::TextDelta {
            path: PATH.into(),
            ops: source.encode_delta(&first),
            vv: source.version_vector(),
            origin: source.origin(),
        };
        let mut receiver = Syncer::new("receiver");
        let mut rebirths = recovery::RebirthCounter::default();
        let cuts = BTreeMap::new();
        let park_at = MAX_RESYNC_REQUESTS * RESYNC_FAILURES_PER_RETRY;

        for attempt in 0..=park_at + 1 {
            let draft = receiver
                .draft_text_with_resync(
                    PATH,
                    VisibleBase::Missing,
                    DraftTextInput::Admitted(missing_parent()),
                    &cuts,
                    false,
                    [attempt; 16],
                    &mut rebirths,
                )
                .unwrap();
            let TextDraft::Unchanged { replies } = draft else { panic!("unmergeable delta must not be planned") };
            if attempt < park_at && attempt % RESYNC_FAILURES_PER_RETRY == 0 {
                assert!(matches!(replies.as_slice(), [SyncMsg::Resync { path }] if path == PATH));
            } else {
                assert!(replies.is_empty(), "attempt {attempt} must not re-ask");
            }
            assert_eq!(receiver.parked_paths().iter().any(|path| path == PATH), attempt >= park_at);
            assert!(receiver.durable(PATH).is_none(), "a detached draft cannot install text");
        }
    }

    #[test]
    fn copy_text_resync_transfers_only_the_requested_paths_budget() {
        const PATH: &str = "note.md";
        const OTHER: &str = "other.md";
        let mut cache = Syncer::new("cache");
        cache.local_text(PATH, "committed\n");
        let record = cache.durable(PATH).unwrap();
        let mut scratch = Syncer::new("scratch");
        scratch.import_committed_text(&record).unwrap();
        assert!(cache.merge_failed_should_request(OTHER));
        assert!(cache.merge_failed_should_request(PATH));
        assert!(!cache.merge_failed_should_request(PATH));

        scratch.copy_text_resync(PATH, &cache);
        assert!(!scratch.resync.contains_key(OTHER));
        assert!(scratch.merge_failed_should_request(PATH), "pending failure count carries over");
        assert_eq!(cache.resync[PATH].requests, 1, "copying does not change the source");

        for _ in 0..MAX_RESYNC_REQUESTS * RESYNC_FAILURES_PER_RETRY {
            scratch.merge_failed_should_request(PATH);
        }
        cache.copy_text_resync(PATH, &scratch);
        assert!(cache.parked.contains(PATH));
        assert!(!cache.resync.contains_key(PATH));
        assert!(!cache.merge_failed_should_request(PATH), "a copied parked path stays quiet");
        assert!(cache.resync.contains_key(OTHER));

        cache.copy_text_resync(PATH, &Syncer::new("fresh"));
        assert!(!cache.parked.contains(PATH), "an absent source budget clears the destination");
        assert!(cache.merge_failed_should_request(PATH));
        assert_eq!(cache.durable(PATH).as_ref(), Some(&record));
    }

    #[test]
    fn successful_resync_retry_never_parks() {
        use crate::file_types::text::EgWalkerText;

        // Same gapped-delta setup as `gapped_delta_triggers_resync_and_recovers`,
        // but the FIRST resync answer is "lost" and only the bounded retry's
        // answer arrives — the doc recovers and is never parked.
        let mut probe = EgWalkerText::new("s");
        probe.edit_to("one\n");
        let v1 = probe.version();
        probe.edit_to("one\ntwo\n");
        let gapped = |probe: &EgWalkerText| SyncMsg::TextDelta {
            path: "note.md".into(),
            ops: probe.encode_delta(&v1),
            vv: probe.version_vector(),
            origin: probe.origin(),
        };

        let mut src = Syncer::new("s");
        src.local_text("note.md", "one\n");
        src.local_text("note.md", "one\ntwo\n");

        let mut dst = Syncer::new("d");
        let (_, first) = dst.apply(gapped(&probe));
        assert!(matches!(first.as_slice(), [SyncMsg::Resync { .. }])); // lost
        let (_, sup) = dst.apply(gapped(&probe));
        assert!(sup.is_empty(), "first repeat is suppressed");
        let (_, retry) = dst.apply(gapped(&probe));
        assert!(matches!(retry.as_slice(), [SyncMsg::Resync { .. }]), "bounded re-request");

        // The retry's answer lands and merges → recovered, never parked.
        let (_, full) = src.apply(retry.into_iter().next().unwrap());
        let (persist, _) = dst.apply(full.into_iter().next().unwrap());
        assert_eq!(persist.unwrap().1, b"one\ntwo\n", "recovered via the retry");
        assert!(dst.parked_paths().is_empty(), "a successful retry never parks");
    }

    #[test]
    fn independent_trees_merge_union_docs_and_resolve_same_path() {
        // Two trees created independently (disjoint histories) — as two friends
        // who each already had a folder would.
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        a.local_text("index.md", "# A's index\n");
        a.local_text("notes/aaa/doc.md", "doc A\n");
        b.local_text("index.md", "# B's index\n");
        b.local_text("notes/bbb/doc.md", "doc B\n");

        // Handshake: each answers the other's hello with the docs it lacks.
        let (_, a_gives) = a.apply(b.hello());
        let (_, b_gives) = b.apply(a.hello());
        for m in b_gives {
            let _ = a.apply(m);
        }
        for m in a_gives {
            let _ = b.apply(m);
        }

        // Distinct docs union — both sides hold both.
        for s in [&a, &b] {
            assert!(s.docs.contains_key("notes/aaa/doc.md"), "has doc A");
            assert!(s.docs.contains_key("notes/bbb/doc.md"), "has doc B");
        }
        // The same-path index.md converges to the higher agent id ("b") on both —
        // deterministic, no interleaving of the two texts.
        assert_eq!(a.docs["index.md"].content(), "# B's index\n");
        assert_eq!(b.docs["index.md"].content(), "# B's index\n");
    }

    /// Full two-way state exchange between two peers (the handshake).
    fn sync(x: &mut Syncer, y: &mut Syncer) {
        let (xh, yh) = (x.hello(), y.hello());
        let (_, from_y) = y.apply(xh);
        let (_, from_x) = x.apply(yh);
        for m in from_y {
            let _ = x.apply(m);
        }
        for m in from_x {
            let _ = y.apply(m);
        }
    }

    #[test]
    fn three_independent_trees_converge() {
        // Three peers each independently create index.md. A same-path conflict
        // resolves by a *total order* on origin agent id, so all converge to the
        // single highest ("c") — even as an adopted version has to propagate onward
        // (A adopts B, then must still learn C). Union of distinct docs too.
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        let mut c = Syncer::new("c");
        a.local_text("index.md", "# A\n");
        a.local_text("notes/a/doc.md", "a\n");
        b.local_text("index.md", "# B\n");
        c.local_text("index.md", "# C\n");
        c.local_text("notes/c/doc.md", "c\n");

        // Two rounds over all pairs so an adoption propagates to everyone.
        for _ in 0..2 {
            sync(&mut a, &mut b);
            sync(&mut b, &mut c);
            sync(&mut a, &mut c);
        }

        for s in [&a, &b, &c] {
            assert_eq!(s.docs["index.md"].content(), "# C\n", "all converge to highest origin");
            assert!(s.docs.contains_key("notes/a/doc.md"), "doc a everywhere");
            assert!(s.docs.contains_key("notes/c/doc.md"), "doc c everywhere");
        }
    }

    /// Apply each message to `s`; the last bytes it persisted for `path`, if any.
    fn content_after(s: &mut Syncer, msgs: Vec<SyncMsg>, path: &str) -> Option<Vec<u8>> {
        let mut out = None;
        for m in msgs {
            if let (Some((p, bytes)), _) = s.apply(m) {
                if p == path {
                    out = Some(bytes);
                }
            }
        }
        out
    }

    /// The origin carried by `path`'s `TextDelta` in `msgs`.
    fn text_origin(msgs: &[SyncMsg], path: &str) -> Origin {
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

    #[test]
    fn restored_text_keeps_its_origin_and_merges_cleanly() {
        let mut a = Syncer::new("a");
        let mut c = Syncer::new("c");
        let m = a.local_text("x.md", "hello\n").unwrap();
        assert_eq!(content_after(&mut c, vec![m], "x.md").as_deref(), Some(&b"hello\n"[..]));
        let rec = a.durable("x.md").unwrap();

        let mut b = Syncer::new("b");
        assert!(matches!(b.restore(rec, Some(b"hello\n"), 0), Restored::Clean));
        let origin = text_origin(&a.full_state(), "x.md");
        assert!(origin.is_some());
        assert_eq!(text_origin(&b.full_state(), "x.md"), origin);

        // A peer's concurrent edit on the shared history merges cleanly — not an
        // origin-conflict adoption (b's origin is unchanged).
        let edit = c.local_text("x.md", "hello world\n").unwrap();
        assert_eq!(
            content_after(&mut b, vec![edit], "x.md").as_deref(),
            Some(&b"hello world\n"[..])
        );
        assert_eq!(b.docs["x.md"].origin(), origin);
    }

    #[test]
    fn restore_turns_an_offline_file_change_into_a_local_edit() {
        let mut a = Syncer::new("a");
        let mut c = Syncer::new("c");
        let m = a.local_text("x.md", "hello\n").unwrap();
        content_after(&mut c, vec![m], "x.md");
        let rec = a.durable("x.md").unwrap();

        let mut b = Syncer::new("b");
        let Restored::Changed(msg) = b.restore(rec, Some(b"hello again\n"), 0) else {
            panic!("an offline change restores as Changed");
        };
        assert!(matches!(msg, SyncMsg::TextDelta { .. }));
        assert_eq!(
            content_after(&mut c, vec![msg], "x.md").as_deref(),
            Some(&b"hello again\n"[..])
        );
        assert_eq!(c.docs["x.md"].origin(), a.docs["x.md"].origin());
    }

    #[test]
    fn restored_lww_keeps_its_version() {
        let mut a = Syncer::new("a");
        a.local_lww("m.toml", b"x".to_vec(), 100);
        let rec = a.durable("m.toml").unwrap();
        let mut b = Syncer::new("b");
        assert!(matches!(b.restore(rec, Some(b"x"), 9_999), Restored::Clean));
        assert_eq!(lww_version(&b.full_state(), "m.toml"), 100);
    }

    #[test]
    fn restored_lww_bumps_on_an_offline_change() {
        let mut a = Syncer::new("a");
        a.local_lww("m.toml", b"x".to_vec(), 100);
        let rec = a.durable("m.toml").unwrap();
        let mut b = Syncer::new("b");
        let Restored::Changed(SyncMsg::Lww { path, version, bytes }) = b.restore(rec, Some(b"y"), 50)
        else {
            panic!("an offline LWW change restores as Changed(Lww)");
        };
        assert_eq!((path.as_str(), version, bytes.as_slice()), ("m.toml", 101, &b"y"[..]));
        assert_eq!(lww_version(&b.full_state(), "m.toml"), 101);
    }

    #[test]
    fn restore_refuses_mismatched_kinds_and_corrupt_records() {
        let mut a = Syncer::new("a");
        a.local_text("x.md", "hello\n");
        let rec = a.durable("x.md").unwrap();
        let mut b = Syncer::new("b");

        let text_for_toml = DurablePath {
            path: "m.toml".into(),
            kind: DurableKind::Text { ops: a.docs["x.md"].encode_full() },
            disk: [0; 32],
        };
        assert!(matches!(b.restore(text_for_toml, Some(b"x"), 0), Restored::Unusable));

        let corrupt = DurablePath {
            path: "y.md".into(),
            kind: DurableKind::Text { ops: vec![1, 2, 3] },
            disk: [0; 32],
        };
        assert!(matches!(b.restore(corrupt, Some(b"y"), 0), Restored::Unusable));
        assert!(b.durable("y.md").is_none(), "a corrupt record leaves no state");

        let hidden = DurablePath {
            path: ".hidden.md".into(),
            kind: DurableKind::Text { ops: a.docs["x.md"].encode_full() },
            disk: [0; 32],
        };
        assert!(matches!(b.restore(hidden, Some(b"x"), 0), Restored::Unusable));

        assert!(matches!(b.restore(rec.clone(), Some(b"hello\n"), 0), Restored::Clean));
        assert!(matches!(b.restore(rec, Some(b"hello\n"), 0), Restored::Unusable));
    }

    #[test]
    fn host_restart_then_hello_pulls_a_joiners_gap_edits() {
        let mut h = Syncer::new("h1");
        let mut j = Syncer::new("j");
        let t = h.local_text("card.md", "# one\n").unwrap();
        let l = h.local_lww("meta.toml", b"col=Todo".to_vec(), 1_000);
        content_after(&mut j, vec![t, l], "card.md");
        let rt = h.durable("card.md").unwrap();
        let rl = h.durable("meta.toml").unwrap();
        drop(h);

        // The joiner edits while the host is down.
        j.local_text("card.md", "# one\ngap\n");
        j.local_lww("meta.toml", b"col=Done".to_vec(), 2_000);

        let mut h2 = Syncer::new("h2");
        assert!(matches!(h2.restore(rt, Some(b"# one\n"), 3_000), Restored::Clean));
        assert!(matches!(h2.restore(rl, Some(b"col=Todo"), 3_000), Restored::Clean));

        let (_, replies) = j.apply(h2.hello());
        let mut persisted: HashMap<String, Vec<u8>> = HashMap::new();
        for m in replies {
            if let (Some((p, bytes)), _) = h2.apply(m) {
                persisted.insert(p, bytes);
            }
        }
        assert_eq!(persisted.get("card.md").map(Vec::as_slice), Some(&b"# one\ngap\n"[..]));
        assert_eq!(persisted.get("meta.toml").map(Vec::as_slice), Some(&b"col=Done"[..]));

        // The host's catch-up never regresses the joiner.
        for m in h2.full_state() {
            if let (Some((p, bytes)), _) = j.apply(m) {
                let current = match j.docs.get(&p) {
                    Some(doc) => doc.content().into_bytes(),
                    None => j.lww[&p].1.clone(),
                };
                assert_eq!(bytes, current, "{p} persisted something other than its content");
            }
        }
        assert_eq!(j.docs["card.md"].content(), "# one\ngap\n");
        assert_eq!(j.lww["meta.toml"].1, b"col=Done");
    }

    #[test]
    fn durable_record_layout_is_pinned() {
        assert_eq!(PROTOCOL_VERSION, 9);
        let lww = DurablePath { path: "a".into(), kind: DurableKind::Lww { version: 1 }, disk: [0; 32] };
        let bytes = postcard::to_allocvec(&lww).unwrap();
        let mut expected = vec![1u8, 97, 1, 1];
        expected.extend_from_slice(&[0u8; 32]);
        assert_eq!(bytes, expected);

        let text = DurablePath { path: "a".into(), kind: DurableKind::Text { ops: vec![7] }, disk: [0; 32] };
        let bytes = postcard::to_allocvec(&text).unwrap();
        let mut expected = vec![1u8, 97, 0, 1, 7];
        expected.extend_from_slice(&[0u8; 32]);
        assert_eq!(bytes, expected);
        assert_eq!(postcard::from_bytes::<DurablePath>(&bytes).unwrap(), text);

        let tomb = TreeTombstone { ids: vec![], seen: vec![], origin: None, vv: vec![], version: 0, prior: vec![] };
        let past = vec![PastTomb { tomb: tomb.clone(), ops: vec![9] }];
        let deleted = DurablePath {
            path: "a".into(),
            kind: DurableKind::Deleted { tomb, ops: vec![], past },
            disk: [0; 32],
        };
        let bytes = postcard::to_allocvec(&deleted).unwrap();
        // path, variant 2, tomb (6 empty fields), ops [], past [{empty tomb, ops [9]}], disk.
        let mut expected = vec![1u8, 97, 2, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 1, 9];
        expected.extend_from_slice(&[0u8; 32]);
        assert_eq!(bytes, expected);
        assert_eq!(postcard::from_bytes::<DurablePath>(&bytes).unwrap(), deleted);

        let reborn = DurablePath {
            path: "a".into(),
            kind: DurableKind::TextReborn { ops: vec![7], superseded: vec![1], past: vec![] },
            disk: [0; 32],
        };
        let bytes = postcard::to_allocvec(&reborn).unwrap();
        // path, variant 3, ops [7], superseded [1], past [], disk.
        let mut expected = vec![1u8, 97, 3, 1, 7, 1, 1, 0];
        expected.extend_from_slice(&[0u8; 32]);
        assert_eq!(bytes, expected);
        assert_eq!(postcard::from_bytes::<DurablePath>(&bytes).unwrap(), reborn);

        let lww_reborn = DurablePath {
            path: "a".into(),
            kind: DurableKind::LwwReborn { version: 1, superseded: vec![1] },
            disk: [0; 32],
        };
        let bytes = postcard::to_allocvec(&lww_reborn).unwrap();
        assert_eq!(&bytes[..3], [1, 97, 4]);
        assert_eq!(postcard::from_bytes::<DurablePath>(&bytes).unwrap(), lww_reborn);

        let image = DurablePath {
            path: "a".into(),
            kind: DurableKind::Image { state: vec![7], superseded: vec![1] },
            disk: [0; 32],
        };
        let bytes = postcard::to_allocvec(&image).unwrap();
        // path, variant 5, state [7], superseded [1], disk.
        let mut expected = vec![1u8, 97, 5, 1, 7, 1, 1];
        expected.extend_from_slice(&[0u8; 32]);
        assert_eq!(bytes, expected);
        assert_eq!(postcard::from_bytes::<DurablePath>(&bytes).unwrap(), image);

        let rec = DurablePath { path: "a".into(), kind: DurableKind::Record { fields: vec![] }, disk: [0; 32] };
        let bytes = postcard::to_allocvec(&rec).unwrap();
        // path, variant 6 (after Image = 5), no fields, disk.
        let mut expected = vec![1u8, 97, 6, 0];
        expected.extend_from_slice(&[0u8; 32]);
        assert_eq!(bytes, expected);
        assert_eq!(postcard::from_bytes::<DurablePath>(&bytes).unwrap(), rec);

        let rec_reborn = DurablePath {
            path: "a".into(),
            kind: DurableKind::RecordReborn { fields: vec![], superseded: vec![] },
            disk: [0; 32],
        };
        let bytes = postcard::to_allocvec(&rec_reborn).unwrap();
        // path, variant 7, no fields, no superseded, disk.
        let mut expected = vec![1u8, 97, 7, 0, 0];
        expected.extend_from_slice(&[0u8; 32]);
        assert_eq!(bytes, expected);
        assert_eq!(postcard::from_bytes::<DurablePath>(&bytes).unwrap(), rec_reborn);
    }

    #[test]
    fn record_name_is_fixed_length_hex() {
        let n = record_name("tickets/tk_1/card.md");
        assert_eq!(n.len(), 32);
        assert!(n.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(n, record_name("tickets/tk_1/card.md"));
        assert_ne!(record_name("a"), record_name("b"));
    }

    #[test]
    fn durable_tombstone_never_resurrects() {
        let mut a = Syncer::new("a");
        let t = a.local_text("x.md", "hello\n").unwrap();
        let l = a.local_lww("m.toml", b"col=Todo".to_vec(), 1000);
        let mut c = Syncer::new("c");
        c.apply(t);
        c.apply(l);

        a.local_delete("x.md").unwrap();
        a.local_delete("m.toml").unwrap();

        let rx = a.durable("x.md").unwrap();
        let rm = a.durable("m.toml").unwrap();
        assert!(matches!(&rx.kind, DurableKind::Deleted { ops, .. } if !ops.is_empty()));
        assert!(matches!(&rm.kind, DurableKind::Deleted { ops, .. } if ops.is_empty()));

        let mut a2 = Syncer::new("a");
        assert!(matches!(a2.restore(rx, None, 0), Restored::Clean));
        assert!(matches!(a2.restore(rm, None, 0), Restored::Clean));
        assert!(a2.is_tombstoned("x.md") && a2.is_tombstoned("m.toml"));

        for m in c.full_state() {
            let applied = a2.receive(m);
            assert!(applied.change.is_none());
            assert!(matches!(applied.replies.as_slice(), [SyncMsg::Delete { .. }]));
        }
    }

    #[test]
    fn restore_of_a_missing_file_is_an_offline_delete() {
        let mut s1 = Syncer::new("s1");
        s1.local_text("x.md", "hi\n");
        s1.local_lww("m.toml", b"col=Todo".to_vec(), 100);
        let rx = s1.durable("x.md").unwrap();
        let rm = s1.durable("m.toml").unwrap();

        let live_x = s1.local_delete("x.md").unwrap();
        let live_m = s1.local_delete("m.toml").unwrap();

        let mut s2 = Syncer::new("s2");
        let Restored::Deleted(dx) = s2.restore(rx, None, 0) else { panic!("expected Deleted") };
        match (&dx, &live_x) {
            (SyncMsg::Delete { ids: a, version: 0, origin, .. }, SyncMsg::Delete { ids: b, .. }) => {
                assert_eq!(a, b);
                assert!(origin.is_some());
            }
            _ => panic!("expected matching Delete messages"),
        }
        assert!(matches!(s2.durable("x.md").unwrap().kind, DurableKind::Deleted { .. }));

        let Restored::Deleted(dm) = s2.restore(rm, None, 0) else { panic!("expected Deleted") };
        match (&dm, &live_m) {
            (SyncMsg::Delete { ids: a, version: 100, .. }, SyncMsg::Delete { ids: b, .. }) => {
                assert_eq!(a, b);
            }
            _ => panic!("expected matching Delete messages"),
        }
        assert!(matches!(s2.durable("m.toml").unwrap().kind, DurableKind::Deleted { .. }));
    }

    #[test]
    fn restore_of_a_tombstone_with_a_file_is_a_recreation() {
        let mut s1 = Syncer::new("s1");
        s1.local_text("x.md", "gone\n");
        let old = s1.local_delete("x.md").unwrap();
        let old_origin = msg_origin(&old);
        let old_ids = delete_ids(&old);
        let rec = s1.durable("x.md").unwrap();
        assert!(matches!(rec.kind, DurableKind::Deleted { .. }));

        let mut s2 = Syncer::new("s2");
        let Restored::Changed(m) = s2.restore(rec, Some(b"# back\n"), 0) else { panic!("expected Changed") };
        match &m {
            SyncMsg::TextDelta { origin, .. } => assert_ne!(*origin, old_origin),
            _ => panic!("expected a TextDelta"),
        }
        assert!(!s2.is_tombstoned("x.md"));
        match s2.durable("x.md").unwrap().kind {
            DurableKind::TextReborn { superseded, .. } => assert_eq!(superseded, old_ids),
            other => panic!("expected TextReborn, got {other:?}"),
        }

        let a = s2.receive(dup(&old));
        assert!(a.change.is_none());
        match a.replies.as_slice() {
            [SyncMsg::Restore { ids, .. }, SyncMsg::TextDelta { .. }] => assert_eq!(ids, &old_ids),
            _ => panic!("expected [Restore, TextDelta]"),
        }

        let mut s3 = Syncer::new("s3");
        assert!(matches!(s3.restore(s2.durable("x.md").unwrap(), Some(b"# back\n"), 0), Restored::Clean));
        let a3 = s3.receive(dup(&old));
        assert!(matches!(a3.replies.first(), Some(SyncMsg::Restore { .. })));

        // Same for LWW.
        let mut l1 = Syncer::new("l1");
        l1.local_lww("m.toml", b"col=Todo".to_vec(), 1000);
        let old_l = l1.local_delete("m.toml").unwrap();
        let old_l_version = match &old_l {
            SyncMsg::Delete { version, .. } => *version,
            _ => panic!("expected a Delete"),
        };
        let rec_l = l1.durable("m.toml").unwrap();
        let mut l2 = Syncer::new("l2");
        let Restored::Changed(ml) = l2.restore(rec_l, Some(b"col=Done"), 0) else { panic!("expected Changed") };
        match &ml {
            SyncMsg::Lww { version, .. } => assert!(*version > old_l_version),
            _ => panic!("expected an Lww"),
        }
        assert!(matches!(l2.durable("m.toml").unwrap().kind, DurableKind::LwwReborn { .. }));
    }

    #[test]
    fn compare_hello_detects_each_direction() {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        sync(&mut a, &mut b);
        assert!(a.compare_hello(&b.hello()).unwrap().consistent());
        assert!(b.compare_hello(&a.hello()).unwrap().consistent());

        a.local_text("n.md", "x\ny");
        assert_eq!(
            b.compare_hello(&a.hello()),
            Some(HelloCmp { we_ahead: false, they_ahead: true })
        );
        assert_eq!(
            a.compare_hello(&b.hello()),
            Some(HelloCmp { we_ahead: true, they_ahead: false })
        );

        a.local_lww("m.toml", b"x".to_vec(), 100);
        assert_eq!(
            b.compare_hello(&a.hello()),
            Some(HelloCmp { we_ahead: false, they_ahead: true })
        );
        assert_eq!(
            a.compare_hello(&b.hello()),
            Some(HelloCmp { we_ahead: true, they_ahead: false })
        );

        sync(&mut a, &mut b);
        assert!(a.compare_hello(&b.hello()).unwrap().consistent());
        assert!(b.compare_hello(&a.hello()).unwrap().consistent());

        assert!(a.compare_hello(&SyncMsg::Resync { path: "x".into() }).is_none());
    }

    #[test]
    fn compare_hello_excluding_leaves_a_path_out_on_both_sides() {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        a.local_text("held.md", "x\n");
        sync(&mut a, &mut b);
        // Both hold held.md in sync; a's Hello leaves it out, as a held path is.
        let held = |p: &str| p == "held.md";
        let theirs = b.hello().without_blocked_paths(held).unwrap();
        assert!(!a.compare_hello(&theirs).unwrap().consistent(), "plain: only we hold it");
        assert!(a.compare_hello_excluding(&theirs, held).unwrap().consistent());
        // Their full Hello names it: still consistent, and a real difference elsewhere shows.
        assert!(a.compare_hello_excluding(&b.hello(), held).unwrap().consistent());
        b.local_text("held.md", "x\ny\n");
        assert!(a.compare_hello_excluding(&b.hello(), held).unwrap().consistent());
        b.local_text("other.md", "z\n");
        assert_eq!(
            a.compare_hello_excluding(&b.hello(), held),
            Some(HelloCmp { we_ahead: false, they_ahead: true })
        );
    }

    #[test]
    fn compare_hello_ignores_parked_paths() {
        let mut probe = EgWalkerText::new("s");
        probe.edit_to("one\n");
        let v1 = probe.version();
        probe.edit_to("one\ntwo\n");
        let bad = |path: &str, probe: &EgWalkerText| SyncMsg::TextDelta {
            path: path.into(),
            ops: probe.encode_delta(&v1),
            vv: probe.version_vector(),
            origin: probe.origin(),
        };

        for (path, can_confirm) in [("note.md", true), ("board.md", false)] {
            let mut dst = Syncer::new("d");
            let (_, first) = dst.apply(bad(path, &probe));
            assert!(matches!(first.as_slice(), [SyncMsg::Resync { .. }]));
            let mut fed = 0;
            while dst.parked_paths().is_empty() {
                dst.apply(bad(path, &probe));
                fed += 1;
                assert!(fed < 32, "must park after the cap, not loop forever");
            }
            assert_eq!(dst.parked_paths(), vec![path.to_string()]);

            let mut src = Syncer::new("s");
            src.local_text(path, "one\n");
            src.local_text(path, "one\ntwo\n");

            let cmp = dst.compare_hello(&src.hello()).unwrap();
            assert!(!cmp.they_ahead, "a parked path is ignored by compare_hello");
            assert_eq!(dst.has_caught_up_to(cmp), can_confirm, "parked {path}");
            assert!(src.has_caught_up_to(src.compare_hello(&src.hello()).unwrap()));
        }
    }

    #[test]
    fn independent_same_path_docs_are_inconsistent_both_ways() {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        a.local_text("index.md", "# A\n");
        b.local_text("index.md", "# B\n");
        let ab = a.compare_hello(&b.hello()).unwrap();
        assert!(ab.we_ahead && ab.they_ahead);
        let ba = b.compare_hello(&a.hello()).unwrap();
        assert!(ba.we_ahead && ba.they_ahead);
    }

    #[test]
    fn generation_moves_only_on_real_change() {
        let mut a = Syncer::new("a");
        let g0 = a.generation();
        a.local_text("n.md", "hello");
        assert!(a.generation() > g0, "new content bumps generation");
        let g1 = a.generation();
        a.local_text("n.md", "hello");
        assert_eq!(a.generation(), g1, "same content does not bump");

        let mut b = Syncer::new("b");
        let gb0 = b.generation();
        b.local_lww("m.toml", b"x".to_vec(), 100);
        assert!(b.generation() > gb0, "local_lww always bumps");

        let lww = || SyncMsg::Lww { path: "m.toml".into(), version: 100, bytes: b"x".to_vec() };
        let mut c = Syncer::new("c");
        let gc0 = c.generation();
        c.apply(lww());
        assert!(c.generation() > gc0, "a newer Lww bumps on apply");
        let gc1 = c.generation();
        c.apply(lww());
        assert_eq!(c.generation(), gc1, "applying the same Lww twice bumps only once");
        let stale = SyncMsg::Lww { path: "m.toml".into(), version: 1, bytes: b"y".to_vec() };
        c.apply(stale);
        assert_eq!(c.generation(), gc1, "a stale Lww does not bump");

        let mut src = Syncer::new("s");
        let mut dst = Syncer::new("t");
        src.local_text("doc.md", "one").unwrap();
        let ops = src.docs["doc.md"].encode_full();
        let delta = |ops: &[u8]| SyncMsg::TextDelta {
            path: "doc.md".into(),
            ops: ops.to_vec(),
            vv: Vec::new(),
            origin: None,
        };
        let gd0 = dst.generation();
        dst.apply(delta(&ops));
        assert!(dst.generation() > gd0, "a TextDelta with new ops bumps");
        let gd1 = dst.generation();
        dst.apply(delta(&ops));
        assert_eq!(dst.generation(), gd1, "applying it a second time does not bump");

        let g_before_hello = dst.generation();
        let _ = dst.hello();
        assert_eq!(dst.generation(), g_before_hello, "hello() never bumps");
        dst.apply(src.hello());
        assert_eq!(dst.generation(), g_before_hello, "apply(Hello) never bumps");
    }

    // ---- tree deletes (tombstones) ----

    /// A wire round-trip copy (as a peer would receive it).
    fn dup(m: &SyncMsg) -> SyncMsg {
        postcard::from_bytes(&postcard::to_allocvec(m).unwrap()).unwrap()
    }

    fn text_of(s: &Syncer, path: &str) -> Option<String> {
        s.docs.get(path).map(|d| d.content())
    }

    /// Epidemic delivery: every message reaches every peer but its sender; every reply is
    /// flooded the same way. Returns the number of messages delivered.
    fn flood(peers: &mut [Syncer], from: usize, msgs: Vec<SyncMsg>) -> usize {
        let mut queue: std::collections::VecDeque<(usize, SyncMsg)> =
            msgs.into_iter().map(|m| (from, m)).collect();
        let mut n = 0;
        while let Some((src, m)) = queue.pop_front() {
            n += 1;
            assert!(n < 500, "message storm");
            for (i, peer) in peers.iter_mut().enumerate() {
                if i == src {
                    continue;
                }
                for r in peer.receive(dup(&m)).replies {
                    queue.push_back((i, r));
                }
            }
        }
        n
    }

    fn is_noop(a: &Applied) -> bool {
        a.change.is_none() && a.replies.is_empty() && a.save.is_none()
    }

    fn is_delete_of(m: &SyncMsg, p: &str) -> bool {
        matches!(m, SyncMsg::Delete { path, .. } if path == p)
    }

    fn delete_ids(m: &SyncMsg) -> Vec<u64> {
        match m {
            SyncMsg::Delete { ids, .. } => ids.clone(),
            _ => panic!("expected a Delete"),
        }
    }

    fn msg_origin(m: &SyncMsg) -> Origin {
        match m {
            SyncMsg::TextDelta { origin, .. } | SyncMsg::Delete { origin, .. } => origin.clone(),
            _ => panic!("expected a TextDelta or Delete"),
        }
    }

    fn three() -> Vec<Syncer> {
        vec![Syncer::new("p0"), Syncer::new("p1"), Syncer::new("p2")]
    }

    #[test]
    fn local_delete_tombstones_and_reasserts() {
        let mut a = Syncer::new("a");
        a.local_text("x.md", "hello\n");
        a.local_lww("m.toml", b"col=Todo".to_vec(), 1000);

        let d = a.local_delete("x.md").unwrap();
        match &d {
            SyncMsg::Delete { path, ids, seen, origin, vv, version } => {
                assert_eq!(path, "x.md");
                assert_eq!(seen, &vec![fingerprint(b"hello\n")]);
                assert!(origin.is_some());
                assert!(!vv.is_empty());
                assert_eq!(*version, 0);
                assert_eq!(ids.len(), 1);
            }
            _ => panic!("expected a Delete"),
        }
        assert!(!a.docs.contains_key("x.md"));
        let again = a.local_delete("x.md").unwrap();
        assert_eq!(postcard::to_allocvec(&again).unwrap(), postcard::to_allocvec(&d).unwrap());

        match a.local_delete("m.toml").unwrap() {
            SyncMsg::Delete { version, origin, vv, seen, .. } => {
                assert_eq!(version, 1000);
                assert!(origin.is_none() && vv.is_empty());
                assert_eq!(seen, vec![fingerprint(b"col=Todo")]);
            }
            _ => panic!("expected a Delete"),
        }
        assert!(!a.lww.contains_key("m.toml"));

        assert!(a.local_delete("nope.md").is_none(), "nothing held");
        for p in [".site", "../x", "a/.h/b.md"] {
            a.local_text(p, "x\n");
            assert!(a.local_delete(p).is_none(), "{p} is not deletable");
            assert!(a.docs.contains_key(p));
        }
        a.local_text("b.md", "b\n");
        a.local_delete("b.md").unwrap();
        assert_eq!(a.tombstoned_paths(), vec!["b.md", "m.toml", "x.md"]);
    }

    #[test]
    fn delete_propagates_to_three_peers() {
        let mut p = three();
        let t = p[0].local_text("card.md", "# card\n").unwrap();
        let l = p[0].local_lww("meta.toml", b"col=Todo".to_vec(), 1000);
        flood(&mut p, 0, vec![t, l]);
        for s in &p {
            assert_eq!(text_of(s, "card.md").as_deref(), Some("# card\n"));
            assert!(s.lww.contains_key("meta.toml"));
        }

        let d1 = p[0].local_delete("card.md").unwrap();
        let d2 = p[0].local_delete("meta.toml").unwrap();
        let a = p[1].receive(dup(&d1));
        assert_eq!(a.change, Some(Change::Remove { path: "card.md".into() }));
        assert_eq!(a.save.as_deref(), Some("card.md"));
        assert!(a.replies.is_empty());

        flood(&mut p, 0, vec![d1, d2]);
        for s in &p {
            assert!(s.is_tombstoned("card.md") && s.is_tombstoned("meta.toml"));
            assert!(!s.docs.contains_key("card.md") && !s.lww.contains_key("meta.toml"));
        }
    }

    #[test]
    fn concurrent_text_edit_beats_delete() {
        let mut p = three();
        let base = p[0].local_text("x.md", "base\n").unwrap();
        flood(&mut p, 0, vec![base]);

        let d = p[0].local_delete("x.md").unwrap();
        let e = p[1].local_text("x.md", "base\nedit by b\n").unwrap(); // held back
        flood(&mut p, 0, vec![d]);
        flood(&mut p, 1, vec![e]);
        for s in &p {
            assert_eq!(text_of(s, "x.md").as_deref(), Some("base\nedit by b\n"));
            assert!(!s.is_tombstoned("x.md"));
        }
    }

    #[test]
    fn concurrent_newer_lww_beats_delete() {
        let mut p = three();
        let l = p[0].local_lww("m.toml", b"col=Todo".to_vec(), 1000);
        flood(&mut p, 0, vec![l]);

        let d = p[0].local_delete("m.toml").unwrap();
        let w = p[1].local_lww("m.toml", b"col=Done".to_vec(), 2000); // held back
        flood(&mut p, 0, vec![d]);
        flood(&mut p, 1, vec![w]);
        for s in &p {
            assert_eq!(s.lww.get("m.toml"), Some(&(2000, b"col=Done".to_vec())));
            assert!(!s.is_tombstoned("m.toml"));
        }
    }

    #[test]
    fn stale_lww_loses_to_delete() {
        let mut p = three();
        let old = SyncMsg::Lww { path: "m.toml".into(), version: 500, bytes: b"old".to_vec() };
        p[1].receive(dup(&old));
        let cur = SyncMsg::Lww { path: "m.toml".into(), version: 1000, bytes: b"cur".to_vec() };
        p[0].receive(dup(&cur));
        p[2].receive(dup(&cur));

        let d = p[0].local_delete("m.toml").unwrap();
        flood(&mut p, 0, vec![d]);
        assert!(p.iter().all(|s| s.is_tombstoned("m.toml")));

        flood(&mut p, 1, vec![old]);
        for s in &p {
            assert!(s.is_tombstoned("m.toml"), "a stale copy brings nothing back");
            assert!(!s.lww.contains_key("m.toml"));
        }
    }

    #[test]
    fn hello_and_resync_answer_with_the_tombstone() {
        let mut a = Syncer::new("a");
        let mut c = Syncer::new("c");
        c.receive(a.local_text("x.md", "hi\n").unwrap());
        a.local_delete("x.md").unwrap();

        let r = a.receive(c.hello());
        assert!(r.replies.iter().any(|m| is_delete_of(m, "x.md")));
        for m in r.replies {
            c.receive(m);
        }
        assert!(c.is_tombstoned("x.md"));

        let r = a.receive(SyncMsg::Resync { path: "x.md".into() });
        assert!(matches!(r.replies.as_slice(), [SyncMsg::Delete { .. }]));
        assert!(r.save.is_none());
        assert!(a.full_state().iter().any(|m| is_delete_of(m, "x.md")));

        let mut j = Syncer::new("j");
        let r = a.receive(j.hello());
        assert!(!r.replies.iter().any(|m| matches!(m, SyncMsg::Delete { .. })));
        for m in a.full_state() {
            assert!(j.receive(m).change.is_none());
        }
        assert!(j.is_tombstoned("x.md"));
    }

    #[test]
    fn reseeded_identical_copy_is_deleted() {
        let mut a = Syncer::new("a");
        a.local_text("x.md", "same\n");
        a.local_lww("m.toml", b"col=Todo".to_vec(), 1000);
        a.local_delete("x.md").unwrap();
        a.local_delete("m.toml").unwrap();

        let mut c2 = Syncer::new("c2");
        c2.local_text("x.md", "same\n");
        c2.local_lww("m.toml", b"col=Todo".to_vec(), 5000);
        let state = c2.full_state();
        let mut p = vec![a, c2];
        flood(&mut p, 1, state);
        for s in &p {
            assert!(s.is_tombstoned("x.md") && s.is_tombstoned("m.toml"));
        }
        assert!(!p[0].docs.contains_key("x.md"));
    }

    #[test]
    fn recreation_survives_old_tombstone() {
        let mut p = vec![Syncer::new("a"), Syncer::new("b")];
        let t = p[0].local_text("x.md", "hi\n").unwrap();
        flood(&mut p, 0, vec![t]);
        let old = p[0].local_delete("x.md").unwrap();
        flood(&mut p, 0, vec![dup(&old)]);
        assert!(p.iter().all(|s| s.is_tombstoned("x.md")));

        let rec = p[0].local_text("x.md", "hi\n").unwrap();
        assert_ne!(msg_origin(&rec), msg_origin(&old), "a re-creation is a new doc");
        flood(&mut p, 0, vec![rec]);
        for s in &p {
            assert_eq!(text_of(s, "x.md").as_deref(), Some("hi\n"));
            assert!(!s.is_tombstoned("x.md"));
        }

        let r = p[0].receive(dup(&old));
        assert!(r.change.is_none());
        assert!(matches!(r.replies.first(), Some(SyncMsg::Restore { .. })));

        // A second delete, then a re-creation with different bytes.
        let d2 = p[0].local_delete("x.md").unwrap();
        assert_ne!(delete_ids(&d2), delete_ids(&old));
        flood(&mut p, 0, vec![d2]);
        assert!(p.iter().all(|s| s.is_tombstoned("x.md")));
        let rec2 = p[0].local_text("x.md", "different\n").unwrap();
        flood(&mut p, 0, vec![rec2]);
        for s in &p {
            assert_eq!(text_of(s, "x.md").as_deref(), Some("different\n"));
            assert!(!s.is_tombstoned("x.md"));
        }
    }

    #[test]
    fn behind_holder_converges() {
        let mut p = vec![Syncer::new("a"), Syncer::new("b")];
        let t = p[0].local_text("x.md", "v0\n").unwrap();
        flood(&mut p, 0, vec![t]);
        for i in 1..=20 {
            p[0].local_text("x.md", &format!("v0\n{}", "e\n".repeat(i))); // never delivered
        }
        let d = p[0].local_delete("x.md").unwrap();
        let n = flood(&mut p, 0, vec![d]);
        assert!(p.iter().all(|s| s.is_tombstoned("x.md")));
        assert!(n < 50, "converged in {n} messages");
    }

    #[test]
    fn independent_deletes_then_recreate() {
        let mut p = vec![Syncer::new("a"), Syncer::new("b")];
        let t = p[0].local_text("x.md", "hi\n").unwrap();
        flood(&mut p, 0, vec![t]);
        let da = p[0].local_delete("x.md").unwrap();
        let db = p[1].local_delete("x.md").unwrap();
        assert_eq!(delete_ids(&da), delete_ids(&db), "same content + history mint the same id");
        flood(&mut p, 0, vec![da]);
        flood(&mut p, 1, vec![db]);
        assert!(p.iter().all(|s| s.is_tombstoned("x.md")));

        let rec = p[0].local_text("x.md", "again\n").unwrap();
        flood(&mut p, 0, vec![rec]);
        for s in &p {
            assert_eq!(text_of(s, "x.md").as_deref(), Some("again\n"));
            assert!(!s.is_tombstoned("x.md"));
        }
    }

    #[test]
    fn unknown_path_delete_is_remembered() {
        let mut a = Syncer::new("a");
        a.local_text("p.md", "same\n");
        let d = a.local_delete("p.md").unwrap();

        let mut c = Syncer::new("c");
        let r = c.receive(dup(&d));
        assert!(r.change.is_none());
        assert_eq!(r.save.as_deref(), Some("p.md"));
        assert!(c.is_tombstoned("p.md"));

        let mut z = Syncer::new("z");
        let m = z.local_text("p.md", "same\n").unwrap();
        let r = c.receive(m);
        assert!(r.change.is_none());
        assert!(matches!(r.replies.as_slice(), [SyncMsg::Delete { .. }]));
        assert!(r.save.is_none());
        assert!(c.is_tombstoned("p.md"));
    }

    #[test]
    fn deletes_refuse_dot_and_escaping_paths() {
        let mut s = Syncer::new("s");
        s.local_lww(".site", b"x".to_vec(), 1);
        for p in [".site", "../x", "a//b", ""] {
            let r = s.receive(SyncMsg::Delete {
                path: p.into(),
                ids: vec![1],
                seen: vec![],
                origin: None,
                vv: vec![],
                version: u64::MAX,
            });
            assert!(is_noop(&r), "{p:?}");
            assert!(!s.is_tombstoned(p));
        }
        assert!(s.lww.contains_key(".site"));
    }

    #[test]
    fn compare_hello_sees_tombstones() {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        let mut c = Syncer::new("c");
        a.local_text("x.md", "hi\n");
        a.local_lww("m.toml", b"v".to_vec(), 1000);
        sync(&mut a, &mut b);
        sync(&mut a, &mut c); // c: synced pre-delete
        let dx = a.local_delete("x.md").unwrap();
        let dm = a.local_delete("m.toml").unwrap();

        let ahead = Some(HelloCmp { we_ahead: true, they_ahead: false });
        assert_eq!(a.compare_hello(&b.hello()), ahead, "we hold deletes b lacks");
        assert_eq!(b.compare_hello(&a.hello()), ahead, "b holds copies a lacks");

        b.receive(dup(&dx));
        b.receive(dup(&dm));
        assert!(a.compare_hello(&b.hello()).unwrap().consistent());
        assert!(b.compare_hello(&a.hello()).unwrap().consistent());

        c.local_text("x.md", "hi\nmore\n");
        assert!(a.compare_hello(&c.hello()).unwrap().they_ahead, "a new op may overrule the delete");

        let mut d = Syncer::new("d");
        d.receive(SyncMsg::Lww { path: "m.toml".into(), version: 2000, bytes: b"w".to_vec() });
        assert!(a.compare_hello(&d.hello()).unwrap().they_ahead, "a newer version may overrule it");
    }

    #[test]
    fn generation_moves_only_on_tombstone_changes() {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        b.receive(a.local_text("x.md", "hi\n").unwrap());
        let stale = b.full_state();

        let g = a.generation();
        let d = a.local_delete("x.md").unwrap();
        assert!(a.generation() > g, "a local delete bumps");
        let g = a.generation();
        a.local_delete("x.md").unwrap();
        assert_eq!(a.generation(), g, "re-asking for the Delete does not bump");

        let gb = b.generation();
        assert!(b.receive(dup(&d)).save.is_some());
        assert_eq!(b.generation(), gb + 1, "the first Delete bumps once");
        let gb = b.generation();
        assert!(is_noop(&b.receive(dup(&d))), "a duplicate Delete is a no-op");
        assert_eq!(b.generation(), gb);

        b.receive(SyncMsg::Resync { path: "x.md".into() });
        let hello = SyncMsg::Hello { versions: vec![("x.md".into(), vec![])], lww_versions: vec![] };
        assert!(b.receive(hello).replies.iter().any(|m| is_delete_of(m, "x.md")));
        for m in stale {
            let r = b.receive(m);
            assert!(r.save.is_none() && matches!(r.replies.as_slice(), [SyncMsg::Delete { .. }]));
        }
        assert_eq!(b.generation(), gb, "Resync / Hello / a stale copy only re-assert");

        let restore = SyncMsg::Restore { path: "x.md".into(), ids: delete_ids(&d) };
        assert!(b.receive(restore).save.is_some());
        assert!(b.generation() > gb, "a Restore dropping the tombstone bumps");
        assert!(!b.is_tombstoned("x.md"));

        let g = a.generation();
        a.local_text("x.md", "back\n").unwrap();
        assert!(a.generation() > g, "a re-creation bumps");
    }

    #[test]
    fn no_ping_pong_between_tombstone_and_stale_copy() {
        let mut p = vec![Syncer::new("a"), Syncer::new("b")];
        let t = p[0].local_text("x.md", "hi\n").unwrap();
        let l = p[0].local_lww("m.toml", b"v".to_vec(), 1000);
        flood(&mut p, 0, vec![t, l]);
        p[0].local_delete("x.md").unwrap(); // b never sees these
        p[0].local_delete("m.toml").unwrap();

        let copy = p[1].full_state();
        let n = flood(&mut p, 1, copy);
        assert!(n <= 4, "{n} messages");
        for s in &p {
            assert!(s.is_tombstoned("x.md") && s.is_tombstoned("m.toml"));
        }

        let deletes = p[1].full_state();
        assert!(deletes.iter().all(|m| matches!(m, SyncMsg::Delete { .. })));
        let sent = deletes.len();
        let n = flood(&mut p, 1, deletes);
        assert!(n <= 2, "{n} messages");
        assert_eq!(n, sent, "converged tombstones draw no reply");
    }

    #[test]
    fn unmergeable_content_for_a_tombstone_parks() {
        let mut probe = EgWalkerText::new("s");
        probe.edit_to("one\n");
        let v1 = probe.version();
        probe.edit_to("one\ntwo\n");
        let bad = |probe: &EgWalkerText| SyncMsg::TextDelta {
            path: "note.md".into(),
            ops: probe.encode_delta(&v1),
            vv: probe.version_vector(),
            origin: probe.origin(),
        };

        let mut a = Syncer::new("a");
        a.local_text("note.md", "x\n");
        a.local_delete("note.md").unwrap();
        let mut deletes = 0;
        let mut fed = 0;
        while a.parked_paths().is_empty() {
            let r = a.receive(bad(&probe));
            deletes += r.replies.iter().filter(|m| is_delete_of(m, "note.md")).count();
            fed += 1;
            assert!(fed < 32, "must park after the cap, not loop forever");
        }
        assert_eq!(deletes, MAX_RESYNC_REQUESTS as usize, "bounded re-asserts");
        assert_eq!(a.parked_paths(), vec!["note.md".to_string()]);
        assert!(is_noop(&a.receive(bad(&probe))), "a parked tombstone stays quiet");
        assert!(a.is_tombstoned("note.md"));

        let mut src = Syncer::new("s");
        src.local_text("note.md", "one\n");
        src.local_text("note.md", "one\ntwo\n");
        assert!(a.compare_hello(&src.hello()).unwrap().consistent(), "anti-entropy ignores it");
    }

    #[test]
    fn same_tomb_delete_import_preserves_resync_budget() {
        let path = "note.md";
        let mut peer = Syncer::new("receiver");
        peer.local_text(path, "old text\n");
        let SyncMsg::Delete { ids, seen, origin, vv, version, .. } = peer.local_delete(path).unwrap() else {
            panic!("expected tombstone");
        };
        let mut probe = EgWalkerText::new("different-author");
        probe.edit_to("one\n");
        let first = probe.version();
        probe.edit_to("one\ntwo\n");
        let bad = || SyncMsg::TextDelta {
            path: path.into(),
            ops: probe.encode_delta(&first),
            vv: probe.version_vector(),
            origin: probe.origin(),
        };
        let mut rebirths = recovery::RebirthCounter::default();
        let mut draft = |peer: &mut Syncer, msg| {
            peer.draft_text_with_resync(
                path,
                VisibleBase::Missing,
                DraftTextInput::Admitted(msg),
                &BTreeMap::new(),
                false,
                [0; 16],
                &mut rebirths,
            )
            .unwrap()
        };
        for _ in 0..32 {
            draft(&mut peer, bad());
        }
        assert!(peer.parked.contains(path));

        let update =
            SyncMsg::Delete { path: path.into(), ids: vec![ids[0].wrapping_add(1)], seen, origin, vv, version };
        let TextDraft::Planned(intent) = draft(&mut peer, update) else { panic!("expected a tombstone update") };
        let mut ordinary = Syncer::new("ordinary");
        ordinary.import_committed_text(&peer.durable(path).unwrap()).unwrap();
        for _ in 0..32 {
            ordinary.receive(bad());
        }
        ordinary.receive(SyncMsg::Delete {
            path: path.into(),
            ids: vec![ids[0].wrapping_add(1)],
            seen: Vec::new(),
            origin: None,
            vv: Vec::new(),
            version,
        });
        assert!(ordinary.parked.contains(path));
        peer.import_committed_text(intent.initial()).unwrap();
        assert!(peer.parked.contains(path), "same-tomb metadata import must not reset the budget");
        assert!(matches!(draft(&mut peer, bad()), TextDraft::Unchanged { replies } if replies.is_empty()));
    }

    #[test]
    fn overruled_delete_import_keeps_live_resync_parked() {
        const PATH: &str = "note.md";
        let mut peer = Syncer::new("receiver");
        let SyncMsg::TextDelta { ops, .. } = peer.local_text(PATH, "locally held\n").unwrap() else {
            panic!("expected text seed");
        };
        let live = peer.durable(PATH).unwrap();
        let DurableKind::Text { ops: live_ops } = &live.kind else { panic!("expected plain live text") };
        let mut probe = EgWalkerText::new("remote editor");
        assert!(probe.merge(&ops));
        probe.edit_to("locally held\nmissing edit\n");
        let missing = probe.version();
        probe.edit_to("locally held\nmissing edit\nlater edit\n");
        let bad = || SyncMsg::TextDelta {
            path: PATH.into(),
            ops: probe.encode_delta(&missing),
            vv: probe.version_vector(),
            origin: probe.origin(),
        };
        let mut rebirths = recovery::RebirthCounter::default();
        let cuts = BTreeMap::new();
        let mut draft = |peer: &mut Syncer, msg| {
            peer.draft_text_with_resync(
                PATH,
                peer.committed_text_base(PATH),
                DraftTextInput::Admitted(msg),
                &cuts,
                false,
                [0; 16],
                &mut rebirths,
            )
            .unwrap()
        };
        for _ in 0..=MAX_RESYNC_REQUESTS * RESYNC_FAILURES_PER_RETRY {
            assert!(matches!(draft(&mut peer, bad()), TextDraft::Unchanged { .. }));
        }
        assert!(peer.parked.contains(PATH), "the live path starts parked");

        let mut foreign = Syncer::new("foreign");
        for (i, content) in ["different text", "different rebirth"].into_iter().enumerate() {
            foreign.local_text(PATH, content).unwrap();
            let delete = foreign.local_delete(PATH).unwrap();
            let TextDraft::Planned(intent) = draft(&mut peer, delete) else { panic!("expected overruled Delete") };
            let record = intent.initial();
            let DurableKind::TextReborn { ops, past, .. } = &record.kind else {
                panic!("expected live text with deletion metadata")
            };
            assert_eq!(ops, live_ops);
            assert_eq!(record.disk, live.disk);
            assert_eq!(past.len(), i + 1);
            peer.import_committed_text(record).unwrap();
            assert_eq!(peer.durable(PATH).as_ref(), Some(record));
            assert!(
                matches!(draft(&mut peer, bad()), TextDraft::Unchanged { replies } if replies.is_empty()),
                "a failed merge after an overruled Delete must stay quiet"
            );
        }
    }

    /// `flood` restricted to the `online` peers (the rest are offline: they get nothing).
    fn flood_among(peers: &mut [Syncer], online: &[usize], from: usize, msgs: Vec<SyncMsg>) -> usize {
        let mut queue: std::collections::VecDeque<(usize, SyncMsg)> =
            msgs.into_iter().map(|m| (from, m)).collect();
        let mut n = 0;
        while let Some((src, m)) = queue.pop_front() {
            n += 1;
            assert!(n < 500, "message storm");
            for &i in online {
                if i == src {
                    continue;
                }
                for r in peers[i].receive(dup(&m)).replies {
                    queue.push_back((i, r));
                }
            }
        }
        n
    }

    /// A delta the deleter had already seen, arriving AFTER the (small) `Delete` at a peer that
    /// was behind — a chunked delta overtaken by its delete — must not revive the file; a
    /// genuinely newer edit still does.
    #[test]
    fn late_delta_the_deleter_saw_never_revives() {
        let mut p = vec![Syncer::new("a"), Syncer::new("b")];
        let mut c = Syncer::new("c");
        let t = p[0].local_text("x.md", "v1\n").unwrap();
        c.receive(dup(&t));
        flood(&mut p, 0, vec![t]);
        let d2 = p[0].local_text("x.md", "v1\nv2\n").unwrap(); // overtaken by the delete
        c.receive(dup(&d2));
        let d = p[0].local_delete("x.md").unwrap();
        flood(&mut p, 0, vec![d]);
        assert!(p[1].is_tombstoned("x.md"), "b was behind, proved stale, deleted");

        let r = p[1].receive(dup(&d2));
        assert!(r.change.is_none(), "the deleter saw this delta: no revival");
        assert!(p[1].is_tombstoned("x.md"));
        assert!(matches!(r.replies.as_slice(), [SyncMsg::Delete { .. }]), "re-asserts the delete");
        assert!(r.save.is_some(), "the kept doc grew: its record changes");

        let e = c.local_text("x.md", "v1\nv2\nv3 by c\n").unwrap();
        let r = p[1].receive(dup(&e));
        assert!(matches!(r.change, Some(Change::Write { .. })), "a newer edit beats the delete");
        assert_eq!(text_of(&p[1], "x.md").as_deref(), Some("v1\nv2\nv3 by c\n"));
    }

    /// Delete (id1) → re-create → delete (id2), with one peer offline holding the id1 tombstone
    /// and another offline holding the re-created copy. When both come back, the old id1 must
    /// not let the re-creator's `Restore` cancel id2: everyone ends deleted.
    #[test]
    fn stale_peers_from_different_delete_rounds_never_undo_the_latest_delete() {
        let mut p: Vec<Syncer> = ["a", "b", "c", "d", "e"].into_iter().map(Syncer::new).collect();
        let all = [0, 1, 2, 3, 4];
        let t = p[0].local_text("x.md", "v1\n").unwrap();
        flood_among(&mut p, &all, 0, vec![t]);
        let d1 = p[0].local_delete("x.md").unwrap();
        flood_among(&mut p, &all, 0, vec![d1]);
        assert!(p.iter().all(|s| s.is_tombstoned("x.md")));

        // d goes offline holding the id1 tombstone; b re-creates.
        let rec = p[1].local_text("x.md", "v2\n").unwrap();
        flood_among(&mut p, &[0, 1, 2, 4], 1, vec![rec]);
        for i in [0, 1, 2, 4] {
            assert_eq!(text_of(&p[i], "x.md").as_deref(), Some("v2\n"));
        }

        // e goes offline holding the re-created copy; c deletes it (id2).
        let d2 = p[2].local_delete("x.md").unwrap();
        flood_among(&mut p, &[0, 1, 2], 2, vec![d2]);
        assert!([0, 1, 2].iter().all(|&i| p[i].is_tombstoned("x.md")));

        // d returns (catch-up both ways), then e does.
        let live = [0, 1, 2, 3];
        let s = p[3].full_state();
        flood_among(&mut p, &live, 3, s);
        let s = p[0].full_state();
        flood_among(&mut p, &live, 0, s);
        let s = p[4].full_state();
        flood_among(&mut p, &all, 4, s);
        let s = p[0].full_state();
        flood_among(&mut p, &all, 0, s);
        for (i, s) in p.iter().enumerate() {
            assert!(s.is_tombstoned("x.md"), "peer {i} brought the deleted file back");
            assert!(text_of(s, "x.md").is_none());
        }
    }

    /// A peer away since BEFORE the first of two delete rounds comes back holding an OLDER copy
    /// of the round-1 doc. The latest tombstone (round 2, a different doc) can't judge it, so the
    /// round-1 tombstone each peer remembers (`past`, persisted) answers it: everyone ends deleted.
    #[test]
    fn returning_copy_older_than_an_earlier_round_delete_is_deleted() {
        let mut p: Vec<Syncer> = ["a", "b", "c", "f"].into_iter().map(Syncer::new).collect();
        let (all, live) = ([0, 1, 2, 3], [0, 1, 2]);
        let t = p[0].local_text("x.md", "v1\n").unwrap();
        flood_among(&mut p, &all, 0, vec![t]);
        // f goes away holding v1; a edits on, deletes (round 1); b re-creates; c deletes (round 2).
        let e = p[0].local_text("x.md", "v1\nv2\n").unwrap();
        flood_among(&mut p, &live, 0, vec![e]);
        let d1 = p[0].local_delete("x.md").unwrap();
        flood_among(&mut p, &live, 0, vec![dup(&d1)]);
        let rec = p[1].local_text("x.md", "new\n").unwrap();
        flood_among(&mut p, &live, 1, vec![rec]);
        let d2 = p[2].local_delete("x.md").unwrap();
        flood_among(&mut p, &live, 2, vec![d2]);
        assert!(live.iter().all(|&i| p[i].is_tombstoned("x.md")));

        let old_copy = p[3].full_state();
        flood_among(&mut p, &all, 3, old_copy.iter().map(dup).collect());
        let s = p[0].full_state();
        flood_among(&mut p, &all, 0, s);
        for (i, s) in p.iter().enumerate() {
            assert!(s.is_tombstoned("x.md"), "peer {i} brought round-1 content back");
        }

        // The round-1 tombstone survives a restart.
        let rec = p[2].durable("x.md").unwrap();
        assert!(matches!(&rec.kind, DurableKind::Deleted { past, .. } if !past.is_empty()));
        let mut c2 = Syncer::new("c2");
        assert!(matches!(c2.restore(rec, None, 0), Restored::Clean));
        let r = c2.receive(dup(&old_copy[0]));
        assert!(r.change.is_none());
        assert!(
            r.replies.iter().any(|m| matches!(m, SyncMsg::Delete { ids, .. } if *ids == delete_ids(&d1))),
            "answers with the round-1 Delete"
        );
    }

    /// While the path is live again (re-created), a returning copy of the doc deleted earlier must
    /// not win the origin conflict against the re-creation, whatever the agent ids.
    #[test]
    fn live_recreation_beats_a_returning_copy_of_the_deleted_doc() {
        // "z" (the original author) outranks "b~1" (the re-creation) in the origin rule.
        let mut p: Vec<Syncer> = ["z", "b", "f"].into_iter().map(Syncer::new).collect();
        let (all, live) = ([0, 1, 2], [0, 1]);
        let t = p[0].local_text("x.md", "old\n").unwrap();
        flood_among(&mut p, &all, 0, vec![t]);
        let d1 = p[0].local_delete("x.md").unwrap();
        flood_among(&mut p, &live, 0, vec![d1]);
        let rec = p[1].local_text("x.md", "new\n").unwrap();
        flood_among(&mut p, &live, 1, vec![rec]);

        let old_copy = p[2].full_state();
        flood_among(&mut p, &all, 2, old_copy);
        let s = p[1].full_state();
        flood_among(&mut p, &all, 1, s);
        for (i, s) in p.iter().enumerate() {
            assert_eq!(text_of(s, "x.md").as_deref(), Some("new\n"), "peer {i}");
            assert!(!s.is_tombstoned("x.md"));
        }
    }

    /// A peer that took a re-creation through the origin rule (never seeing the first delete)
    /// refuses that delete, since its doc is a different one, then accepts the delete of the
    /// re-creation. A returning copy of the FIRST doc must meet the first round's `Delete` there,
    /// not revive as new content against the second tombstone (which knows only the re-creation):
    /// such a revival's `Restore` dropped other peers' tombstones while the round-1 `past` they
    /// remember kept refusing its content, a stuck state with no record at all. Everyone ends
    /// deleted.
    #[test]
    fn refused_delete_of_another_doc_still_judges_its_returning_copy() {
        // "a" (the original author) is outranked by "r~1" (the re-creation) in the origin rule.
        let mut p: Vec<Syncer> = ["a", "b", "c", "r"].into_iter().map(Syncer::new).collect();
        let all = [0, 1, 2, 3];
        let t = p[0].local_text("x.md", "v1\n").unwrap();
        flood_among(&mut p, &all, 0, vec![t]);
        // a deletes (round 1); only r hears it, re-creates, and only b hears the re-creation.
        let d1 = p[0].local_delete("x.md").unwrap();
        flood_among(&mut p, &[0, 3], 0, vec![dup(&d1)]);
        let rec = p[3].local_text("x.md", "v2\n").unwrap();
        flood_among(&mut p, &[1, 3], 3, vec![rec]);
        assert_eq!(text_of(&p[1], "x.md").as_deref(), Some("v2\n"), "b took the re-creation");

        // The round-1 delete reaches b late: b's doc is another doc, which b keeps.
        let r = p[1].receive(dup(&d1));
        assert!(r.change.is_none() && !p[1].is_tombstoned("x.md"));
        assert!(matches!(r.replies.as_slice(), [SyncMsg::TextDelta { .. }]), "answers with its doc");
        // r deletes the re-creation (round 2); b accepts.
        let d2 = p[3].local_delete("x.md").unwrap();
        p[1].receive(dup(&d2));
        assert!(p[1].is_tombstoned("x.md"));

        // c, away since before round 1, comes back holding the round-1 doc.
        let old_copy = p[2].full_state();
        let r = p[1].receive(dup(&old_copy[0]));
        assert!(r.change.is_none(), "the round-1 doc never revives at b");
        assert!(p[1].is_tombstoned("x.md"));
        assert!(
            r.replies.iter().any(|m| matches!(m, SyncMsg::Delete { ids, .. } if *ids == delete_ids(&d1))),
            "b answers with the round-1 Delete"
        );

        flood_among(&mut p, &all, 2, old_copy);
        for i in all {
            let s = p[i].full_state();
            flood_among(&mut p, &all, i, s);
        }
        for (i, s) in p.iter().enumerate() {
            assert!(s.is_tombstoned("x.md"), "peer {i} brought x.md back");
            assert!(text_of(s, "x.md").is_none());
        }
    }

    /// A peer that joined after round 1 knows only the re-creation and its delete (round 2), so it
    /// takes a returning copy of the round-1 doc as new content and revives it. Peers that
    /// remember round 1 drop their tombstone on its `Restore`, then refuse its content with the
    /// round-1 `Delete`, which the reviver accepts. They hold nothing by then: one that answered
    /// that `Delete` with a `Restore` (its ids are ones it overruled) would cancel it everywhere,
    /// leaving no copy and no tombstone anywhere. Holding nothing, they keep it: everyone ends
    /// deleted.
    #[test]
    fn peer_holding_nothing_keeps_a_delete_it_once_overruled() {
        let mut p: Vec<Syncer> = ["a", "r", "c", "n"].into_iter().map(Syncer::new).collect();
        let all = [0, 1, 2, 3];
        let t = p[0].local_text("x.md", "v1\n").unwrap();
        flood_among(&mut p, &[0, 1, 2], 0, vec![t]);
        // c goes away holding v1; a deletes (round 1); r re-creates; n joins and catches up.
        let d1 = p[0].local_delete("x.md").unwrap();
        flood_among(&mut p, &[0, 1], 0, vec![dup(&d1)]);
        let rec = p[1].local_text("x.md", "v2\n").unwrap();
        flood_among(&mut p, &[0, 1], 1, vec![rec]);
        let s = p[1].full_state();
        flood_among(&mut p, &[0, 1, 3], 1, s);
        assert_eq!(text_of(&p[3], "x.md").as_deref(), Some("v2\n"));
        // r deletes the re-creation (round 2).
        let d2 = p[1].local_delete("x.md").unwrap();
        flood_among(&mut p, &[0, 1, 3], 1, vec![d2]);
        assert!([0, 1, 3].iter().all(|&i| p[i].is_tombstoned("x.md")));

        // c's round-1 copy reaches n first: n can't tell it from new content.
        let old_copy = p[2].full_state();
        let r = p[3].receive(dup(&old_copy[0]));
        assert!(matches!(r.change, Some(Change::Write { .. })), "n revives it");

        // A peer the revival's Restore left holding nothing keeps the round-1 Delete.
        let restore = SyncMsg::Restore { path: "x.md".into(), ids: p[3].superseded["x.md"].clone() };
        assert!(p[0].receive(dup(&restore)).save.is_some());
        assert!(!p[0].is_tombstoned("x.md") && text_of(&p[0], "x.md").is_none(), "a holds no live content");
        assert!(matches!(p[0].durable("x.md").unwrap().kind, DurableKind::TextReborn { ops, .. } if ops.is_empty()));
        assert!(p[0].current_path_reply("x.md").is_empty(), "no content-less Restore");
        let r = p[0].receive(dup(&d1));
        assert!(r.replies.is_empty(), "no content-less Restore");
        assert!(p[0].is_tombstoned("x.md"));

        flood_among(&mut p, &all, 3, vec![restore]);
        flood_among(&mut p, &all, 2, old_copy);
        for i in all {
            let s = p[i].full_state();
            flood_among(&mut p, &all, i, s);
        }
        for (i, s) in p.iter().enumerate() {
            assert!(s.is_tombstoned("x.md"), "peer {i} holds no tombstone for x.md");
            assert!(text_of(s, "x.md").is_none(), "peer {i} brought x.md back");
        }
    }

    /// Several deltas overtaken by their (small) `Delete`: a peer that is behind accepts the
    /// delete at once (its tips are dominated per agent by the deleter's frontier), and a late
    /// delta that is NOT the deleter's last one — so its tip isn't named in `t.vv` — still keeps
    /// the path deleted; a genuinely newer edit still revives it.
    #[test]
    fn late_deltas_short_of_the_deleters_frontier_never_revive() {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        let mut c = Syncer::new("c");
        let t = a.local_text("x.md", "v1\n").unwrap();
        b.receive(dup(&t));
        c.receive(dup(&t));
        let d2 = a.local_text("x.md", "v1\nv2\n").unwrap(); // overtaken
        c.receive(dup(&d2));
        let d3 = a.local_text("x.md", "v1\nv2\nv3\n").unwrap(); // overtaken
        c.receive(dup(&d3));
        let d = a.local_delete("x.md").unwrap();

        let r = b.receive(dup(&d));
        assert_eq!(r.change, Some(Change::Remove { path: "x.md".into() }), "behind, but seen by the deleter");
        let r = b.receive(dup(&d2));
        assert!(r.change.is_none(), "d2 is short of the deleter's frontier: no revival");
        assert!(b.is_tombstoned("x.md"));
        assert!(matches!(r.replies.as_slice(), [SyncMsg::Delete { .. }]));
        let r = b.receive(dup(&d3));
        assert!(r.change.is_none() && b.is_tombstoned("x.md"), "nor d3");

        // The same after a re-assert round (the tombstone's vv also names the behind peer's tip,
        // which `ops_since` CAN map — and so maps d2 as ahead of it).
        let mut q = Syncer::new("q");
        q.receive(dup(&t));
        let mut p = vec![a, q];
        flood(&mut p, 0, vec![dup(&d)]);
        assert!(p[1].is_tombstoned("x.md"));
        assert!(p[1].receive(dup(&d2)).change.is_none(), "d2 after a re-assert round: no revival");
        assert!(p[1].is_tombstoned("x.md"));

        let e = c.local_text("x.md", "v1\nv2\nv3\nv4 by c\n").unwrap();
        let r = b.receive(dup(&e));
        assert!(matches!(r.change, Some(Change::Write { .. })), "a newer edit beats the delete");
        assert_eq!(text_of(&b, "x.md").as_deref(), Some("v1\nv2\nv3\nv4 by c\n"));
    }

    // -- Images (v7): `.png` paths as tile images on the strategy channel -------------------------

    const IMG: &str = "att/pic.png";
    const RED: [u8; 4] = [255, 0, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const WHITE: [u8; 4] = [255, 255, 255, 255];

    /// A 128×128 white PNG, with `tiles` (tile coords) filled in their colours.
    fn png_with(tiles: &[((u32, u32), [u8; 4])]) -> Vec<u8> {
        let (w, h) = (128u32, 128u32);
        let mut px = WHITE.repeat((w * h) as usize);
        for &((tx, ty), c) in tiles {
            for y in ty * 64..(ty + 1) * 64 {
                for x in tx * 64..(tx + 1) * 64 {
                    let i = ((y * w + x) * 4) as usize;
                    px[i..i + 4].copy_from_slice(&c);
                }
            }
        }
        crate::file_types::binary::image::encode_rgba(w, h, &px)
    }

    fn pixel(png: &[u8], x: u32, y: u32) -> [u8; 4] {
        let img = crate::file_types::binary::image::decode_rgba(png).expect("a decodable PNG");
        let i = ((y * img.w + x) * 4) as usize;
        [img.px[i], img.px[i + 1], img.px[i + 2], img.px[i + 3]]
    }

    /// Deliver `to_a` / `to_b` via `receive`, forwarding replies until quiet. Returns the last
    /// `Change::Write` per path on each side.
    fn pump(
        a: &mut Syncer,
        b: &mut Syncer,
        mut to_a: Vec<SyncMsg>,
        mut to_b: Vec<SyncMsg>,
    ) -> (HashMap<String, Vec<u8>>, HashMap<String, Vec<u8>>) {
        let (mut got_a, mut got_b) = (HashMap::new(), HashMap::new());
        for round in 0.. {
            if to_a.is_empty() && to_b.is_empty() {
                break;
            }
            assert!(round < 32, "pump did not settle");
            let (mut next_a, mut next_b) = (Vec::new(), Vec::new());
            for m in to_a.drain(..) {
                let r = a.receive(m);
                if let Some(Change::Write { path, bytes }) = r.change {
                    got_a.insert(path, bytes);
                }
                next_b.extend(r.replies);
            }
            for m in to_b.drain(..) {
                let r = b.receive(m);
                if let Some(Change::Write { path, bytes }) = r.change {
                    got_b.insert(path, bytes);
                }
                next_a.extend(r.replies);
            }
            to_a = next_a;
            to_b = next_b;
        }
        (got_a, got_b)
    }

    /// Two peers holding the same base image.
    fn image_pair() -> (Syncer, Syncer) {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        let m = a.local_image(IMG, &png_with(&[])).expect("a new image ships");
        let (_, got_b) = pump(&mut a, &mut b, vec![], vec![m]);
        assert_eq!(pixel(&got_b[IMG], 10, 10), WHITE);
        (a, b)
    }

    #[test]
    fn image_edits_to_different_tiles_both_survive() {
        let (mut a, mut b) = image_pair();
        let ma = a.local_image(IMG, &png_with(&[((0, 0), RED)])).unwrap();
        let mb = b.local_image(IMG, &png_with(&[((1, 1), BLUE)])).unwrap();
        let (got_a, got_b) = pump(&mut a, &mut b, vec![mb], vec![ma]);
        for got in [&got_a[IMG], &got_b[IMG]] {
            assert_eq!(pixel(got, 10, 10), RED);
            assert_eq!(pixel(got, 70, 70), BLUE);
        }
        assert_eq!(a.durable(IMG).unwrap().disk, b.durable(IMG).unwrap().disk);
        assert!(matches!(a.durable(IMG).unwrap().kind, DurableKind::Image { .. }));
    }

    #[test]
    fn image_same_tile_conflict_is_lww() {
        let (mut a, mut b) = image_pair();
        let ma = a.local_image(IMG, &png_with(&[((0, 0), RED)])).unwrap();
        let mb = b.local_image(IMG, &png_with(&[((0, 0), BLUE)])).unwrap();
        pump(&mut a, &mut b, vec![mb], vec![ma]);
        let (da, db) = (a.durable(IMG).unwrap().disk, b.durable(IMG).unwrap().disk);
        assert_eq!(da, db, "same-tile conflict converges");
        // B edits again: its version is past both, so it wins everywhere.
        let mb = b.local_image(IMG, &png_with(&[((0, 0), GREEN)])).unwrap();
        let (got_a, _) = pump(&mut a, &mut b, vec![mb], vec![]);
        assert_eq!(pixel(&got_a[IMG], 10, 10), GREEN);
    }

    #[test]
    fn image_hello_digest_repairs_a_dropped_delta() {
        let (mut a, mut b) = image_pair();
        let _dropped = a.local_image(IMG, &png_with(&[((0, 0), RED)])).unwrap();
        let replies = a.receive(b.hello()).replies;
        assert!(
            replies.iter().any(|m| matches!(m, SyncMsg::StratAdvert { path, reply: true, .. } if path == IMG)),
            "a Hello is answered with a digest per held image"
        );
        let (_, got_b) = pump(&mut a, &mut b, vec![], replies);
        assert_eq!(pixel(&got_b[IMG], 10, 10), RED);
        assert_eq!(a.durable(IMG).unwrap().disk, b.durable(IMG).unwrap().disk);
    }

    #[test]
    fn image_full_state_catches_up_a_fresh_peer() {
        let mut a = Syncer::new("a");
        a.local_text("card.md", "hi\n");
        a.local_image(IMG, &png_with(&[((1, 0), BLUE)])).unwrap();
        let mut c = Syncer::new("c");
        let full = a.full_state();
        let (_, got_c) = pump(&mut a, &mut c, vec![], full);
        assert_eq!(pixel(&got_c[IMG], 70, 10), BLUE);
        assert_eq!(a.durable(IMG).unwrap().disk, c.durable(IMG).unwrap().disk);
    }

    #[test]
    fn image_delete_reaches_a_holder_and_concurrent_edit_wins() {
        // A plain delete removes B's identical copy.
        let (mut a, mut b) = image_pair();
        let del = a.local_delete(IMG).expect("a held image deletes");
        let r = b.receive(del);
        assert_eq!(r.change, Some(Change::Remove { path: IMG.into() }));
        assert!(b.is_tombstoned(IMG) && b.durable(IMG).is_some());

        // A delete racing B's edit: B's edit wins, and A revives it.
        let (mut a, mut b) = image_pair();
        let del = a.local_delete(IMG).unwrap();
        let mb = b.local_image(IMG, &png_with(&[((1, 1), BLUE)])).unwrap();
        let (got_a, _) = pump(&mut a, &mut b, vec![mb], vec![del]);
        assert!(!a.is_tombstoned(IMG) && !b.is_tombstoned(IMG));
        assert_eq!(pixel(&got_a[IMG], 70, 70), BLUE);
        assert_eq!(a.durable(IMG).unwrap().disk, b.durable(IMG).unwrap().disk);
    }

    #[test]
    fn image_stale_holder_is_deleted_after_one_extra_round() {
        let (mut a, mut b) = image_pair();
        let _missed = a.local_image(IMG, &png_with(&[((0, 0), RED)])).unwrap();
        let del = a.local_delete(IMG).unwrap();
        // B holds the base A had moved past: it can't prove it's stale, so it answers with its
        // state; A finds it dominated by the deleted image, learns its fingerprint, re-asserts.
        let r = b.receive(del);
        assert!(r.change.is_none());
        let (got_a, got_b) = pump(&mut a, &mut b, r.replies, vec![]);
        assert!(got_a.is_empty() && got_b.is_empty(), "nothing is revived");
        assert!(a.is_tombstoned(IMG) && b.is_tombstoned(IMG), "B deleted after the extra round");

        // Now A's edit push, delayed (a lazy-edge repair, a relay), finally reaches B. B kept
        // the base; base + that tile is exactly what A deleted: B stays deleted, writes nothing.
        let r = b.receive(dup(&_missed));
        assert!(r.change.is_none(), "a late patch the deleter had seen never revives");
        assert!(b.is_tombstoned(IMG));
        assert!(r.replies.iter().all(|m| matches!(m, SyncMsg::Delete { .. })));
    }

    /// The deleter edited again after the push that arrives late: base + that tile isn't what
    /// it deleted, but nothing in the late patch is past the delete's version — still stale.
    #[test]
    fn image_late_patch_older_than_the_delete_never_revives() {
        let (mut a, mut b) = image_pair();
        let late = a.local_image(IMG, &png_with(&[((0, 0), RED)])).unwrap();
        a.local_image(IMG, &png_with(&[((0, 0), RED), ((1, 0), GREEN)])).unwrap();
        let del = a.local_delete(IMG).unwrap();
        let r = b.receive(del);
        pump(&mut a, &mut b, r.replies, vec![]);
        assert!(b.is_tombstoned(IMG));
        let r = b.receive(late);
        assert!(r.change.is_none() && b.is_tombstoned(IMG));
    }

    /// A noise image of `w × h` (incompressible, so its tiles span several ~1 MiB patches).
    fn noise_png(w: u32, h: u32, seed: u32) -> Vec<u8> {
        let mut x = seed;
        let mut px = vec![0u8; (w * h * 4) as usize];
        for b in px.iter_mut() {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *b = x as u8;
        }
        crate::file_types::binary::image::encode_rgba(w, h, &px)
    }

    /// A peer grows the image to a size whose push spans several patches; only the first has
    /// arrived. Re-observing (or restoring from) the old-size file must not stamp the cells
    /// still missing as fresh transparent tiles — that would erase the grow everywhere. A
    /// fresh peer holding only that piece (never written to disk) isn't an offline delete.
    #[test]
    fn image_incomplete_grow_is_never_overwritten_by_holes() {
        let (mut a, mut b) = image_pair();
        let grow = b.local_image_outcome(IMG, &noise_png(1024, 1024, 7)).msgs;
        assert!(grow.len() >= 3, "{} patches", grow.len());
        let r = a.receive(dup(&grow[0]));
        assert!(r.change.is_none(), "an incomplete picture isn't written");
        let out = a.local_image_outcome(IMG, &png_with(&[]));
        assert!(out.msgs.is_empty(), "no tiles pushed: {} messages", out.msgs.len());
        assert!(out.write_back.is_none(), "no picture with holes is written back");

        let rec = a.durable(IMG).unwrap();
        let mut restarted = Syncer::new("a2");
        assert!(matches!(restarted.restore(rec, Some(&png_with(&[])), 0), Restored::Clean));
        assert!(restarted.local_image_outcome(IMG, &png_with(&[])).msgs.is_empty());

        let mut fresh = Syncer::new("c");
        fresh.receive(dup(&grow[0]));
        let rec = fresh.durable(IMG).unwrap();
        let mut back = Syncer::new("c2");
        assert!(matches!(back.restore(rec, None, 0), Restored::Clean), "not an offline delete");
        assert!(!back.is_tombstoned(IMG));
        // The rest arrives: the whole grow lands, once.
        let mut writes = 0;
        for m in &grow[1..] {
            if matches!(a.receive(dup(m)).change, Some(Change::Write { .. })) {
                writes += 1;
            }
        }
        assert_eq!(writes, 1);
        assert_eq!(a.durable(IMG).unwrap().disk, b.durable(IMG).unwrap().disk);
    }

    /// A hostile `Delete` version is capped, so a later re-creation's clock can't overflow.
    #[test]
    fn image_remote_delete_version_is_capped() {
        let (_, mut b) = image_pair();
        b.receive(SyncMsg::Delete {
            path: IMG.into(),
            ids: vec![1],
            seen: vec![b.images[IMG].fingerprint()],
            origin: None,
            vv: vec![],
            version: u64::MAX,
        });
        assert!(b.is_tombstoned(IMG));
        assert_eq!(b.tombs[IMG].t.version, crate::file_types::binary::image::MAX_VERSION);
    }

    /// Patches for a tombstone that never complete (an incomplete holder) are dropped after a
    /// few Hello rounds instead of being kept forever.
    #[test]
    fn image_tombstone_drops_pending_pieces_after_a_few_rounds() {
        let (mut a, mut b) = image_pair();
        let del = a.local_delete(IMG).unwrap();
        let mut c = Syncer::new("c");
        c.receive(del);
        let piece = b.local_image(IMG, &png_with(&[((1, 1), BLUE)])).unwrap();
        assert!(c.receive(piece).change.is_none());
        assert!(c.tombs[IMG].pending.is_some(), "kept while it may complete");
        for _ in 0..=TOMB_PENDING_ROUNDS {
            c.receive(Syncer::new("x").hello());
        }
        assert!(c.tombs[IMG].pending.is_none(), "dropped after the rounds");
    }

    #[test]
    fn image_record_restores_clean_changed_and_deleted() {
        let mut a = Syncer::new("a");
        let base = png_with(&[((0, 0), RED)]);
        a.local_image(IMG, &base).unwrap();
        let rec = a.durable(IMG).unwrap();

        let mut clean = Syncer::new("r1");
        assert!(matches!(clean.restore(rec.clone(), Some(&base), 0), Restored::Clean));
        assert_eq!(clean.durable(IMG).unwrap().disk, rec.disk);

        let mut changed = Syncer::new("r2");
        let edited = png_with(&[((0, 0), RED), ((1, 1), BLUE)]);
        let Restored::Changed(SyncMsg::StratDelta { path, .. }) = changed.restore(rec.clone(), Some(&edited), 0) else {
            panic!("an offline edit is a local change")
        };
        assert_eq!(path, IMG);

        let mut deleted = Syncer::new("r3");
        assert!(matches!(deleted.restore(rec, None, 0), Restored::Deleted(SyncMsg::Delete { .. })));
        let tomb_rec = deleted.durable(IMG).unwrap();
        let DurableKind::Deleted { ops, .. } = &tomb_rec.kind else { panic!("a Deleted record") };
        assert!(!ops.is_empty(), "the deleted image is kept");
        let mut again = Syncer::new("r4");
        assert!(matches!(again.restore(tomb_rec, None, 0), Restored::Clean));
        assert!(again.is_tombstoned(IMG));
    }

    #[test]
    fn image_recreation_overrules_the_old_delete() {
        let (mut a, mut b) = image_pair();
        let del = a.local_delete(IMG).unwrap();
        let old = dup(&del);
        b.receive(del);
        assert!(b.is_tombstoned(IMG));
        let m = a.local_image(IMG, &png_with(&[((1, 0), GREEN)])).expect("re-creation ships");
        assert!(!a.is_tombstoned(IMG));
        // B replays the old Delete: A answers Restore plus its full state.
        let r = a.receive(old);
        assert!(r.change.is_none());
        assert!(matches!(&r.replies[0], SyncMsg::Restore { path, .. } if path == IMG));
        assert!(matches!(&r.replies[1], SyncMsg::StratDelta { path, .. } if path == IMG));
        let (_, got_b) = pump(&mut a, &mut b, vec![], vec![m]);
        assert!(!b.is_tombstoned(IMG));
        assert_eq!(pixel(&got_b[IMG], 70, 10), GREEN);
    }

    #[test]
    fn image_paths_ignore_v6_lww_and_hello_inventory() {
        let mut s = Syncer::new("a");
        let r = s.receive(SyncMsg::Lww { path: "x.png".into(), version: 99, bytes: png_with(&[]) });
        assert!(r.change.is_none() && r.replies.is_empty() && r.save.is_none());
        assert!(s.durable("x.png").is_none());
        let hello = SyncMsg::Hello { versions: vec![], lww_versions: vec![("x.png".into(), 99)] };
        assert!(s.compare_hello(&hello).unwrap().consistent());
        assert!(is_image_path("A/B.PNG") && !is_image_path("a.png.md") && !is_image_path("a.jpg"));
    }

    #[test]
    fn local_image_ignores_undecodable_bytes() {
        let mut s = Syncer::new("a");
        let g = s.generation();
        assert!(s.local_image(IMG, b"not a png").is_none());
        assert!(s.local_image(IMG, b"").is_none());
        assert!(s.durable(IMG).is_none());
        assert_eq!(s.generation(), g);
        assert!(s.local_image(".hidden/x.png", &png_with(&[])).is_none());
    }

    /// A peer that tombstoned an image it never held judges a late copy by version: the
    /// create patch arriving after the delete (versions ≤ the deleter's clock) stays deleted.
    #[test]
    fn image_never_held_tombstone_rejects_a_late_old_copy() {
        let mut a = Syncer::new("a");
        let create = a.local_image(IMG, &png_with(&[])).unwrap();
        a.local_image(IMG, &png_with(&[((0, 0), RED)])).unwrap();
        let del = a.local_delete(IMG).unwrap();
        let mut c = Syncer::new("c");
        assert!(c.receive(del).change.is_none());
        assert!(c.is_tombstoned(IMG));
        let r = c.receive(create);
        assert!(r.change.is_none(), "the old copy is not revived");
        assert!(c.is_tombstoned(IMG));
        assert!(matches!(&r.replies[..], [SyncMsg::Delete { .. }]), "its holder is told again");
    }

    /// A tombstone never revives into a picture with holes: a new but partial patch waits
    /// for the rest; a revival from the deleter (re-stamped past the delete) is accepted by a
    /// peer that never held the image.
    #[test]
    fn image_tombstone_revives_only_a_complete_image() {
        // A and B hold the base; A deletes while B edits one tile (a one-tile push).
        let (mut a, mut b) = image_pair();
        let del = a.local_delete(IMG).unwrap();
        let mut c = Syncer::new("c");
        c.receive(dup(&del));
        let push = b.local_image(IMG, &png_with(&[((1, 1), BLUE)])).unwrap();
        // C never held the image: one tile can't make a picture.
        let r = c.receive(dup(&push));
        assert!(r.change.is_none() && c.is_tombstoned(IMG));
        // A kept the deleted image: base + B's tile is complete — B's concurrent edit wins.
        let r = a.receive(push);
        assert!(matches!(r.change, Some(Change::Write { .. })));
        assert!(!a.is_tombstoned(IMG));
        // A's revival is a fresh write: C (judging by version alone) takes it.
        let (_, got_c) = pump(&mut a, &mut c, vec![], r.replies);
        assert!(!c.is_tombstoned(IMG));
        assert_eq!(pixel(&got_c[IMG], 70, 70), BLUE);
        assert_eq!(a.durable(IMG).unwrap().disk, c.durable(IMG).unwrap().disk);
        let _ = b.receive(del);
    }

    /// A big image's catch-up is several ~1 MiB patches (under the mesh's per-message
    /// limit), and a fresh peer writes the file once, when the picture is complete.
    #[test]
    fn image_full_state_is_chunked_and_written_once_complete() {
        let mut x: u32 = 0x1234_5678;
        let mut px = vec![0u8; 1024 * 1024 * 4];
        for b in px.iter_mut() {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *b = x as u8;
        }
        let big = crate::file_types::binary::image::encode_rgba(1024, 1024, &px);
        let mut a = Syncer::new("a");
        let out = a.local_image_outcome(IMG, &big);
        assert!(out.msgs.len() >= 4, "the first push is chunked too: {}", out.msgs.len());
        let full: Vec<SyncMsg> = a.full_state().into_iter().filter(|m| matches!(m, SyncMsg::StratDelta { .. })).collect();
        assert!(full.len() >= 4);
        let mut c = Syncer::new("c");
        let mut writes = 0;
        for m in full {
            assert!(postcard::to_allocvec(&m).unwrap().len() < 2 << 20);
            if matches!(c.receive(m).change, Some(Change::Write { .. })) {
                writes += 1;
            }
        }
        assert_eq!(writes, 1, "one write, once complete");
        assert_eq!(a.durable(IMG).unwrap().disk, c.durable(IMG).unwrap().disk);
    }

    /// Re-saving a stale copy (taken before a peer's merged edit) doesn't revert the merged
    /// tile: nothing is sent for it, and the driver gets the merged bytes to write back.
    #[test]
    fn image_stale_resave_keeps_the_merged_tile_and_writes_it_back() {
        let (mut a, mut b) = image_pair();
        let red = b.local_image(IMG, &png_with(&[((0, 0), RED)])).unwrap();
        a.receive(red);
        let out = a.local_image_outcome(IMG, &png_with(&[]));
        assert!(out.msgs.is_empty(), "nothing to send");
        let back = out.write_back.expect("the merged image goes back to disk");
        assert_eq!(pixel(&back, 10, 10), RED);
        let out = a.local_image_outcome(IMG, b"junk");
        assert!(out.undecodable && out.msgs.is_empty() && out.write_back.is_none());
    }

    /// A swarm-wide Hello draws one digest per holder; a peer that differs answers ONE of
    /// them, with a grid addressed to that holder, and only that holder sends the tiles.
    #[test]
    fn image_digest_answers_are_addressed_and_deduped() {
        let (mut a, mut b) = image_pair();
        let mut c = Syncer::new("c");
        let full = a.full_state();
        pump(&mut a, &mut c, vec![], full);
        let mut x = Syncer::new("x"); // holds nothing
        let hello = x.hello();
        let from_a = a.receive(dup(&hello)).replies;
        let from_b = b.receive(dup(&hello)).replies;
        x.receive(dup(&hello)); // a new round
        let mut asks = Vec::new();
        for m in from_a.iter().chain(&from_b) {
            asks.extend(x.receive(dup(m)).replies);
        }
        assert_eq!(asks.len(), 1, "one answer for two identical digests: {}", asks.len());
        let SyncMsg::StratAdvert { sv, .. } = &asks[0] else { panic!("a grid") };
        let Some(ImageSv::GridTo { to, from, .. }) = TileImage::parse_sv(sv) else { panic!("addressed") };
        assert_eq!((to.as_str(), from.as_str()), ("a", "x"));
        // Only the addressee answers.
        assert!(b.receive(dup(&asks[0])).replies.is_empty());
        assert!(c.receive(dup(&asks[0])).replies.is_empty());
        let (got_x, _) = pump(&mut x, &mut a, vec![], vec![dup(&asks[0])]);
        let _ = got_x;
        assert_eq!(a.durable(IMG).unwrap().disk, x.durable(IMG).unwrap().disk);
    }

    /// An image holder answers a re-asserted `Delete` (sent by every tombstoned peer) with its
    /// state once per round, not once per sender.
    #[test]
    fn image_holder_answers_a_repeated_delete_once_per_round() {
        let (mut a, mut b) = image_pair();
        let del = a.local_delete(IMG).unwrap();
        b.local_image(IMG, &png_with(&[((1, 1), BLUE)])).unwrap();
        assert!(!b.receive(dup(&del)).replies.is_empty(), "the concurrent edit answers");
        assert!(b.receive(dup(&del)).replies.is_empty(), "the same delete again: no second answer");
        b.receive(a.hello());
        assert!(!b.receive(del).replies.is_empty(), "a new round re-arms it");
    }
}

#[cfg(test)]
mod wal_sync {
    use super::*;

    fn dup(m: &SyncMsg) -> SyncMsg {
        postcard::from_bytes(&postcard::to_allocvec(m).unwrap()).unwrap()
    }

    fn wal_msgs(replies: &[SyncMsg]) -> Vec<&SyncMsg> {
        replies.iter().filter(|m| matches!(m, SyncMsg::WalFrames { .. })).collect()
    }

    fn frame_count(msgs: &[&SyncMsg]) -> usize {
        msgs.iter().map(|m| if let SyncMsg::WalFrames { frames, .. } = m { frames.len() } else { 0 }).sum()
    }

    fn at_lines(text: &str) -> usize {
        text.lines().filter(|l| l.starts_with('@')).count()
    }

    #[test]
    fn local_append_reaches_a_peer_and_materializes() {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        let m = a.local_wal("log.wal", &["x", "y"]).unwrap();
        let r = b.receive(m);
        match r.change {
            Some(Change::Write { path, bytes }) => {
                assert_eq!(path, "log.wal");
                assert_eq!(at_lines(&String::from_utf8(bytes).unwrap()), 2);
            }
            other => panic!("expected a Write, got {other:?}"),
        }
        assert!(r.save.is_none(), "a .wal file keeps no durable record");
        assert_eq!(b.wal_text("log.wal"), a.wal_text("log.wal"));
    }

    #[test]
    fn hello_pulls_missing_frames_both_ways() {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        a.local_wal("log.wal", &["a1"]).unwrap();
        a.local_wal("log.wal", &["a2"]).unwrap();
        b.local_wal("log.wal", &["b1"]).unwrap();

        let to_b = a.receive(b.hello()).replies;
        let to_b = wal_msgs(&to_b);
        assert_eq!(frame_count(&to_b), 2, "A answers with its 2 frames");
        for m in to_b {
            b.receive(dup(m));
        }
        let to_a = b.receive(a.hello()).replies;
        let to_a = wal_msgs(&to_a);
        assert_eq!(frame_count(&to_a), 1, "B answers with the frame A lacks");
        for m in to_a {
            a.receive(dup(m));
        }
        assert_eq!(a.wal_text("log.wal"), b.wal_text("log.wal"));
        assert!(a.compare_hello(&b.hello()).unwrap().consistent());
        assert!(b.compare_hello(&a.hello()).unwrap().consistent());
    }

    #[test]
    fn compare_hello_wal_directions() {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        a.local_wal("log.wal", &["x"]).unwrap();
        let c = b.compare_hello(&a.hello()).unwrap();
        assert!(c.they_ahead && !c.we_ahead);
        let c = a.compare_hello(&b.hello()).unwrap();
        assert!(c.we_ahead && !c.they_ahead);
        b.receive(a.full_state().remove(0));
        assert!(a.compare_hello(&b.hello()).unwrap().consistent());
        assert!(b.compare_hello(&a.hello()).unwrap().consistent());
    }

    #[test]
    fn gapped_frames_wait_and_are_repaired_by_hello() {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        a.local_wal("log.wal", &["1"]).unwrap();
        a.local_wal("log.wal", &["2"]).unwrap();
        let third = a.local_wal("log.wal", &["3"]).unwrap();
        let r = b.receive(third);
        assert!(r.change.is_none() && r.replies.is_empty() && r.save.is_none(), "a gapped frame waits");
        let SyncMsg::Hello { versions, .. } = b.hello() else { unreachable!() };
        assert!(versions.iter().all(|(p, _)| p != "log.wal"), "no contiguous prefix to advertise");

        let replies = a.receive(b.hello()).replies;
        let replies = wal_msgs(&replies);
        assert_eq!(frame_count(&replies), 3);
        for m in replies {
            b.receive(dup(m));
        }
        assert_eq!(b.wal_text("log.wal"), a.wal_text("log.wal"));
        assert_eq!(at_lines(&b.wal_text("log.wal").unwrap()), 3);
    }

    #[test]
    fn view_is_deterministic_across_arrival_orders() {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        let mut c = Syncer::new("c");
        let mut sent = Vec::new();
        for i in 0..3 {
            sent.push(a.local_wal("log.wal", &[&format!("a{i}")]).unwrap());
            sent.push(b.local_wal("log.wal", &[&format!("b{i}")]).unwrap());
        }
        for m in sent.iter().rev() {
            c.receive(dup(m));
        }
        for m in &sent {
            a.receive(dup(m));
            b.receive(dup(m));
        }
        let ta = a.wal_text("log.wal").unwrap();
        assert_eq!(at_lines(&ta), 6);
        assert_eq!(b.wal_text("log.wal").unwrap(), ta);
        assert_eq!(c.wal_text("log.wal").unwrap(), ta);
        let last = |s: &Syncer| s.wal_entries("log.wal").last().map(|f| f.payload.clone());
        assert_eq!(last(&a), last(&b));
        assert_eq!(last(&a), last(&c));
    }

    #[test]
    fn full_state_catches_up_a_fresh_peer() {
        let mut a = Syncer::new("a");
        a.local_wal("log.wal", &["x", "y", "z"]).unwrap();
        a.local_text("n.md", "hi");
        let mut fresh = Syncer::new("f");
        for m in a.full_state() {
            fresh.receive(m);
        }
        assert_eq!(fresh.wal_text("log.wal"), a.wal_text("log.wal"));
    }

    #[test]
    fn observe_frames_raw_lines_and_keeps_the_tail() {
        let mut a = Syncer::new("a");
        let obs = a.wal_observe("log.wal", "@junk\nhello\n\\@at\npartial");
        let Some(SyncMsg::WalFrames { frames, .. }) = &obs.msg else { panic!("expected WalFrames") };
        let payloads: Vec<&[u8]> = frames.iter().map(|f| f.payload.as_slice()).collect();
        assert_eq!(payloads, vec![&b"hello"[..], &b"@at"[..]]);
        assert!(obs.rewrite);
        assert!(obs.text.ends_with("partial"));
        assert_eq!(at_lines(&obs.text), 2);
        assert_eq!(obs.rejected, 0);
        assert_eq!(obs.junk, 1, "the malformed @ line is reported, not dropped silently");

        let again = a.wal_observe("log.wal", &obs.text);
        assert!(again.msg.is_none());
        assert!(!again.rewrite);
    }

    #[test]
    fn equivocation_is_detected_and_repaired_by_hello() {
        let frame = |payload: &[u8]| crate::file_types::wal::Frame { writer: "w".into(), seq: 0, deps: vec![], payload: payload.to_vec() };
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        a.receive(SyncMsg::WalFrames { path: "log.wal".into(), frames: vec![frame(b"a longer payload")] });
        b.receive(SyncMsg::WalFrames { path: "log.wal".into(), frames: vec![frame(b"q")] });
        let c = a.compare_hello(&b.hello()).unwrap();
        assert!(c.we_ahead && c.they_ahead, "same watermarks, different frames: both sides re-send");
        for m in wal_msgs(&b.receive(a.hello()).replies) {
            a.receive(dup(m));
        }
        for m in wal_msgs(&a.receive(b.hello()).replies) {
            b.receive(dup(m));
        }
        assert_eq!(a.wal_text("log.wal"), b.wal_text("log.wal"));
        assert_eq!(a.wal_entries("log.wal")[0].payload, b"q", "the smaller encoding wins");
        assert!(a.compare_hello(&b.hello()).unwrap().consistent());
        assert!(b.compare_hello(&a.hello()).unwrap().consistent());
    }

    #[test]
    fn forged_future_frame_cant_freeze_our_appends() {
        let mut a = Syncer::new("a");
        let forged = crate::file_types::wal::Frame { writer: "a".into(), seq: 7, deps: vec![], payload: b"forged".to_vec() };
        a.receive(SyncMsg::WalFrames { path: "log.wal".into(), frames: vec![forged] });
        a.local_wal("log.wal", &["mine"]).unwrap();
        let entries = a.wal_entries("log.wal");
        assert_eq!(entries.len(), 1, "our append linearizes; the forged one waits on its gap");
        assert_eq!((entries[0].seq, entries[0].payload.as_slice()), (0, &b"mine"[..]));
    }

    #[test]
    fn bulk_raw_appends_are_linear() {
        // `cat big >> log.wal`: framing k raw lines must not re-linearize the log per line.
        let mut a = Syncer::new("a");
        let text: String = (0..20_000).map(|i| format!("line {i}\n")).collect();
        let t = std::time::Instant::now();
        let obs = a.wal_observe("log.wal", &text);
        let took = t.elapsed();
        let Some(SyncMsg::WalFrames { frames, .. }) = obs.msg else { panic!("expected frames") };
        assert_eq!(frames.len(), 20_000);
        assert_eq!(a.wal_entries("log.wal").len(), 20_000);
        assert!(frames[1..].iter().all(|f| f.deps == vec![(f.writer.clone(), f.seq - 1)]));
        assert!(took < std::time::Duration::from_secs(10), "framing 20k raw lines took {took:?}");
    }

    #[test]
    fn observe_never_replaces_a_held_frame() {
        let mut a = Syncer::new("a");
        a.local_wal("log.wal", &["a long payload"]).unwrap();
        let held = a.wal_text("log.wal").unwrap();
        // An edit of the held line to a payload with a SMALLER encoding (equivocation would let
        // it win): a local snapshot must never rewrite history.
        let edited = held.replace("a long payload", "x");
        let obs = a.wal_observe("log.wal", &edited);
        assert!(obs.msg.is_none(), "nothing new to broadcast");
        assert!(obs.rewrite, "the file is restored from the held frame");
        assert_eq!(obs.text, held);
        assert_eq!(a.wal_text("log.wal").unwrap(), held);
    }

    #[test]
    fn observe_rejects_oversized_raw_lines() {
        let mut a = Syncer::new("a");
        let big = "x".repeat(crate::file_types::wal::WAL_MAX_PAYLOAD + 1) + "\n";
        let obs = a.wal_observe("log.wal", &big);
        assert_eq!(obs.rejected, 1);
        assert!(obs.msg.is_none());
        assert!(a.wal_text("log.wal").is_none());
    }

    #[test]
    fn local_wal_refuses_bad_input() {
        let mut a = Syncer::new("a");
        assert!(a.local_wal("a.md", &["x"]).is_none());
        assert!(a.local_wal(".x/log.wal", &["x"]).is_none());
        assert!(a.local_wal("log.wal", &["a\nb"]).is_none());
        assert!(a.local_wal("log.wal", &[]).is_none());

        let mut spaced = Syncer::new("a b");
        let Some(SyncMsg::WalFrames { frames, .. }) = spaced.local_wal("log.wal", &["x"]) else {
            panic!("expected WalFrames")
        };
        assert!(crate::file_types::wal::valid_writer(&frames[0].writer));
    }

    #[test]
    fn wal_paths_never_tombstone() {
        let mut a = Syncer::new("a");
        a.local_wal("log.wal", &["x"]).unwrap();
        let before = a.wal_text("log.wal");
        assert!(a.local_delete("log.wal").is_none());
        let del = SyncMsg::Delete {
            path: "log.wal".into(),
            ids: vec![1],
            seen: vec![],
            origin: None,
            vv: vec![],
            version: 0,
        };
        let r = a.receive(del);
        assert!(r.change.is_none() && r.replies.is_empty() && r.save.is_none());
        let r = a.receive(SyncMsg::Restore { path: "log.wal".into(), ids: vec![1] });
        assert!(r.change.is_none() && r.replies.is_empty() && r.save.is_none());
        assert!(!a.is_tombstoned("log.wal"));
        assert!(a.tombstoned_paths().is_empty());
        assert_eq!(a.wal_text("log.wal"), before);
        assert!(a.durable("log.wal").is_none());
        let rec = DurablePath { path: "log.wal".into(), kind: DurableKind::Lww { version: 1 }, disk: [0; 32] };
        assert!(matches!(a.restore(rec, Some(b"x"), 0), Restored::Unusable));
    }

    #[test]
    fn v6_lww_copy_of_a_wal_path_is_ignored() {
        let mut a = Syncer::new("a");
        let r = a.receive(SyncMsg::Lww { path: "log.wal".into(), version: 5, bytes: b"x".to_vec() });
        assert!(r.change.is_none());
        let SyncMsg::Hello { lww_versions, .. } = a.hello() else { unreachable!() };
        assert!(lww_versions.is_empty());
        let empty = Syncer::new("e");
        let cmp = empty.compare_hello(&SyncMsg::Hello { versions: vec![], lww_versions: vec![("log.wal".into(), 5)] });
        assert!(cmp.unwrap().consistent());
    }

    #[test]
    fn invalid_frames_are_dropped() {
        let mut a = Syncer::new("a");
        let bad = vec![
            crate::file_types::wal::Frame { writer: "w".into(), seq: 0, deps: vec![], payload: b"a\nb".to_vec() },
            crate::file_types::wal::Frame { writer: "a b".into(), seq: 0, deps: vec![], payload: b"x".to_vec() },
        ];
        let r = a.receive(SyncMsg::WalFrames { path: "log.wal".into(), frames: bad });
        assert!(r.change.is_none() && r.replies.is_empty() && r.save.is_none());
        assert!(a.wal_text("log.wal").is_none());
    }

    #[test]
    fn frames_past_the_per_message_cap_are_dropped() {
        let mut a = Syncer::new("a");
        let frames: Vec<crate::file_types::wal::Frame> = (0..WAL_MAX_FRAMES_PER_MSG as u64 + 10)
            .map(|seq| crate::file_types::wal::Frame { writer: "w".into(), seq, deps: vec![], payload: b"x".to_vec() })
            .collect();
        a.receive(SyncMsg::WalFrames { path: "log.wal".into(), frames });
        assert_eq!(a.wal_entries("log.wal").len(), WAL_MAX_FRAMES_PER_MSG);
    }

    #[test]
    fn duplicate_frames_move_nothing() {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        let m = a.local_wal("log.wal", &["x"]).unwrap();
        assert!(b.receive(dup(&m)).change.is_some());
        let g = b.generation();
        let r = b.receive(m);
        assert!(r.change.is_none() && r.replies.is_empty() && r.save.is_none());
        assert_eq!(b.generation(), g);
    }
}

#[cfg(test)]
mod read_requests {
    use super::*;

    #[test]
    fn a_readers_hello_is_never_ahead_of_a_member_but_escalates_a_view_only_peer() {
        let ahead = HelloCmp { we_ahead: false, they_ahead: true };
        assert!(ahead.from_reader(false).unwrap().consistent(), "a member settles with a reader");
        assert!(ahead.from_reader(true).is_none(), "a view-only peer doesn't count an ahead reader");
        let behind = HelloCmp { we_ahead: true, they_ahead: false };
        let c = behind.from_reader(true).unwrap();
        assert!(c.we_ahead && !c.they_ahead);
    }

    #[test]
    fn only_hello_and_resync_are_read_requests() {
        assert!(SyncMsg::Hello { versions: vec![], lww_versions: vec![] }.is_read_request());
        assert!(SyncMsg::Resync { path: "x.md".into() }.is_read_request());
        assert!(!SyncMsg::Lww { path: "s.bin".into(), version: 1, bytes: vec![] }.is_read_request());
        assert!(!SyncMsg::TextDelta {
            path: "x.md".into(),
            ops: vec![],
            vv: vec![],
            origin: Default::default(),
        }
        .is_read_request());
        assert!(!SyncMsg::Delete {
            path: "x.md".into(),
            ids: vec![],
            seen: vec![],
            origin: Default::default(),
            vv: vec![],
            version: 0,
        }
        .is_read_request());
        assert!(!SyncMsg::Restore { path: "x.md".into(), ids: vec![] }.is_read_request());
        assert!(!SyncMsg::StratAdvert { path: "x.md".into(), sv: vec![], reply: true }.is_read_request());
    }

    #[test]
    fn recovery_hello_does_not_advance_blocked_peer_vectors() {
        let mut committed = Syncer::new("committed");
        let mut local = Syncer::new("local");
        for path in ["blocked.md", "missing-from-hello.md", "live.md"] {
            committed.local_text(path, "committed text").unwrap();
            local.import_committed_text(&committed.durable(path).unwrap()).unwrap();
        }
        let mut peer = Syncer::new("peer");
        peer.local_text("blocked.md", "unseen remote text").unwrap();
        peer.local_text("live.md", "unseen remote text").unwrap();

        let result = local.receive_with_blocked_paths(peer.hello(), |path| path != "live.md");
        assert!(!local.peer_vv.contains_key("blocked.md"), "do not learn a blocked path's advertised tip");
        assert!(!local.peer_vv.contains_key("missing-from-hello.md"), "do not optimistically advance for a blocked reply");
        assert!(local.peer_vv["live.md"].iter().any(|(agent, _)| agent == "peer"));
        assert!(result.replies.iter().any(|msg| msg.path() == Some("live.md")));
        assert!(result.replies.iter().all(|msg| msg.path() == Some("live.md")));
    }

    #[test]
    fn untrusted_hello_is_answered_without_advancing_peer_vv() {
        let mut a = Syncer::new("a");
        a.local_text("x.md", "hello");

        let lie = || SyncMsg::Hello { versions: vec![("x.md".into(), vec![("liar".into(), 50)])], lww_versions: vec![] };

        let out = a.receive_untrusted_read(lie());
        assert!(out.change.is_none());
        assert!(out.save.is_none());
        assert!(!a.peer_vv.get("x.md").is_some_and(|vv| vv.contains(&("liar".to_string(), 50))));

        a.receive(lie());
        assert!(a.peer_vv.get("x.md").is_some_and(|vv| vv.contains(&("liar".to_string(), 50))));
    }

    #[test]
    fn untrusted_hello_still_replies() {
        let mut a = Syncer::new("a");
        a.local_text("x.md", "hello");

        let out = a.receive_untrusted_read(SyncMsg::Hello { versions: vec![], lww_versions: vec![] });
        assert!(out.replies.iter().any(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == "x.md")));
    }

    #[test]
    fn untrusted_read_ignores_writes() {
        let mut a = Syncer::new("a");
        let out = a.receive_untrusted_read(SyncMsg::Lww { path: "s.bin".into(), version: 5, bytes: b"x".to_vec() });
        assert!(out.change.is_none());
        assert!(out.replies.is_empty());
        assert!(out.save.is_none());
        let SyncMsg::Hello { lww_versions, .. } = a.hello() else { panic!("not a Hello") };
        assert!(!lww_versions.iter().any(|(p, _)| p == "s.bin"));
    }

    #[test]
    fn defer_conflicts_adopts_the_remote_doc() {
        {
            let mut z = Syncer::new("zzz");
            let y = {
                let mut y = Syncer::new("aaa");
                y.local_text("board.md", "theirs");
                y
            };
            z.local_text("board.md", "mine");
            let delta = y.full_state().into_iter().find(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == "board.md")).unwrap();
            let out = z.receive(delta);
            assert!(out.change.is_none(), "zzz wins without deferral");
        }
        {
            let mut z = Syncer::new("zzz");
            let y = {
                let mut y = Syncer::new("aaa");
                y.local_text("board.md", "theirs");
                y
            };
            z.local_text("board.md", "mine");
            z.set_defer_conflicts(true);
            let delta = y.full_state().into_iter().find(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == "board.md")).unwrap();
            let out = z.receive(delta);
            match out.change {
                Some(Change::Write { bytes, .. }) => assert_eq!(bytes, b"theirs"),
                other => panic!("expected an adopted write, got {other:?}"),
            }
        }
    }
}

/// Rows as documents: the record channel (`is_record_path`, `SyncMsg::Record`).
#[cfg(test)]
mod record_sync {
    use super::*;

    const ROW: &str = "t/r1/row.toml";

    fn row_bytes(s: &Syncer) -> Vec<u8> {
        record::materialize(&s.records[ROW])
    }

    #[test]
    fn record_path_classification() {
        assert!(is_record_path("row.toml"));
        assert!(is_record_path("t/r1/row.toml"));
        assert!(!is_record_path("t/r1/row.toml.bak"));
        assert!(!is_record_path("t/xrow.toml"));
        assert!(!is_record_path("t/r1/row.md"));
        assert!(!is_record_path("t/r1/Row.TOML"), "exact case only");
        assert!(!is_record_path("t/r1/row.wal"));
        assert!(!is_record_path("t/r1/row.png"));
    }

    /// Every path lands in exactly one channel, in the documented order: `.wal`, `.png` (any
    /// case), `row.toml`, `.md`, else LWW.
    #[test]
    fn path_classes_are_disjoint_in_order() {
        let class = |p: &str| {
            let hits = [is_wal_path(p), is_image_path(p), is_record_path(p), is_text_path(p)];
            assert!(hits.iter().filter(|h| **h).count() <= 1, "{p} is in more than one class: {hits:?}");
            ["wal", "image", "record", "text"].into_iter().zip(hits).find(|(_, h)| *h).map_or("lww", |(c, _)| c)
        };
        assert_eq!(class("log.wal"), "wal");
        assert_eq!(class("t/r1/row.wal"), "wal");
        assert_eq!(class("a/b.png"), "image");
        assert_eq!(class("A/B.PNG"), "image");
        assert_eq!(class("t/r1/row.png"), "image");
        assert_eq!(class("t/r1/row.toml"), "record");
        assert_eq!(class("row.toml"), "record");
        assert_eq!(class("t/r1/row.md"), "text");
        assert_eq!(class("board.md"), "text");
        assert_eq!(class("t/r1/meta.toml"), "lww");
        assert_eq!(class("t/r1/Row.TOML"), "lww");
        assert_eq!(class("a.jpg"), "lww");
    }

    #[test]
    fn record_different_fields_both_survive() {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        b.apply(a.local_lww(ROW, b"a = 1\nb = 1\n".to_vec(), 100));
        let ma = a.local_lww(ROW, b"a = 2\nb = 1\n".to_vec(), 200);
        let mb = b.local_lww(ROW, b"a = 1\nb = 2\n".to_vec(), 200);
        assert!(matches!(&ma, SyncMsg::Record { .. }));
        assert_eq!(a.apply(mb).0.unwrap().1, b"a = 2\nb = 2\n");
        assert_eq!(b.apply(ma).0.unwrap().1, b"a = 2\nb = 2\n");
        assert_eq!(row_bytes(&a), row_bytes(&b));
        assert_eq!(a.compare_hello(&b.hello()), Some(HelloCmp::default()));
        assert_eq!(b.compare_hello(&a.hello()), Some(HelloCmp::default()));
    }

    #[test]
    fn record_same_field_later_wins_and_ties_converge() {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        let ma = a.local_lww(ROW, b"k = x\n".to_vec(), 200);
        let mb = b.local_lww(ROW, b"k = y\n".to_vec(), 300);
        a.apply(mb);
        b.apply(ma);
        assert_eq!(row_bytes(&a), b"k = y\n");
        assert_eq!(row_bytes(&b), b"k = y\n");

        // Equal versions: the value hash breaks the tie, the same way on both sides.
        let ma = a.local_lww(ROW, b"k = p\n".to_vec(), 1000);
        let mb = b.local_lww(ROW, b"k = q\n".to_vec(), 1000);
        a.apply(mb);
        b.apply(ma);
        assert_eq!(row_bytes(&a), row_bytes(&b));
        assert_eq!(a.compare_hello(&b.hello()), Some(HelloCmp::default()));
    }

    #[test]
    fn record_unchanged_write_is_not_a_change() {
        let mut a = Syncer::new("a");
        a.local_lww(ROW, b"k = 1\n".to_vec(), 100);
        let g = a.generation();
        a.local_lww(ROW, b"k = 1\n".to_vec(), 200);
        a.local_lww(ROW, b"k=1\n# a comment\n".to_vec(), 300);
        assert_eq!(a.generation(), g, "same values (any formatting) change nothing");
    }

    #[test]
    fn record_hello_ships_missing_and_differing_rows() {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        a.local_lww(ROW, b"k = 1\n".to_vec(), 100);

        let (_, replies) = a.apply(SyncMsg::Hello { versions: vec![], lww_versions: vec![] });
        assert!(replies.iter().any(|m| matches!(m, SyncMsg::Record { path, .. } if path == ROW)));
        for m in replies {
            b.apply(m);
        }
        assert_eq!(row_bytes(&b), b"k = 1\n");

        let (_, replies) = a.apply(b.hello());
        assert!(replies.is_empty(), "an equal digest gets no reply");

        b.local_lww(ROW, b"k = 1\nm = 2\n".to_vec(), 200);
        assert_eq!(a.compare_hello(&b.hello()), Some(HelloCmp { we_ahead: true, they_ahead: true }));
        let (_, replies) = a.apply(b.hello());
        assert!(matches!(replies.as_slice(), [SyncMsg::Record { path, .. }] if path == ROW));
    }

    #[test]
    fn record_ignores_lww_for_record_paths() {
        let mut a = Syncer::new("a");
        let (w, replies) = a.apply(SyncMsg::Lww { path: ROW.into(), version: 5, bytes: b"k = 1\n".to_vec() });
        assert!(w.is_none() && replies.is_empty());
        assert!(!a.records.contains_key(ROW));
        assert!(!a.lww.contains_key(ROW));
    }

    #[test]
    fn record_merge_rejects_injected_lines() {
        let mut a = Syncer::new("a");
        a.apply(SyncMsg::Record {
            path: ROW.into(),
            fields: vec![
                ("a".into(), Field { value: Some("1\nb = 2".into()), version: 5 }),
                ("c".into(), Field { value: Some("3".into()), version: 5 }),
            ],
        });
        assert!(!a.records[ROW].contains_key("a"));
        assert!(!a.records[ROW].contains_key("b"));
        assert_eq!(row_bytes(&a), b"c = 3\n");
    }

    #[test]
    fn record_for_a_non_record_path_is_ignored() {
        let mut a = Syncer::new("a");
        let (w, _) = a.apply(SyncMsg::Record {
            path: "t/r1/meta.toml".into(),
            fields: vec![("c".into(), Field { value: Some("3".into()), version: 5 })],
        });
        assert!(w.is_none());
        assert!(a.records.is_empty());
    }

    /// A wire round-trip copy (as a peer would receive it).
    fn dup(m: &SyncMsg) -> SyncMsg {
        postcard::from_bytes(&postcard::to_allocvec(m).unwrap()).unwrap()
    }

    fn version_of(s: &Syncer, key: &str) -> u64 {
        s.records[ROW][key].version
    }

    #[test]
    fn record_delete_applies_when_stale() {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        b.receive(a.local_lww(ROW, b"k = 1\n".to_vec(), 100));
        let d = a.local_delete(ROW).expect("a row is deletable");
        assert!(matches!(&d, SyncMsg::Delete { origin: None, vv, version: 100, .. } if vv.is_empty()));
        let r = b.receive(d);
        assert_eq!(r.change, Some(Change::Remove { path: ROW.into() }));
        assert!(b.is_tombstoned(ROW));
        assert!(!b.records.contains_key(ROW));
        assert!(matches!(b.durable(ROW).map(|d| d.kind), Some(DurableKind::Deleted { .. })));
    }

    #[test]
    fn record_edit_beats_concurrent_delete() {
        let mut a = Syncer::new("a");
        let mut b = Syncer::new("b");
        b.receive(a.local_lww(ROW, b"j = 1\nk = 1\n".to_vec(), 100));
        let d = a.local_delete(ROW).unwrap();
        b.local_lww(ROW, b"j = 1\nk = 2\n".to_vec(), 200);

        let r = b.receive(d);
        assert!(r.change.is_none());
        assert!(matches!(r.replies.as_slice(), [SyncMsg::Record { path, .. }] if path == ROW));
        assert!(!b.is_tombstoned(ROW));

        let r = a.receive(r.replies.into_iter().next().unwrap());
        assert_eq!(r.change, Some(Change::Write { path: ROW.into(), bytes: b"j = 1\nk = 2\n".to_vec() }));
        assert!(!a.is_tombstoned(ROW));
        assert_eq!(row_bytes(&a), row_bytes(&b));
        assert!(a.compare_hello(&b.hello()).unwrap().consistent());
    }

    #[test]
    fn record_recreate_after_delete_overrules_it() {
        let mut a = Syncer::new("a");
        a.local_lww(ROW, b"j = 1\nk = 1\n".to_vec(), 100);
        let d = a.local_delete(ROW).unwrap();
        a.local_lww(ROW, b"j = 2\n".to_vec(), 50); // a clock behind the deleted stamps
        assert!(a.records[ROW].values().all(|f| f.version > 100), "every field above the tombstone");
        assert!(matches!(a.durable(ROW).map(|d| d.kind), Some(DurableKind::RecordReborn { .. })));

        let r = a.receive(dup(&d));
        assert!(r.change.is_none());
        assert!(matches!(
            r.replies.as_slice(),
            [SyncMsg::Restore { path: p1, .. }, SyncMsg::Record { path: p2, .. }] if p1 == ROW && p2 == ROW
        ));
    }

    #[test]
    fn record_durable_round_trip() {
        let mut a = Syncer::new("a");
        a.local_lww(ROW, b"a = 1\nb = 1\n".to_vec(), 100);
        let rec = a.durable(ROW).unwrap();
        assert!(matches!(rec.kind, DurableKind::Record { .. }));

        let mut x = Syncer::new("x");
        assert!(matches!(x.restore(rec.clone(), Some(b"b = 1\na=1\n"), 500), Restored::Clean));
        assert_eq!(x.records[ROW], a.records[ROW], "formatting differences keep the stamps");

        let mut y = Syncer::new("y");
        assert!(matches!(y.restore(rec.clone(), Some(b"a = 2\nb = 1\n"), 500), Restored::Changed(_)));
        assert_eq!(version_of(&y, "a"), 500, "the changed field is re-stamped");
        assert_eq!(version_of(&y, "b"), 100, "the unchanged field keeps its stamp");

        let mut z = Syncer::new("z");
        let Restored::Deleted(d) = z.restore(rec, None, 500) else { panic!("expected an offline delete") };
        assert!(z.is_tombstoned(ROW));
        let mut twin = Syncer::new("t");
        twin.local_lww(ROW, b"a = 1\nb = 1\n".to_vec(), 100);
        let live = twin.local_delete(ROW).unwrap();
        let ids = |m: &SyncMsg| match m {
            SyncMsg::Delete { ids, version, .. } => (ids.clone(), *version),
            _ => panic!("expected a Delete"),
        };
        assert_eq!(ids(&d), ids(&live), "an offline delete mints the live delete's id");
    }

    #[test]
    fn record_restore_refuses_a_non_record_path() {
        let rec = DurablePath { path: "t/r1/meta.toml".into(), kind: DurableKind::Record { fields: vec![] }, disk: [0; 32] };
        assert!(matches!(Syncer::new("x").restore(rec, Some(b""), 1), Restored::Unusable));
        let lww = DurablePath { path: ROW.into(), kind: DurableKind::Lww { version: 5 }, disk: [0; 32] };
        assert!(matches!(Syncer::new("x").restore(lww, Some(b"k = 1\n"), 1), Restored::Unusable));
    }

    #[test]
    fn hello_naming_a_tombstoned_row_gets_its_delete() {
        let mut a = Syncer::new("a");
        let mut c = Syncer::new("c");
        c.receive(a.local_lww(ROW, b"k = 1\n".to_vec(), 100));
        a.local_delete(ROW).unwrap();
        assert!(a.compare_hello(&c.hello()).unwrap().we_ahead);

        let r = a.receive(c.hello());
        assert!(r.replies.iter().any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == ROW)));
        for m in r.replies {
            c.receive(m);
        }
        assert!(c.is_tombstoned(ROW));
        assert!(a.compare_hello(&c.hello()).unwrap().consistent());
        assert!(c.compare_hello(&a.hello()).unwrap().consistent());
    }

    #[test]
    fn record_never_revives_a_tombstoned_non_record_path() {
        let mut a = Syncer::new("a");
        a.local_lww("t/m.toml", b"v".to_vec(), 100);
        a.local_delete("t/m.toml").unwrap();
        let r = a.receive(SyncMsg::Record {
            path: "t/m.toml".into(),
            fields: vec![("k".into(), Field { value: Some("1".into()), version: 9_999 })],
        });
        assert!(r.change.is_none() && r.save.is_none());
        assert!(a.is_tombstoned("t/m.toml"));
        assert!(a.records.is_empty());
    }

    #[test]
    fn record_stale_copy_after_delete_is_answered_with_the_delete() {
        let mut a = Syncer::new("a");
        let stale = a.local_lww(ROW, b"k = 1\n".to_vec(), 100);
        a.local_delete(ROW).unwrap();
        let r = a.receive(stale);
        assert!(r.change.is_none());
        assert!(matches!(r.replies.as_slice(), [SyncMsg::Delete { .. }]));
        assert!(a.is_tombstoned(ROW));
        assert!(a.full_state().iter().any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == ROW)));
    }

    #[test]
    fn catchup_sends_lww_and_records_before_text_deltas_sorted() {
        let mut a = Syncer::new("a");
        a.local_text("tickets/tk_2/card.md", "# Two\n");
        a.local_text("tickets/tk_1/card.md", "# One\n");
        a.local_text("board.md", "# Board\n\n- Backlog\n- Done\n");
        a.local_lww("tickets/tk_2/row.toml", b"column = \"Backlog\"\ndone = false\nposition = 1\n".to_vec(), 200);
        a.local_lww("tickets/tk_1/row.toml", b"column = \"Backlog\"\ndone = false\nposition = 0\n".to_vec(), 100);
        a.local_lww("z.toml", b"v = 2\n".to_vec(), 200);
        a.local_lww("a.toml", b"v = 1\n".to_vec(), 100);

        let check_order = |label: &str, msgs: &[SyncMsg]| {
            let first_text = msgs
                .iter()
                .position(|m| matches!(m, SyncMsg::TextDelta { .. }))
                .expect("at least one TextDelta");
            let last_meta = msgs
                .iter()
                .rposition(|m| matches!(m, SyncMsg::Lww { .. } | SyncMsg::Record { .. }))
                .expect("at least one Lww or Record");
            assert!(
                last_meta < first_text,
                "{label}: every Lww and Record must precede every TextDelta (last_meta={last_meta}, first_text={first_text})"
            );
            let lww_paths: Vec<&str> = msgs
                .iter()
                .filter_map(|m| match m {
                    SyncMsg::Lww { path, .. } => Some(path.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(lww_paths, vec!["a.toml", "z.toml"], "{label}: Lww paths sorted");
            let record_paths: Vec<&str> = msgs
                .iter()
                .filter_map(|m| match m {
                    SyncMsg::Record { path, .. } => Some(path.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                record_paths,
                vec!["tickets/tk_1/row.toml", "tickets/tk_2/row.toml"],
                "{label}: Record paths sorted"
            );
            let text_paths: Vec<&str> = msgs
                .iter()
                .filter_map(|m| match m {
                    SyncMsg::TextDelta { path, .. } => Some(path.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(
                text_paths,
                vec!["board.md", "tickets/tk_1/card.md", "tickets/tk_2/card.md"],
                "{label}: TextDelta paths sorted (board.md first)"
            );
        };

        let hello_replies = a.receive(Syncer::new("b").hello()).replies;
        check_order("Hello reply", &hello_replies);

        let full = a.full_state();
        check_order("full_state", &full);

        // Fresh receiver converges cleanly when Lww and Record arrive before TextDelta:
        // no replies, no resyncs, no parked paths, matching bytes and consistent Hellos.
        for (name, msgs) in [("hello_receiver", hello_replies), ("full_state_receiver", full)] {
            let mut rx = Syncer::new(name);
            let mut written: HashMap<String, Vec<u8>> = HashMap::new();
            for m in msgs {
                let applied = rx.receive(m);
                assert!(applied.replies.is_empty(), "{name}: unexpected reply on catch-up");
                assert!(rx.parked_paths().is_empty(), "{name}: unexpected parked path");
                if let Some(Change::Write { path, bytes }) = applied.change {
                    written.insert(path, bytes);
                }
            }
            assert_eq!(written.get("a.toml").map(Vec::as_slice), Some(&b"v = 1\n"[..]));
            assert_eq!(written.get("z.toml").map(Vec::as_slice), Some(&b"v = 2\n"[..]));
            assert_eq!(
                written.get("tickets/tk_1/row.toml").map(Vec::as_slice),
                Some(&b"column = \"Backlog\"\ndone = false\nposition = 0\n"[..])
            );
            assert_eq!(
                written.get("tickets/tk_2/row.toml").map(Vec::as_slice),
                Some(&b"column = \"Backlog\"\ndone = false\nposition = 1\n"[..])
            );
            assert_eq!(written.get("board.md").map(Vec::as_slice), Some(&b"# Board\n\n- Backlog\n- Done\n"[..]));
            assert_eq!(written.get("tickets/tk_1/card.md").map(Vec::as_slice), Some(&b"# One\n"[..]));
            assert_eq!(written.get("tickets/tk_2/card.md").map(Vec::as_slice), Some(&b"# Two\n"[..]));
            assert!(a.compare_hello(&rx.hello()).unwrap().consistent(), "{name}: a vs rx consistent");
            assert!(rx.compare_hello(&a.hello()).unwrap().consistent(), "{name}: rx vs a consistent");
        }
    }
}

#[cfg(test)]
mod provenance_tests {
    use super::*;
    use crate::security::identity::{DeviceId, DeviceKey, TrustLog};
    use crate::security::provenance::device_agent;
    use crate::sync::recovery::{
        Lookup, ProjectionWitness, ReadyAck, ReadyFence, RebirthCounter, RecoveryState, RevokeIntent, TextEffect,
        VisibleAck,
    };

    const P: &str = "card.md";
    const OLD: &str = "hello world\n";

    fn dev(n: u8) -> DeviceId {
        DeviceKey::from_seed(&[n; 32]).id()
    }
    fn peer(n: u8, session: u64) -> Syncer {
        Syncer::new(device_agent(&dev(n), session))
    }
    fn text(s: &Syncer) -> String {
        s.docs[P].content()
    }
    fn full(s: &Syncer) -> SyncMsg {
        s.current_path_reply(P).into_iter().find(|m| matches!(m, SyncMsg::TextDelta { .. })).unwrap()
    }
    fn board() -> (Syncer, Syncer, Syncer) {
        let (mut r, mut b, mut c) = (peer(1, 1), peer(2, 2), peer(3, 3));
        r.local_text(P, OLD).unwrap();
        b.receive(full(&r));
        c.receive(full(&r));
        (r, b, c)
    }
    fn revoke(r: &Syncer) -> RecoveryState {
        let admin = DeviceKey::from_seed(&[1; 32]);
        let mut state = RecoveryState::new([1; 32], admin.id());
        let intent = RevokeIntent::new(admin.revoke(dev(3), [1; 16]), r.snapshot_revoked(dev(3)));
        let id = intent.id;
        state.prepare_revoke(intent, &TrustLog::new()).unwrap();
        state.finish_revoke(id).unwrap();
        state
    }

    /// Commit one draft as a driver would, releasing text only after the exact record and
    /// projection are confirmed. Report whether it generated any compensating ops.
    fn commit(
        r: &mut Syncer,
        state: &mut RecoveryState,
        input: DraftTextInput<'_>,
        can_plan_undo: bool,
        n: u8,
    ) -> bool {
        let id = [n; 16];
        let observed = Lookup::Found(text(r));
        let draft = r
            .draft_text(
                P,
                r.committed_text_base(P),
                input,
                state.cuts(),
                can_plan_undo,
                id,
                &mut RebirthCounter::default(),
            )
            .unwrap();
        let TextDraft::Planned(i) = draft else { return false };
        let compensated = !i.undo().is_empty();
        let old = r.durable(P).unwrap();
        state.plan(*i).unwrap();
        let p = recovery::stage_text(&state.text_intents()[P], observed.clone(), id, r.agent()).unwrap();
        state.stage(P, id, p.clone()).unwrap();
        assert_eq!(
            recovery::next_text_effect(state.text_intents().get(P), Lookup::Found(old), None, None),
            TextEffect::WriteRecord
        );
        let record = p.candidate();
        let fence = ReadyFence::new(&());
        let TextEffect::MarkReady(before) = recovery::next_text_effect(
            state.text_intents().get(P),
            Lookup::Found(record.clone()),
            None,
            Some((&observed, &fence)),
        ) else {
            panic!("expected Ready")
        };
        state.ready(P, id, p.id(), ReadyAck { record, native_parent: None, before }).unwrap();
        state.visible(P, id, p.id(), VisibleAck { record, witness: ProjectionWitness::Installed }).unwrap();
        state.finish(P, id, p.id(), record).unwrap();
        r.import_committed_text(record).unwrap();
        compensated
    }

    #[test]
    fn snapshot_revoked_captures_held_live_and_tomb_ops() {
        let (mut r, _, mut c) = board();
        r.receive(c.local_text(P, "hello there world\n").unwrap());
        let cut = r.snapshot_revoked(dev(3));
        assert_eq!(cut.paths[P].ends[c.agent()], c.docs[P].next_seq(c.agent()));
        assert_eq!(cut.paths[P].ends.len(), 1);
        r.local_delete(P).unwrap();
        assert_eq!(r.snapshot_revoked(dev(3)), cut);
    }

    #[test]
    fn an_adopted_doc_is_not_covered_by_the_replaced_docs_snapshot() {
        let (mut r, mut b, mut c) = (peer(1, 1), peer(2, 2), peer(3, 3));
        c.local_text(P, "c\n").unwrap();
        r.receive(full(&c));
        let mut state = revoke(&r);
        let cut = &state.cuts()[&dev(3)].cut.paths[P];
        assert_eq!(cut.ends[c.agent()], 2);
        let old_origin = cut.origin.clone();
        b.local_text(P, "b\n").unwrap();
        c.set_defer_conflicts(true);
        c.receive(full(&b));
        assert_eq!(text(&c), "b\n");
        c.local_text(P, "b\nevil\n").unwrap();
        b.receive(full(&c));
        assert_eq!(text(&b), "b\nevil\n");
        r.set_defer_conflicts(true);
        assert!(commit(&mut r, &mut state, DraftTextInput::Admitted(full(&b)), true, 1));
        assert_eq!(text(&r), "b\n");
        assert_ne!(state.cuts()[&dev(3)].cut.paths[P].origin, old_origin);
    }

    fn first_wave() -> (Syncer, Syncer, Syncer, RecoveryState) {
        let (mut r, mut b, mut c) = board();
        let mut d = peer(4, 4);
        d.receive(full(&r));
        b.receive(c.local_text(P, "hello evil world\n").unwrap());
        d.receive(full(&b));
        assert_eq!(text(&d), "hello evil world\n");
        let mut state = revoke(&r);
        assert!(commit(&mut r, &mut state, DraftTextInput::Admitted(full(&b)), true, 1));
        assert_eq!(state.cuts()[&dev(3)].cut.paths[P].ends[c.agent()], c.docs[P].next_seq(c.agent()));
        b.receive(full(&r));
        d.receive(full(&r));
        for s in [&r, &b, &d] {
            assert_eq!(text(s), OLD);
        }
        (r, b, c, state)
    }

    #[test]
    fn late_insert_relayed_by_a_member_is_compensated_everywhere() {
        first_wave();
    }

    #[test]
    fn late_delete_is_restored_exactly_once() {
        let (mut r, mut b, mut c) = board();
        let mut state = revoke(&r);
        b.receive(c.local_text(P, "world\n").unwrap());
        assert!(commit(&mut r, &mut state, DraftTextInput::Admitted(full(&b)), true, 1));
        let record = r.durable(P);
        assert!(!commit(&mut r, &mut state, DraftTextInput::Admitted(full(&b)), true, 2));
        assert_eq!(r.durable(P), record);
        assert_eq!(text(&r), OLD);
        b.receive(full(&r));
        assert_eq!(text(&b), OLD);
    }

    #[test]
    fn ops_the_revoker_held_are_kept() {
        let (mut r, mut b, mut c) = board();
        c.local_text(P, "hello kept world\n").unwrap();
        r.receive(full(&c));
        b.receive(full(&c));
        let mut state = revoke(&r);
        assert!(!commit(&mut r, &mut state, DraftTextInput::Admitted(full(&b)), true, 1));
        assert_eq!(text(&r), "hello kept world\n");
    }

    #[test]
    fn a_second_wave_of_late_ops_is_compensated_too() {
        let (mut r, mut b, mut c, mut state) = first_wave();
        b.receive(c.local_text(P, "hello evil world again\n").unwrap());
        assert!(commit(&mut r, &mut state, DraftTextInput::Admitted(full(&b)), true, 2));
        b.receive(full(&r));
        assert_eq!(text(&r), OLD);
        assert_eq!(text(&b), OLD);
        assert_eq!(state.cuts()[&dev(3)].cut.paths[P].ends[c.agent()], c.docs[P].next_seq(c.agent()));
    }

    #[test]
    fn the_revoker_offline_compensates_when_it_next_syncs() {
        let (mut r, mut b, mut c) = board();
        let mut d = peer(4, 4);
        d.receive(full(&r));
        b.receive(c.local_text(P, "hello evil world\n").unwrap());
        d.receive(full(&b));
        let mut state = revoke(&r);
        let replies = b.receive(r.hello()).replies;
        let late = replies.into_iter().find(|m| matches!(m, SyncMsg::TextDelta { .. })).unwrap();
        assert!(commit(&mut r, &mut state, DraftTextInput::Admitted(late), true, 1));
        b.receive(full(&r));
        d.receive(full(&r));
        assert_eq!(text(&b), OLD);
        assert_eq!(text(&d), OLD);
    }

    #[test]
    fn a_non_compensator_commits_the_late_ops_without_advancing_the_cut() {
        let (mut r, mut b, mut c) = board();
        let mut state = revoke(&r);
        b.receive(c.local_text(P, "world\n").unwrap());
        assert!(!commit(&mut r, &mut state, DraftTextInput::Admitted(full(&b)), false, 1));
        assert_eq!(text(&r), "world\n");
        assert!(state.cuts()[&dev(3)].cut.paths.is_empty());
        // A holder can scan the already committed record, without a relay resend.
        assert!(commit(&mut r, &mut state, DraftTextInput::StartupScan, true, 2));
        assert_eq!(text(&r), OLD);
    }

    #[test]
    fn a_regranted_devices_new_writes_are_untouched() {
        let (mut r, mut b, mut c) = board();
        let mut state = revoke(&r);
        let id = state.cuts()[&dev(3)].revoke_id;
        assert!(state.drop_cut(&dev(3), id));
        b.receive(c.local_text(P, "hello new world\n").unwrap());
        assert!(!commit(&mut r, &mut state, DraftTextInput::Admitted(full(&b)), true, 1));
        assert_eq!(text(&r), "hello new world\n");
    }

    #[test]
    fn legacy_agents_are_never_compensated() {
        let (mut r, mut b, _) = board();
        let mut c = Syncer::new("n00000000000000cc");
        c.receive(full(&r));
        b.receive(c.local_text(P, "hello evil world\n").unwrap());
        let mut state = revoke(&r);
        assert!(!commit(&mut r, &mut state, DraftTextInput::Admitted(full(&b)), true, 1));
        assert_eq!(text(&r), "hello evil world\n");
        assert!(state.cuts()[&dev(3)].cut.paths.is_empty());
    }

    #[test]
    fn an_overlapping_honest_delete_can_be_restored_with_the_late_delete() {
        let (mut r, mut b, mut c) = board();
        let mut state = revoke(&r);
        let late = c.local_text(P, "world\n").unwrap();
        let concurrent = b.local_text(P, "world\n").unwrap();
        // The late op deletes those characters first in the revoker's history.
        assert!(!commit(&mut r, &mut state, DraftTextInput::Admitted(late), false, 1));
        assert!(commit(&mut r, &mut state, DraftTextInput::Admitted(concurrent), true, 2));
        assert_eq!(text(&r), OLD);
    }
}
