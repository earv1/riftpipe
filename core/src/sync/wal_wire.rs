use std::collections::BTreeMap;

use super::paths::is_wal_path;
use super::wire::{SyncMsg, Vv};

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


/// A frame's approximate encoded size (budgeting only).
pub(super) fn wal_frame_bytes(f: &crate::file_types::wal::Frame) -> usize {
    f.writer.len() + f.payload.len() + f.deps.iter().map(|(w, _)| w.len() + 6).sum::<usize>() + 12
}

/// `frames` of `path` as `WalFrames` batches of at most `WAL_BATCH_FRAMES` frames and about
/// `WAL_BATCH_BYTES` (none if empty).
pub(super) fn wal_batches(path: &str, frames: Vec<&crate::file_types::wal::Frame>) -> Vec<SyncMsg> {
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
pub(super) fn wal_capped<'a>(mut frames: Vec<&'a crate::file_types::wal::Frame>, budget: &mut usize) -> Vec<&'a crate::file_types::wal::Frame> {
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
pub(super) fn wal_reply<'a>(r: &'a crate::file_types::wal::Replica, vv: &Vv) -> Vec<&'a crate::file_types::wal::Frame> {
    let mut out = r.missing_for(&wal_wm(vv));
    for (w, upto) in wal_equivocated(r, vv) {
        out.extend((0..=upto).filter_map(|s| r.get(&(w.clone(), s))));
    }
    out.sort_by_key(|a| a.id());
    out.dedup_by(|a, b| a.id() == b.id());
    out
}

/// A text/LWW/delete message naming a `.wal` path — ignored (e.g. a v6 peer's LWW copy).
pub(super) fn names_wal_path(msg: &SyncMsg) -> bool {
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
pub(super) const WAL_DIGEST_HASH: char = '#';

/// A `.wal` path's `Hello.versions` entry read back as per-writer watermarks.
pub(super) fn wal_wm(vv: &Vv) -> BTreeMap<String, u64> {
    vv.iter().filter(|(w, _)| !w.starts_with(WAL_DIGEST_HASH)).map(|(w, s)| (w.clone(), *s as u64)).collect()
}

/// A `.wal` path's `Hello.versions` entry read back as per-writer prefix hashes.
pub(super) fn wal_hashes(vv: &Vv) -> BTreeMap<String, u32> {
    vv.iter()
        .filter_map(|(w, h)| w.strip_prefix(WAL_DIGEST_HASH).map(|w| (w.to_string(), *h as u32)))
        .collect()
}

/// The writers whose frames `0..=their watermark` we hold but whose prefix hash differs from
/// theirs — an equivocation one side must repair (both re-send that prefix; the smaller
/// encoding wins on receipt).
pub(super) fn wal_equivocated(r: &crate::file_types::wal::Replica, vv: &Vv) -> Vec<(String, u64)> {
    let hashes = wal_hashes(vv);
    wal_wm(vv)
        .into_iter()
        .filter(|(w, s)| {
            hashes.get(w).is_some_and(|h| r.prefix_hash(w, *s).is_some_and(|ours| ours != *h))
        })
        .collect()
}

