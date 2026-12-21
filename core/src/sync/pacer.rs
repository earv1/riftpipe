//! Sans-I/O outbound pacer for bulk catch-up replies and out-of-sync full resends.
//!
//! Feeds bulk [`SyncMsg`]s into the [`super::outqueue::Priority::Bulk`] lane in bounded
//! per-tick byte bursts while respecting a queue high-watermark so bulk traffic never
//! triggers outbound shedding or `iroh-gossip` lag on large trees.

use std::collections::VecDeque;

use super::outqueue::{coalesce_key, Scope};
use super::wire::SyncMsg;

/// Pacer tick interval in milliseconds (10 ticks/sec).
pub const PACE_TICK_MS: u64 = 100;
/// Target byte budget emitted per tick (~1.25 MiB/s at 100 ms ticks).
pub const PACE_BYTES_PER_TICK: usize = 128 * 1024;
/// Pause bulk emission whenever the outbound queue already holds at least this many bytes
/// (well below `OUT_QUEUE_MAX_BYTES = 4 MiB` and `OUT_QUEUE_BULK_MAX_BYTES = 1 MiB`).
pub const PACE_QUEUE_HIGH_WATERMARK: usize = 512 * 1024;

struct BulkItem {
    scope: Scope,
    key: Option<String>,
    msg: SyncMsg,
    est_bytes: usize,
}

/// Pure, sans-I/O bulk message pacer owned by [`super::session::MeshSession`].
#[derive(Default)]
pub struct BulkPacer {
    queue: VecDeque<BulkItem>,
    pending_bytes: usize,
}

impl BulkPacer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Enqueue bulk messages, coalescing duplicate `coalesce_key` entries in place.
    pub fn enqueue(&mut self, scope: Scope, msgs: impl IntoIterator<Item = SyncMsg>) {
        for msg in msgs {
            let key = coalesce_key(&msg);
            let est_bytes = estimate_sync_msg_bytes(&msg);
            if let Some(k) = &key {
                let mut removed = 0usize;
                self.queue.retain(|item| {
                    let matches = item.key.as_deref() == Some(k.as_str())
                        && (scope == Scope::Swarm || item.scope == Scope::Neighbors);
                    if matches {
                        removed += item.est_bytes;
                    }
                    !matches
                });
                self.pending_bytes -= removed;
            }
            self.pending_bytes += est_bytes;
            self.queue.push_back(BulkItem { scope, key, msg, est_bytes });
        }
    }

    /// Replace any pending bulk queue with a fresh full resend so repeated resend triggers
    /// never stack unboundedly.
    pub fn replace_full_resend(&mut self, scope: Scope, msgs: Vec<SyncMsg>) {
        self.clear();
        self.enqueue(scope, msgs);
    }

    /// Drain up to [`PACE_BYTES_PER_TICK`] bytes of pending bulk messages if `out_queued_bytes`
    /// is below [`PACE_QUEUE_HIGH_WATERMARK`].
    ///
    /// Always emits at least one message when non-empty and below watermark so a single message
    /// larger than [`PACE_BYTES_PER_TICK`] never deadlocks.
    pub fn drain_tick(&mut self, out_queued_bytes: usize) -> Vec<(Scope, Option<String>, SyncMsg)> {
        if out_queued_bytes >= PACE_QUEUE_HIGH_WATERMARK || self.queue.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut emitted_bytes = 0usize;
        while let Some(item) = self.queue.pop_front() {
            self.pending_bytes -= item.est_bytes;
            emitted_bytes += item.est_bytes;
            out.push((item.scope, item.key, item.msg));
            if emitted_bytes >= PACE_BYTES_PER_TICK {
                break;
            }
        }
        out
    }

    pub fn is_active(&self) -> bool {
        !self.queue.is_empty()
    }

    pub fn pending_len(&self) -> usize {
        self.queue.len()
    }

    pub fn pending_bytes(&self) -> usize {
        self.pending_bytes
    }

    pub fn clear(&mut self) {
        self.queue.clear();
        self.pending_bytes = 0;
    }
}

