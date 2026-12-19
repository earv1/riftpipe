//! Kafka-style durable consumer checkpoints (Layer 2 of R2 — zero wire changes).
//!
//! Layer 1 ([`super::confirm`]) confirms that a WAL/event segment has reached a peer's synced
//! disk via `SyncMsg::Hello` digests. For downstream consumers that ingest synced logs into a
//! database or index, disk arrival is not enough for safe producer-side GC: the consumer must
//! commit a checkpoint **only after** its downstream write succeeds.
//!
//! Under R2 + R3, the sink/consumer writes a [`ConsumerCheckpoint`] file inside an allow-listed
//! checkpoint prefix (for example `checkpoints/<node>.json` with
//! `SyncMode::sink_allowing(["checkpoints/"])`). Riftpipe replicates that small file back to
//! producers through existing LWW sync with zero wire changes and zero anti-entropy loops.
//!
//! Pure Rust, sans-I/O, wasm-safe, explicit `now_ms`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Current JSON schema version for [`ConsumerCheckpoint`].
pub const CHECKPOINT_VERSION: u32 = 1;

/// One committed consumer offset for a single synced log / WAL path.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommittedOffset {
    /// Highest durably committed 0-indexed WAL frame seq (or record index), if tracked.
    #[serde(default)]
    pub frame_seq: Option<u64>,
    /// Highest durably committed byte offset in the log file, if tracked.
    #[serde(default)]
    pub byte_offset: Option<u64>,
    /// Optional hex blake3 prefix hash of the committed prefix (detects file rewrites).
    #[serde(default)]
    pub prefix_hash: Option<String>,
    /// Monotonic replay/seek generation. Within the same generation, offsets never regress;
    /// incrementing `generation` explicitly resets/seeks the checkpoint (e.g. `--reingest`).
    #[serde(default)]
    pub generation: u64,
    /// Caller-provided timestamp (unix ms) when this offset was durably committed.
    #[serde(default)]
    pub committed_at_ms: u64,
}

impl CommittedOffset {
    /// Create a committed offset for a `.wal` frame sequence (0-indexed).
    pub fn wal_seq(frame_seq: u64, committed_at_ms: u64) -> Self {
        Self { frame_seq: Some(frame_seq), committed_at_ms, ..Self::default() }
    }

    /// Create a committed offset for a byte offset.
    pub fn bytes(byte_offset: u64, committed_at_ms: u64) -> Self {
        Self { byte_offset: Some(byte_offset), committed_at_ms, ..Self::default() }
    }

    /// Attach a byte offset to this committed offset.
    pub fn with_byte_offset(mut self, byte_offset: u64) -> Self {
        self.byte_offset = Some(byte_offset);
        self
    }

    /// Attach a prefix hash to this committed offset.
    pub fn with_prefix_hash(mut self, prefix_hash: impl Into<String>) -> Self {
        self.prefix_hash = Some(prefix_hash.into());
        self
    }

    /// Set the replay/seek generation.
    pub fn with_generation(mut self, generation: u64) -> Self {
        self.generation = generation;
        self
    }

    /// Whether this offset has committed at least `required_seq` (when `Some`) AND at least
    /// `required_bytes` (when `Some`). Returns `false` if both requirements are `None`.
    pub fn covers(&self, required_seq: Option<u64>, required_bytes: Option<u64>) -> bool {
        if required_seq.is_none() && required_bytes.is_none() {
            return false;
        }
        let seq_ok = match required_seq {
            Some(req) => self.frame_seq.is_some_and(|c| c >= req),
            None => true,
        };
        let bytes_ok = match required_bytes {
            Some(req) => self.byte_offset.is_some_and(|c| c >= req),
            None => true,
        };
        seq_ok && bytes_ok
    }
}

/// Monotonic per-path durable checkpoint published by a consumer/sink peer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsumerCheckpoint {
    /// Schema version ([`CHECKPOINT_VERSION`]).
    pub version: u32,
    /// Stable identifier for the consumer (e.g. aggregator node id or peer id).
    pub consumer: String,
    /// Last modification timestamp (caller-provided unix ms).
    pub updated_at_ms: u64,
    /// Per-path committed offsets keyed by clean relative synced path
    /// (e.g. `"metrics/laptop-a/2026-12-19.wal"`).
    #[serde(default)]
    pub paths: BTreeMap<String, CommittedOffset>,
}

impl ConsumerCheckpoint {
    /// Create a new empty checkpoint for `consumer`.
    pub fn new(consumer: impl Into<String>, now_ms: u64) -> Self {
        Self {
            version: CHECKPOINT_VERSION,
            consumer: consumer.into(),
            updated_at_ms: now_ms,
            paths: BTreeMap::new(),
        }
    }

