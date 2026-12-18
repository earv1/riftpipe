use serde::{Deserialize, Serialize};

use crate::file_types::binary::image::TileImage;
use crate::file_types::text::EgWalkerText;

use super::wire::{Origin, SyncMsg, Vv};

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
pub(super) fn hash16_of(ids: &[u64]) -> [u8; 16] {
    let mut h = blake3::Hasher::new();
    for id in ids {
        h.update(&id.to_le_bytes());
    }
    h.finalize().as_bytes()[..16].try_into().expect("16 bytes")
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


/// Push `item` unless present; drop oldest beyond `cap`. True if it was added.
pub(super) fn push_absent<T: PartialEq>(list: &mut Vec<T>, item: T, cap: usize) -> bool {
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
pub(super) fn union_tips(into: &mut Vv, from: &[(String, usize)]) -> bool {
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
pub(super) fn seen_by(doc: &EgWalkerText, vv: &Vv) -> bool {
    doc.ops_since(vv).is_none()
        || doc.version_vector().iter().all(|(a, seq)| vv.iter().any(|(b, s)| a == b && s >= seq))
}

/// `t` as the `Delete` for `path`.
pub(super) fn delete_msg(path: &str, t: &TreeTombstone) -> SyncMsg {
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
pub(super) struct Tomb {
    pub(super) t: TreeTombstone,
    pub(super) doc: Option<EgWalkerText>,
    pub(super) img: Option<TileImage>,
    /// Image patches received for the tombstoned path that may revive it, accumulated until
    /// they form a complete image (a chunked full state arrives as several patches) or prove
    /// stale. Local-only, never persisted.
    pub(super) pending: Option<TileImage>,
    /// Hello rounds `pending` has waited without proving stale or completing; dropped past
    /// [`TOMB_PENDING_ROUNDS`] (an incomplete holder never completes it, and it costs memory).
    pub(super) pending_rounds: u8,
}

/// Hello rounds a tombstone keeps an incomplete set of image patches before dropping it.
pub(super) const TOMB_PENDING_ROUNDS: u8 = 3;

