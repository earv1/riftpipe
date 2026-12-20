//! Structured, platform-agnostic sync telemetry counters and snapshot types.
//!
//! Pure Rust, sans-I/O, wasm-safe, explicit `now_ms`, serde `Serialize`/`Deserialize`
//! (zero wire-protocol changes; see `docs/telemetry.md` §3.2).

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::confirm::SyncConfirmSnapshot;
use super::status::SyncHealthState;
use super::wire::PROTOCOL_VERSION;

/// Schema version for serialized [`SyncTelemetrySnapshot`] JSON frames.
pub const TELEMETRY_SCHEMA_VERSION: u32 = 1;

/// Why a telemetry snapshot was emitted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TelemetryKind {
    /// Routine periodic sample.
    #[default]
    Periodic,
    /// Event-triggered snapshot on backpressure, loss, resync, or link transition.
    Anomaly,
}

/// Which client implementation emitted the telemetry snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TelemetryClient {
    #[default]
    Native,
    Web,
    Server,
}

/// Pure transport routing classification usable from both `core/` and `src/`
/// without pulling `iroh` into `riftpipe-core`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnKind {
    Direct,
    Relay,
    #[default]
    Unknown,
}

/// Monotonic per-process sync telemetry counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncTelemetryCounters {
    /// Gossip `Event::Lagged` events (inbound messages dropped by transport).
    pub lagged_total: u64,
    /// Incomplete chunked messages evicted by `MeshAssembler`.
    pub assembler_evicted_total: u64,
    /// Queued outbound messages dropped over `OutQueue` byte budget.
    pub outbound_shed_total: u64,
    /// Queued outbound messages replaced by a newer message for the same key.
    pub outbound_coalesced_total: u64,
    /// `Hello` / `ScopedHello` messages sent.
    pub hello_sent_total: u64,
    /// Distinct files included in replies to incoming `Hello` / `ScopedHello` messages.
    pub hello_diff_files_total: u64,
    /// Encoded payload bytes of replies to incoming `Hello` / `ScopedHello` messages.
    pub hello_diff_bytes_total: u64,
    /// `SyncMsg::StateDigest` messages sent.
    pub state_digest_sent_total: u64,
    /// `SyncMsg::ResyncRequest` messages sent.
    pub resync_req_sent_total: u64,
    /// Automatic mismatch/request-driven full resends triggered by `OutOfSyncTracker`.
    pub mismatch_resends_total: u64,
}

impl SyncTelemetryCounters {
    /// Project the mesh-level counters section for [`SyncTelemetrySnapshot`].
    pub fn mesh_stats(&self) -> MeshTelemetryStats {
        MeshTelemetryStats::from(*self)
    }
}

/// Compute a `0.0..` percentage (`used / cap * 100.0`), returning `0.0` when `cap == 0`.
fn pct_of_cap(used: u64, cap: u64) -> f64 {
    if cap == 0 {
        0.0
    } else {
        (used as f64 / cap as f64) * 100.0
    }
}

/// Snapshot of `OutQueue` depth, byte usage, capacity buildup percentage, and
/// cumulative shedding/coalescing counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OutQueueStats {
    pub len: usize,
    pub bytes: usize,
    pub bulk_bytes: usize,
    pub max_bytes: usize,
    pub buildup_pct: f64,
    pub shed_total: u64,
    pub coalesced_total: u64,
}

/// Local WAL retention, unconfirmed backlog, and eviction telemetry (`docs/telemetry.md` §3.2, §3.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WalTelemetryStats {
    /// Total bytes across local `.wal` segments currently retained on disk.
    pub bytes: u64,
    /// Bytes across local `.wal` segments not yet confirmed by both Layer 1 and Layer 2.
    pub unconfirmed_bytes: u64,
    /// Configured local WAL retention cap in bytes (default 1 GiB native / 64 MiB web).
    pub cap_bytes: u64,
    /// `bytes / cap_bytes * 100.0` (`0.0` when `cap_bytes == 0`).
    pub buildup_pct: f64,
    /// `unconfirmed_bytes / cap_bytes * 100.0` (`0.0` when `cap_bytes == 0`).
    pub unconfirmed_pct: f64,
    /// Number of retained local `.wal` segments.
    pub segments: usize,
    /// Cumulative local `.wal` segments evicted under the retention cap.
    pub pruned_total: u64,
    /// Cumulative unconfirmed local `.wal` segments evicted by the hard-cap fallback.
    pub pruned_unconfirmed_total: u64,
}

