use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::file_types::record::Field;

use super::mode::WirePathFilter;
use super::paths::is_image_path;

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
/// v10: Hello-first NeighborUp diffing and out-of-sync check — APPENDED `SyncMsg::StateDigest`
/// (index 12) and `SyncMsg::ResyncRequest` (index 13). A v9 peer fails to decode either and skips
/// it cleanly.
pub const PROTOCOL_VERSION: u32 = 10;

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
pub(super) type Vv = Vec<(String, usize)>;
/// A document's origin (root op id) — the reliable "same document?" identity.
pub(super) type Origin = Option<(String, usize)>;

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
    /// can miss it. For a record path ([`super::is_record_path`]) the `lww_versions` u64 is
    /// [`crate::file_types::record::digest`] of its fields, not a version: a mismatch means "send me your full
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
    /// [`super::Syncer`] ignores these except for image paths ([`super::is_image_path`]): the tree `Syncer`
    /// handles them for image paths only (`sv` = an `image::ImageSv`); otherwise the
    /// workspace/strategy layer drives them.
    StratAdvert { path: String, sv: Vec<u8>, reply: bool },
    /// A strategy-channel delta for `path`, opaque to the wire: whatever the
    /// resource's algorithm `merge`s (rsync token stream, WAL frames, …). The tree
    /// `Syncer` handles them for image paths only (`bytes` = a `TileImage` patch).
    StratDelta { path: String, bytes: Vec<u8> },
    /// "I speak protocol `proto`" — sent alongside the connect handshake so
    /// the driver can warn when the peer's version differs. [`super::Syncer`]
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
    /// `StratDelta` and the deleter resurrects the file). [`super::Syncer`] ignores it.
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
    /// A tree-dialect WAL append (`*.wal`, see [`super::is_wal_path`]): frames of `path`'s append-only
    /// log the recipient may lack — a live append, a `Hello` answer (frames past the asker's
    /// watermarks), or catch-up (`full_state`). Idempotent; receivers drop invalid frames
    /// (`wal::valid_frame`). APPENDED (wire index 10, v7): a v6 peer fails to decode it and skips it.
    WalFrames { path: String, frames: Vec<crate::file_types::wal::Frame> },
    /// A row's FULL per-field state (`record::Field` stamps, tombstoned fields included) for a
    /// record path ([`super::is_record_path`]); the receiver joins it per field. Always full, so a newer
    /// one supersedes a queued older one. APPENDED (wire index 11, v7): a peer without the record
    /// channel fails to decode it and skips it.
    Record { path: String, fields: Vec<(String, Field)> },
    /// Live-state sync digest (`sync_state_digest`, excluding tombstones) broadcast periodically to
    /// direct neighbors so peers can detect silent divergence and recover via Hello or paced full
    /// resend. APPENDED (wire index 12, v10): older peers fail to decode it and skip it.
    StateDigest { digest: [u8; 32] },
    /// Request a paced full-state resend after a confirmed out-of-sync digest mismatch or manual
    /// resync. APPENDED (wire index 13, v10): older peers fail to decode it and skip it.
    ResyncRequest,
    /// Sent instead of `Hello` by peers whose [`super::SyncMode`] restricts inbound paths.
    /// Carries `inbound` atomically with the inventory so both direct and relayed receivers
    /// filter replies without ordering races or relay-ID confusion.
    /// APPENDED (wire index 14): older peers fail to decode it and skip it.
    ScopedHello {
        inbound: WirePathFilter,
        versions: Vec<(String, Vv)>,
        lww_versions: Vec<(String, u64)>,
    },
    /// Content-addressed manifest for a large LWW binary file (> `DEFAULT_LARGE_FILE_THRESHOLD`).
    /// The actual bytes are transferred out-of-band over `BLOB_ALPN` (`b"riftpipe/blob/1"`).
    /// APPENDED (wire index 15): older peers fail to decode it and skip it cleanly.
    BlobManifest {
        path: String,
        version: u64,
        manifest: crate::sync::blob::BlobManifest,
    },
}

impl SyncMsg {
    /// A **read request**: asks for state and changes nothing (`Hello`, `ScopedHello`, `Resync`,
    /// or an image `StratAdvert`). On an Anyone-with-link Viewer board a non-member may send these
    /// — answered via [`super::Syncer::receive_untrusted_read`] — but nothing else it sends is
    /// applied.
    pub fn is_read_request(&self) -> bool {
        match self {
            SyncMsg::Hello { .. } | SyncMsg::ScopedHello { .. } | SyncMsg::Resync { .. } => true,
            SyncMsg::StratAdvert { path, .. } => is_image_path(path),
            _ => false,
        }
    }

    /// Final publication filter, including the inventory of a Hello. Use it before signing
    /// or enqueueing, for both unsolicited messages and direct/read-only replies.
    pub fn without_blocked_paths(mut self, mut blocked: impl FnMut(&str) -> bool) -> Option<Self> {
        if let Self::Hello { versions, lww_versions }
            | Self::ScopedHello { versions, lww_versions, .. } = &mut self
        {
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
            | Self::Record { path, .. } | Self::BlobManifest { path, .. } => Some(path),
            Self::Hello { .. }
            | Self::ScopedHello { .. }
            | Self::Version { .. }
            | Self::StateDigest { .. }
            | Self::ResyncRequest => None,
        }
    }

    /// Target file path carried by a path-scoped sync message, if any.
    pub fn target_path(&self) -> Option<&str> {
        self.path()
    }

    /// Whether this message is an allowed create/append write variant for `Role::Drop`
    /// (subject to prefix verification and `Syncer::receive_drop` create/append checks).
    pub fn is_drop_write(&self) -> bool {
        match self {
            Self::TextDelta { .. }
            | Self::Lww { .. }
            | Self::WalFrames { .. }
            | Self::Record { .. }
            | Self::StratDelta { .. } => true,
            Self::StratAdvert { reply, .. } => !*reply,
            Self::Hello { .. }
            | Self::ScopedHello { .. }
            | Self::Resync { .. }
            | Self::Version { .. }
            | Self::StratDelete { .. }
            | Self::Delete { .. }
            | Self::Restore { .. }
            | Self::StateDigest { .. }
            | Self::ResyncRequest
            | Self::BlobManifest { .. } => false,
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
    /// Feature capability advertisement sent alongside `Version` (never bumps `PROTOCOL_VERSION`).
    /// APPENDED (wire index 13): older peers fail to decode it and skip it cleanly.
    Capabilities { id: [u8; 32], large_file_transport: u16 },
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