fn estimate_sync_msg_bytes(msg: &SyncMsg) -> usize {
    match msg {
        SyncMsg::Hello { versions, lww_versions } => {
            64 + versions.len() * 48 + lww_versions.len() * 32
        }
        SyncMsg::ScopedHello { inbound, versions, lww_versions } => {
            64 + inbound.estimated_bytes() + versions.len() * 48 + lww_versions.len() * 32
        }
        SyncMsg::TextDelta { path, ops, vv, .. } => 64 + path.len() + ops.len() + vv.len() * 16,
        SyncMsg::Resync { path } => 32 + path.len(),
        SyncMsg::Lww { path, bytes, .. } => 64 + path.len() + bytes.len(),
        SyncMsg::StratAdvert { path, sv, .. } => 64 + path.len() + sv.len(),
        SyncMsg::StratDelta { path, bytes } => 64 + path.len() + bytes.len(),
        SyncMsg::Version { .. } => 16,
        SyncMsg::StratDelete { path, ids, seen } => 64 + path.len() + ids.len() * 8 + seen.len() * 32,
        SyncMsg::Delete { path, ids, seen, vv, .. } => {
            64 + path.len() + ids.len() * 8 + seen.len() * 32 + vv.len() * 16
        }
        SyncMsg::Restore { path, ids } => 64 + path.len() + ids.len() * 8,
        SyncMsg::WalFrames { path, frames } => {
            64 + path.len()
                + frames.iter().map(|f| f.payload.len() + f.writer.len() + 24).sum::<usize>()
        }
        SyncMsg::Record { path, fields } => {
            64 + path.len()
                + fields
                    .iter()
                    .map(|(k, f)| k.len() + f.value.as_ref().map_or(0, String::len) + 16)
                    .sum::<usize>()
        }
        SyncMsg::StateDigest { .. } => 48,
        SyncMsg::ResyncRequest => 16,
        SyncMsg::BlobManifest { path, manifest, .. } => {
            80 + path.len() + manifest.chunk_hashes.len() * 32
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lww(name: &str, size: usize, version: u64) -> SyncMsg {
        SyncMsg::Lww { path: name.into(), version, bytes: vec![0x55; size] }
    }

    #[test]
    fn drains_six_mib_across_ticks_and_respects_high_watermark() {
        let mut pacer = BulkPacer::new();
        let msgs: Vec<SyncMsg> = (0..96).map(|i| lww(&format!("f{i}.bin"), 64 * 1024, 1)).collect();
        pacer.enqueue(Scope::Swarm, msgs);
        assert!(pacer.is_active());
        assert_eq!(pacer.pending_len(), 96);
        assert!(pacer.pending_bytes() > 6 * 1024 * 1024);

        // Stalls cleanly at or above high watermark.
        assert!(pacer.drain_tick(PACE_QUEUE_HIGH_WATERMARK).is_empty());
        assert!(pacer.drain_tick(PACE_QUEUE_HIGH_WATERMARK + 1).is_empty());
        assert_eq!(pacer.pending_len(), 96);

        // Drains across multiple ticks when queue is below watermark.
        let mut ticks = 0usize;
        let mut total = 0usize;
        while pacer.is_active() {
            let batch = pacer.drain_tick(0);
            assert!(!batch.is_empty());
            assert!(batch.len() <= 3, "each tick should emit ~128 KiB, got {} items", batch.len());
            total += batch.len();
            ticks += 1;
        }
        assert_eq!(total, 96);
        assert!(ticks >= 32, "6 MiB should span many 128 KiB ticks, took {ticks}");
        assert_eq!(pacer.pending_bytes(), 0);
    }

    #[test]
    fn single_oversized_message_makes_progress_without_deadlock() {
        let mut pacer = BulkPacer::new();
        pacer.enqueue(Scope::Swarm, [lww("big.bin", 512 * 1024, 1)]);
        let batch = pacer.drain_tick(0);
        assert_eq!(batch.len(), 1);
        assert!(!pacer.is_active());
    }

    #[test]
    fn coalesce_and_replace_full_resend_prevent_unbounded_stacking() {
        let mut pacer = BulkPacer::new();
        pacer.enqueue(Scope::Swarm, [lww("a.bin", 1024, 1), lww("a.bin", 1024, 2)]);
        assert_eq!(pacer.pending_len(), 1);

        pacer.replace_full_resend(Scope::Swarm, vec![lww("b.bin", 1024, 1)]);
        assert_eq!(pacer.pending_len(), 1);
        let batch = pacer.drain_tick(0);
        assert!(matches!(&batch[0].2, SyncMsg::Lww { path, .. } if path == "b.bin"));
    }

    #[test]
    fn wal_frames_chunks_never_coalesce_and_swarm_supersedes_neighbors() {
        let mut pacer = BulkPacer::new();
        let wal_chunk_1 = SyncMsg::WalFrames { path: "events.wal".into(), frames: vec![] };
        let wal_chunk_2 = SyncMsg::WalFrames { path: "events.wal".into(), frames: vec![] };
        pacer.enqueue(Scope::Swarm, [wal_chunk_1, wal_chunk_2]);
        assert_eq!(pacer.pending_len(), 2, "distinct WalFrames chunks must not coalesce");

        pacer.clear();
        pacer.enqueue(Scope::Neighbors, [lww("a.bin", 1024, 1)]);
        pacer.enqueue(Scope::Swarm, [lww("a.bin", 1024, 2)]);
        assert_eq!(pacer.pending_len(), 1);
        let batch = pacer.drain_tick(0);
        assert_eq!(batch[0].0, Scope::Swarm);
        assert!(matches!(&batch[0].2, SyncMsg::Lww { version: 2, .. }));
    }
}