    /// Advance the committed offset for `path`.
    ///
    /// Enforces monotonicity within the same `generation`: if an older/smaller offset arrives
    /// for the same generation, it is ignored and `false` is returned. A strictly higher
    /// `generation` always replaces the entry (supporting explicit replay/seek resets).
    pub fn advance(&mut self, path: impl Into<String>, next: CommittedOffset, now_ms: u64) -> bool {
        let path = path.into();
        if let Some(cur) = self.paths.get(&path) {
            if next.generation < cur.generation {
                return false;
            }
            if next.generation == cur.generation {
                let seq_regressed = match (cur.frame_seq, next.frame_seq) {
                    (Some(c), Some(n)) => n < c,
                    (Some(_), None) => true,
                    _ => false,
                };
                let bytes_regressed = match (cur.byte_offset, next.byte_offset) {
                    (Some(c), Some(n)) => n < c,
                    (Some(_), None) => true,
                    _ => false,
                };
                let hash_regressed = cur.prefix_hash.is_some() && next.prefix_hash.is_none();
                if seq_regressed || bytes_regressed || hash_regressed {
                    return false;
                }
                if cur.frame_seq == next.frame_seq
                    && cur.byte_offset == next.byte_offset
                    && cur.prefix_hash == next.prefix_hash
                {
                    return false;
                }
            }
        }
        self.paths.insert(path, next);
        self.updated_at_ms = self.updated_at_ms.max(now_ms);
        true
    }

    /// Explicitly seek/reset `path` to an earlier offset (e.g. `--reingest`) by bumping its
    /// replay `generation` by 1.
    pub fn seek(&mut self, path: impl Into<String>, mut target: CommittedOffset, now_ms: u64) {
        let path = path.into();
        let next_gen = self.paths.get(&path).map_or(1, |c| c.generation.saturating_add(1));
        target.generation = next_gen;
        target.committed_at_ms = now_ms;
        self.paths.insert(path, target);
        self.updated_at_ms = self.updated_at_ms.max(now_ms);
    }

    /// Look up the committed offset for `path`.
    pub fn get(&self, path: &str) -> Option<&CommittedOffset> {
        self.paths.get(path)
    }

    /// True when the consumer has durably committed `path` past `required_seq` and/or
    /// `required_bytes`.
    pub fn is_committed_past(
        &self,
        path: &str,
        required_seq: Option<u64>,
        required_bytes: Option<u64>,
    ) -> bool {
        self.paths
            .get(path)
            .is_some_and(|off| off.covers(required_seq, required_bytes))
    }

    /// Combined Layer 1 + Layer 2 producer GC gate: returns `true` ONLY when BOTH:
    /// 1. Layer 1 (`layer1_synced`) confirms the segment reached the sink's disk, AND
    /// 2. Layer 2 confirms the consumer durably committed past the segment's end.
    pub fn can_gc_segment(
        &self,
        path: &str,
        segment_end_seq: Option<u64>,
        segment_bytes: Option<u64>,
        layer1_synced: bool,
    ) -> bool {
        layer1_synced && self.is_committed_past(path, segment_end_seq, segment_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_is_monotonic_within_generation_and_supports_seek() {
        let mut ckpt = ConsumerCheckpoint::new("hal-aggregator", 1_000);
        let p = "metrics/laptop-a/2026-12-19.wal";

        assert!(ckpt.advance(p, CommittedOffset::wal_seq(10, 1_100).with_byte_offset(512), 1_100));
        // Duplicate or regressing updates in the same generation are rejected.
        assert!(!ckpt.advance(p, CommittedOffset::wal_seq(10, 1_200).with_byte_offset(512), 1_200));
        assert!(!ckpt.advance(p, CommittedOffset::wal_seq(9, 1_300).with_byte_offset(512), 1_300));
        assert!(!ckpt.advance(p, CommittedOffset::wal_seq(10, 1_300).with_byte_offset(256), 1_300));

        // Forward progress advances.
        assert!(ckpt.advance(p, CommittedOffset::wal_seq(15, 1_400).with_byte_offset(1024), 1_400));
        assert!(ckpt.is_committed_past(p, Some(15), Some(1024)));
        assert!(!ckpt.is_committed_past(p, Some(16), None));

        // Combined Layer 1 + Layer 2 GC gate requires BOTH.
        assert!(!ckpt.can_gc_segment(p, Some(15), Some(1024), false));
        assert!(ckpt.can_gc_segment(p, Some(15), Some(1024), true));
        assert!(!ckpt.can_gc_segment(p, Some(16), Some(1024), true));

        // Explicit seek/replay bumps generation and resets offset safely.
        ckpt.seek(p, CommittedOffset::wal_seq(0, 2_000).with_byte_offset(0), 2_000);
        assert_eq!(ckpt.get(p).unwrap().generation, 1);
        assert!(!ckpt.is_committed_past(p, Some(1), None));

        // Round-trip serde encoding via postcard (core has no serde_json dependency).
        let encoded = postcard::to_allocvec(&ckpt).expect("encode");
        let decoded: ConsumerCheckpoint = postcard::from_bytes(&encoded).expect("decode");
        assert_eq!(decoded, ckpt);
    }
}