impl WalTelemetryStats {
    pub fn new(
        bytes: u64,
        unconfirmed_bytes: u64,
        cap_bytes: u64,
        segments: usize,
        pruned_total: u64,
        pruned_unconfirmed_total: u64,
    ) -> Self {
        Self {
            bytes,
            unconfirmed_bytes,
            cap_bytes,
            buildup_pct: pct_of_cap(bytes, cap_bytes),
            unconfirmed_pct: pct_of_cap(unconfirmed_bytes, cap_bytes),
            segments,
            pruned_total,
            pruned_unconfirmed_total,
        }
    }
}

/// Layer 1 sync-confirmation lag summary computed from [`SyncConfirmSnapshot`] at `now_ms`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmLagStats {
    /// `now_ms.saturating_sub(min_confirmed_ts_ms)` across tracked confirmed paths,
    /// or `None` when idle / no peers / no confirmed paths.
    pub lag_ms: Option<u64>,
    /// Number of tracked paths not currently confirmed as caught up by any peer.
    pub unconfirmed_paths: usize,
}

impl ConfirmLagStats {
    /// Compute confirmation lag and unconfirmed path count from a [`SyncConfirmSnapshot`]
    /// using an explicit `now_ms` in the same clock domain as `PeerSyncConfirm::observed_at_ms`.
    pub fn from_snapshot(snapshot: &SyncConfirmSnapshot, now_ms: u64) -> Self {
        let views: Vec<_> = snapshot.peers.values().chain(snapshot.relayed.iter()).collect();
        if views.is_empty() {
            return Self::default();
        }

        let mut all_paths: BTreeSet<&str> = BTreeSet::new();
        for view in &views {
            for path in view.paths.keys() {
                all_paths.insert(path.as_str());
            }
        }
        if all_paths.is_empty() {
            return Self::default();
        }

        let mut unconfirmed_paths = 0usize;
        let mut min_confirmed_ts: Option<u64> = None;

        for path in all_paths {
            let newest_confirm = views
                .iter()
                .filter(|v| v.is_path_synced(path))
                .map(|v| v.observed_at_ms)
                .max();
            match newest_confirm {
                Some(ts) => {
                    min_confirmed_ts = Some(match min_confirmed_ts {
                        Some(cur) => cur.min(ts),
                        None => ts,
                    });
                }
                None => {
                    unconfirmed_paths += 1;
                }
            }
        }

        let lag_ms = min_confirmed_ts.map(|ts| now_ms.saturating_sub(ts));
        Self { lag_ms, unconfirmed_paths }
    }
}

/// Pure helper computing [`ConfirmLagStats`] from a [`SyncConfirmSnapshot`] and `now_ms`.
pub fn confirm_lag_stats(snapshot: &SyncConfirmSnapshot, now_ms: u64) -> ConfirmLagStats {
    ConfirmLagStats::from_snapshot(snapshot, now_ms)
}

/// Sync link & health section of [`SyncTelemetrySnapshot`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncStateSnapshot {
    pub health: SyncHealthState,
    pub link_state: String,
    pub write_block: Option<String>,
    pub peers: usize,
    pub conn_kind: ConnKind,
}

impl Default for SyncStateSnapshot {
    fn default() -> Self {
        Self {
            health: SyncHealthState::Unknown,
            link_state: "waiting".to_string(),
            write_block: None,
            peers: 0,
            conn_kind: ConnKind::Unknown,
        }
    }
}

/// Mesh counters section of [`SyncTelemetrySnapshot`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeshTelemetryStats {
    pub lagged_total: u64,
    pub assembler_evicted_total: u64,
    pub hello_sent_total: u64,
    pub hello_diff_files_total: u64,
    pub hello_diff_bytes_total: u64,
    pub state_digest_sent_total: u64,
    pub resync_req_sent_total: u64,
    pub mismatch_resends_total: u64,
}

impl From<SyncTelemetryCounters> for MeshTelemetryStats {
    fn from(c: SyncTelemetryCounters) -> Self {
        Self {
            lagged_total: c.lagged_total,
            assembler_evicted_total: c.assembler_evicted_total,
            hello_sent_total: c.hello_sent_total,
            hello_diff_files_total: c.hello_diff_files_total,
            hello_diff_bytes_total: c.hello_diff_bytes_total,
            state_digest_sent_total: c.state_digest_sent_total,
            resync_req_sent_total: c.resync_req_sent_total,
            mismatch_resends_total: c.mismatch_resends_total,
        }
    }
}

impl From<&SyncTelemetryCounters> for MeshTelemetryStats {
    fn from(c: &SyncTelemetryCounters) -> Self {
        Self::from(*c)
    }
}

/// Transport byte counters section of [`SyncTelemetrySnapshot`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetTelemetryStats {
    pub bytes_sent_total: u64,
    pub bytes_recv_total: u64,
}

/// Full structured sync telemetry snapshot matching `docs/telemetry.md` §3.2.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SyncTelemetrySnapshot {
    pub v: u32,
    pub kind: TelemetryKind,
    pub ts_ms: u64,
    pub board_fp: String,
    pub device_id: String,
    pub client: TelemetryClient,
    pub client_version: String,
    pub protocol_version: u32,
    pub sync: SyncStateSnapshot,
    pub out_queue: OutQueueStats,
    pub mesh: MeshTelemetryStats,
    pub net: NetTelemetryStats,
    pub confirm: ConfirmLagStats,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wal: Option<WalTelemetryStats>,
}

impl Default for SyncTelemetrySnapshot {
    fn default() -> Self {
        Self {
            v: TELEMETRY_SCHEMA_VERSION,
            kind: TelemetryKind::Periodic,
            ts_ms: 0,
            board_fp: String::new(),
            device_id: String::new(),
            client: TelemetryClient::Native,
            client_version: String::new(),
            protocol_version: PROTOCOL_VERSION,
            sync: SyncStateSnapshot::default(),
            out_queue: OutQueueStats::default(),
            mesh: MeshTelemetryStats::default(),
            net: NetTelemetryStats::default(),
            confirm: ConfirmLagStats::default(),
            wal: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::reconnect::PeerBook;
    use crate::sync::antientropy::AE_IMIN_MS;
    use crate::sync::confirm::SyncConfirmTracker;
    use crate::sync::mode::SyncMode;
    use crate::sync::outqueue::{coalesce_key, OutQueue, Scope};
    use crate::sync::resync::{DIGEST_CHECK_INTERVAL_MS, OUT_OF_SYNC_CONFIRM_MS};
    use crate::sync::session::{MeshEffect, MeshInput, MeshSession, MeshSessionConfig};
    use crate::sync::wire::{MeshMsg, SyncMsg, MESH_CHUNK_PAYLOAD};
    use crate::sync::Syncer;

    #[test]
    fn protocol_version_unchanged() {
        assert_eq!(PROTOCOL_VERSION, 10);
    }

    #[test]
    fn confirm_lag_stats_handles_idle_confirmed_and_unconfirmed_paths() {
        // Empty snapshot (no peers).
        let empty = SyncConfirmSnapshot::default();
        assert_eq!(
            ConfirmLagStats::from_snapshot(&empty, 10_000),
            ConfirmLagStats { lag_ms: None, unconfirmed_paths: 0 }
        );

        let mut writer = Syncer::new("dev-a");
        let mut peer_a = Syncer::new("peer-a");
        let mut peer_b = Syncer::new("peer-b");
        let mut tracker = SyncConfirmTracker::new();
        let id_a = [1u8; 32];
        let id_b = [2u8; 32];

        let m1 = writer.local_lww("a.bin", b"one".to_vec(), 100);
        let m2 = writer.local_lww("b.bin", b"two".to_vec(), 200);

        // Peer A has empty Hello -> both paths unconfirmed, lag_ms is None.
        tracker.observe_hello(id_a, &peer_a.hello(), 1_000);
        let s0 = tracker.snapshot(&writer, &SyncMode::ReadWrite);
        assert_eq!(
            confirm_lag_stats(&s0, 1_500),
            ConfirmLagStats { lag_ms: None, unconfirmed_paths: 2 }
        );

        // Peer A receives a.bin at t=1_200 -> 1 unconfirmed, lag_ms = 1_500 - 1_200 = 300.
        peer_a.receive(m1);
        tracker.observe_hello(id_a, &peer_a.hello(), 1_200);
        let s1 = tracker.snapshot(&writer, &SyncMode::ReadWrite);
        assert_eq!(
            confirm_lag_stats(&s1, 1_500),
            ConfirmLagStats { lag_ms: Some(300), unconfirmed_paths: 1 }
        );

        // Peer B receives b.bin at t=1_400 -> both paths confirmed by at least one peer,
        // oldest confirmed path is a.bin at 1_200 -> lag_ms = 1_620 - 1_200 = 420.
        peer_b.receive(m2);
        tracker.observe_hello(id_b, &peer_b.hello(), 1_400);
        let s2 = tracker.snapshot(&writer, &SyncMode::ReadWrite);
        assert_eq!(
            confirm_lag_stats(&s2, 1_620),
            ConfirmLagStats { lag_ms: Some(420), unconfirmed_paths: 0 }
        );

        // Clock skew / earlier now_ms saturates cleanly at 0.
        assert_eq!(
            confirm_lag_stats(&s2, 1_000),
            ConfirmLagStats { lag_ms: Some(0), unconfirmed_paths: 0 }
        );
    }

    #[test]
    fn mesh_session_and_syncer_increment_all_telemetry_counters() {
        let my_id = [1u8; 32];
        let peer_id = [2u8; 32];
        let mut session = MeshSession::new(
            MeshSessionConfig {
                my_id,
                bootstrap: None,
                seed: 42,
                now_ms: 0,
                online: true,
                rejoin_max_ms: None,
            },
            PeerBook::new([9u8; 32]),
        );

        // Neighbor up so AE and StateDigest can fire.
        let _ = session.handle(MeshInput::NeighborUp {
            peer: peer_id,
            neighbors: vec![peer_id],
            now_ms: 100,
            unix_now_secs: 1,
        });

        // 1. Lagged counter.
        let effs = session.handle(MeshInput::Lagged { now_ms: 200 });
        assert!(effs.iter().any(|e| matches!(e, MeshEffect::LogLagged)));
        let _ = session.handle(MeshInput::Lagged { now_ms: 250 }); // throttled log, still counted
        assert_eq!(session.telemetry_counters().lagged_total, 2);

        // 2. Assembler eviction counter: feed 68 distinct incomplete chunk ids (cap is 64).
        for id in 1u64..=68 {
            let chunk = MeshMsg::Chunk {
                id,
                index: 0,
                total: 2,
                bytes: vec![0u8; 8],
            };
            let plain = postcard::to_allocvec(&chunk).unwrap();
            let _ = session.handle(MeshInput::Frame {
                from: peer_id,
                direct: true,
                plain,
                now_ms: 300,
                unix_now_secs: 1,
                can_answer_auth_complete: false,
            });
        }
        assert!(session.telemetry_counters().assembler_evicted_total >= 4);

        // 3. OutQueue coalescing and shedding counters.
        let m1 = SyncMsg::Lww { path: "dup.bin".into(), version: 1, bytes: vec![1; 16] };
        let m2 = SyncMsg::Lww { path: "dup.bin".into(), version: 2, bytes: vec![2; 16] };
        session.enqueue(Scope::Swarm, coalesce_key(&m1), &MeshMsg::Sync(m1));
        session.enqueue(Scope::Swarm, coalesce_key(&m2), &MeshMsg::Sync(m2));
        assert_eq!(session.out_queue_stats().coalesced_total, 1);
        assert_eq!(session.telemetry_counters().outbound_coalesced_total, 1);

        // Shed on a tight external queue and verify stats + telemetry_counters_with.
        let mut tight = OutQueue::with_max_bytes(4_000);
        for i in 0..5 {
            let big = SyncMsg::Lww {
                path: format!("big-{i}.bin"),
                version: 1,
                bytes: vec![0u8; 2_500],
            };
            tight.push(Scope::Swarm, coalesce_key(&big), &MeshMsg::Sync(big));
        }
        let q_stats = tight.stats();
        assert!(q_stats.shed_total >= 1);
        assert!(q_stats.len >= 1);
        assert!(q_stats.bytes > 0);

        // 4. AeTick triggers PublishHello and (after DIGEST_CHECK_INTERVAL_MS) SendStateDigest.
        let ae_t = 100 + AE_IMIN_MS + DIGEST_CHECK_INTERVAL_MS + 10_000;
        let ae_effs = session.handle(MeshInput::AeTick {
            now_ms: ae_t,
            generation: 1,
            neighbors: vec![peer_id],
            external_shed: Some(q_stats.shed_total),
        });
        assert!(ae_effs.iter().any(|e| matches!(e, MeshEffect::PublishHello { .. })));
        assert!(ae_effs.iter().any(|e| matches!(e, MeshEffect::SendStateDigest)));
        assert!(ae_effs.iter().any(|e| matches!(e, MeshEffect::LogAssemblerEvicted { .. })));
        assert!(ae_effs.iter().any(|e| matches!(e, MeshEffect::LogOutboundShed { .. })));

        // 5. OutOfSyncTracker mismatch -> first Hello, then confirmed ResyncRequest + mismatch resend.
        let d_effs_1 = session.handle(MeshInput::PeerStateDigest {
            from: peer_id,
            remote_digest: [0xAA; 32],
            local_digest: [0xBB; 32],
            now_ms: ae_t + 1_000,
        });
        assert!(d_effs_1.iter().any(|e| matches!(e, MeshEffect::PublishHello { .. })));

        let d_effs_2 = session.handle(MeshInput::PeerStateDigest {
            from: peer_id,
            remote_digest: [0xAA; 32],
            local_digest: [0xBB; 32],
            now_ms: ae_t + 1_000 + OUT_OF_SYNC_CONFIRM_MS,
        });
        assert!(d_effs_2.iter().any(|e| matches!(e, MeshEffect::SendResyncRequest)));
        assert!(d_effs_2.iter().any(|e| matches!(e, MeshEffect::TriggerPacedFullResend)));

        // 6. Syncer Hello reply diff count & encoded bytes.
        let mut host = Syncer::new("host");
        let empty_peer = Syncer::new("joiner");
        let _ = host.local_lww("a.bin", vec![7u8; 64], 1);
        let _ = host.local_text("note.md", "hello telemetry\n");
        let applied = host.receive(empty_peer.hello());
        assert_eq!(applied.replies.len(), 2);
        assert_eq!(host.hello_diff_files_total(), 2);
        assert!(host.hello_diff_bytes_total() > 64);

        let counters = session.telemetry_counters_with(&tight, Some(&host));
        assert_eq!(counters.lagged_total, 2);
        assert!(counters.assembler_evicted_total >= 4);
        assert_eq!(counters.outbound_shed_total, q_stats.shed_total);
        assert_eq!(counters.hello_sent_total, 2); // AeTick + first digest mismatch
        assert_eq!(counters.hello_diff_files_total, 2);
        assert_eq!(counters.hello_diff_bytes_total, host.hello_diff_bytes_total());
        assert_eq!(counters.state_digest_sent_total, 1);
        assert_eq!(counters.resync_req_sent_total, 1);
        assert_eq!(counters.mismatch_resends_total, 1);
        let _ = MESH_CHUNK_PAYLOAD;
    }

    #[test]
    fn snapshot_serde_roundtrip() {
        let snap = SyncTelemetrySnapshot {
            v: TELEMETRY_SCHEMA_VERSION,
            kind: TelemetryKind::Anomaly,
            ts_ms: 1_766_000_015_000,
            board_fp: "a1b2c3d4".into(),
            device_id: "9f8e7d6c5b4a3210".into(),
            client: TelemetryClient::Native,
            client_version: "0.1.21".into(),
            protocol_version: PROTOCOL_VERSION,
            sync: SyncStateSnapshot {
                health: SyncHealthState::Synced,
                link_state: "connected".into(),
                write_block: None,
                peers: 2,
                conn_kind: ConnKind::Direct,
            },
            out_queue: OutQueueStats {
                len: 1,
                bytes: 512,
                bulk_bytes: 256,
                max_bytes: 4 * 1024 * 1024,
                buildup_pct: (512.0 / (4.0 * 1024.0 * 1024.0)) * 100.0,
                shed_total: 3,
                coalesced_total: 14,
            },
            mesh: MeshTelemetryStats {
                lagged_total: 1,
                assembler_evicted_total: 2,
                hello_sent_total: 4,
                hello_diff_files_total: 5,
                hello_diff_bytes_total: 18_432,
                state_digest_sent_total: 12,
                resync_req_sent_total: 1,
                mismatch_resends_total: 1,
            },
            net: NetTelemetryStats {
                bytes_sent_total: 94_208,
                bytes_recv_total: 61_440,
            },
            confirm: ConfirmLagStats {
                lag_ms: Some(420),
                unconfirmed_paths: 0,
            },
            wal: Some(WalTelemetryStats::new(
                128 * 1024,
                32 * 1024,
                1024 * 1024,
                4,
                2,
                0,
            )),
        };
        let encoded = postcard::to_allocvec(&snap).unwrap();
        let decoded: SyncTelemetrySnapshot = postcard::from_bytes(&encoded).unwrap();
        assert_eq!(decoded, snap);
    }

    #[test]
    fn out_queue_stats_reports_max_bytes_and_buildup_pct() {
        let mut q = OutQueue::with_max_bytes(1000);
        assert_eq!(q.stats().max_bytes, 1000);
        assert_eq!(q.stats().buildup_pct, 0.0);

        let msg = crate::sync::MeshMsg::Sync(crate::sync::SyncMsg::Lww {
            path: "a.bin".into(),
            version: 1,
            bytes: vec![0u8; 200],
        });
        q.push(crate::sync::outqueue::Scope::Swarm, None, &msg);
        let stats = q.stats();
        assert!(stats.bytes >= 200);
        assert_eq!(stats.max_bytes, 1000);
        let expected_pct = (stats.bytes as f64 / 1000.0) * 100.0;
        assert!((stats.buildup_pct - expected_pct).abs() < 1e-9);
    }

    #[test]
    fn wal_telemetry_stats_computes_buildup_percentages_safely() {
        let stats = WalTelemetryStats::new(512, 128, 1024, 3, 5, 1);
        assert!((stats.buildup_pct - 50.0).abs() < 1e-9);
        assert!((stats.unconfirmed_pct - 12.5).abs() < 1e-9);
        assert_eq!(stats.segments, 3);
        assert_eq!(stats.pruned_total, 5);
        assert_eq!(stats.pruned_unconfirmed_total, 1);

        // Zero cap never produces NaN/Inf.
        let zero_cap = WalTelemetryStats::new(512, 128, 0, 1, 0, 0);
        assert_eq!(zero_cap.buildup_pct, 0.0);
        assert_eq!(zero_cap.unconfirmed_pct, 0.0);
    }
}
