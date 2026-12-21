//! Native live sync progress aggregation and verified-convergence helper (`wait_converged`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use riftpipe_core::sync::blob::BlobHash;
use riftpipe_core::sync::confirm::SyncConfirmSnapshot;
use riftpipe_core::sync::progress::{
    InFlightFile, PeerProgress, SyncProgressSnapshot, TransferDirection,
};
use riftpipe_core::sync::telemetry::ConnKind;
use tokio::sync::watch;

/// Configuration for [`wait_converged`].
#[derive(Debug, Clone)]
pub struct ConvergeOpts {
    /// Minimum number of peers that must be observed & confirmed mutually in sync (default: 1).
    pub min_peers: usize,
    /// Stability window after convergence conditions first hold, guarding against late manifests
    /// or immediate follow-up chunks (default: 500ms).
    pub quiet_window: Duration,
    /// Maximum time to wait before returning `ConvergeError::Timeout` (default: `Some(60s)`).
    pub timeout: Option<Duration>,
}

impl Default for ConvergeOpts {
    fn default() -> Self {
        Self {
            min_peers: 1,
            quiet_window: Duration::from_millis(500),
            timeout: Some(Duration::from_secs(60)),
        }
    }
}

/// Errors returned by [`wait_converged`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConvergeError {
    Timeout,
    ChannelClosed,
}

impl fmt::Display for ConvergeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => write!(f, "timed out waiting for sync convergence"),
            Self::ChannelClosed => write!(f, "sync watch channel closed before convergence"),
        }
    }
}

impl std::error::Error for ConvergeError {}

/// Pure convergence predicate combining Layer 1 [`SyncConfirmSnapshot`] confirmation with
/// [`SyncProgressSnapshot`] transfer/queue state.
pub fn is_converged(
    confirm: &SyncConfirmSnapshot,
    prog: &SyncProgressSnapshot,
    min_peers: usize,
) -> bool {
    confirm.peer_count_confirmed() >= min_peers
        && prog.pending_inbound_blobs == 0
        && prog.in_flight.is_empty()
        && prog.outbound_queued_bytes == 0
}

async fn wait_optional_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(dl) => tokio::time::sleep_until(dl).await,
        None => std::future::pending::<()>().await,
    }
}

/// Wait until Layer 1 `SyncConfirmTracker` confirms at least `opts.min_peers` peers have
/// mutually converged with our local state AND no inbound blobs, in-flight transfers, or outbound
/// queued bytes remain continuously for `opts.quiet_window`.
pub async fn wait_converged(
    confirm_rx: &mut watch::Receiver<SyncConfirmSnapshot>,
    progress_rx: &mut watch::Receiver<SyncProgressSnapshot>,
    opts: ConvergeOpts,
) -> Result<SyncProgressSnapshot, ConvergeError> {
    let deadline = opts.timeout.map(|d| tokio::time::Instant::now() + d);
    let mut converged_since: Option<tokio::time::Instant> = None;

    loop {
        let now_converged = {
            let confirm = confirm_rx.borrow_and_update();
            let prog = progress_rx.borrow_and_update();
            is_converged(&confirm, &prog, opts.min_peers)
        };

        if now_converged {
            let now = tokio::time::Instant::now();
            let since = *converged_since.get_or_insert(now);
            let quiet_until = since + opts.quiet_window;
            if now >= quiet_until {
                let mut snap = progress_rx.borrow().clone();
                snap.converged = true;
                return Ok(snap);
            }

            tokio::select! {
                _ = tokio::time::sleep_until(quiet_until) => {
                    let still_converged = {
                        let confirm = confirm_rx.borrow_and_update();
                        let prog = progress_rx.borrow_and_update();
                        is_converged(&confirm, &prog, opts.min_peers)
                    };
                    if still_converged {
                        let mut snap = progress_rx.borrow().clone();
                        snap.converged = true;
                        return Ok(snap);
                    }
                    converged_since = None;
                }
                res = confirm_rx.changed() => {
                    if res.is_err() {
                        return Err(ConvergeError::ChannelClosed);
                    }
                }
                res = progress_rx.changed() => {
                    if res.is_err() {
                        return Err(ConvergeError::ChannelClosed);
                    }
                }
                _ = wait_optional_deadline(deadline), if deadline.is_some() => {
                    return Err(ConvergeError::Timeout);
                }
            }
        } else {
            converged_since = None;
            if let Some(dl) = deadline {
                if tokio::time::Instant::now() >= dl {
                    return Err(ConvergeError::Timeout);
                }
            }
            tokio::select! {
                res = confirm_rx.changed() => {
                    if res.is_err() {
                        return Err(ConvergeError::ChannelClosed);
                    }
                }
                res = progress_rx.changed() => {
                    if res.is_err() {
                        return Err(ConvergeError::ChannelClosed);
                    }
                }
                _ = wait_optional_deadline(deadline), if deadline.is_some() => {
                    return Err(ConvergeError::Timeout);
                }
            }
        }
    }
}

/// Stateful per-session aggregator that projects gossip + `BLOB_ALPN` activity into
/// [`SyncProgressSnapshot`]s.
#[derive(Debug, Default)]
pub struct ProgressTracker {
    files_sent: u64,
    files_received: u64,
    in_flight: BTreeMap<(TransferDirection, [u8; 32], BlobHash), InFlightFile>,
    peer_bytes: BTreeMap<[u8; 32], (u64, u64)>,
    peer_conn_kinds: BTreeMap<[u8; 32], ConnKind>,
}

impl ProgressTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_file_sent(&mut self) {
        self.files_sent = self.files_sent.saturating_add(1);
    }

    pub fn record_file_received(&mut self) {
        self.files_received = self.files_received.saturating_add(1);
    }

    pub fn record_peer_bytes_received(&mut self, peer_id: [u8; 32], bytes: u64) {
        let entry = self.peer_bytes.entry(peer_id).or_insert((0, 0));
        entry.1 = entry.1.saturating_add(bytes);
    }

    pub fn record_peer_bytes_sent(&mut self, peer_id: [u8; 32], bytes: u64) {
        let entry = self.peer_bytes.entry(peer_id).or_insert((0, 0));
        entry.0 = entry.0.saturating_add(bytes);
    }

    pub fn set_peer_conn_kind(&mut self, peer_id: [u8; 32], kind: ConnKind) {
        self.peer_conn_kinds.insert(peer_id, kind);
    }

    /// Record a live chunk-level `BLOB_ALPN` progress update.
    #[allow(clippy::too_many_arguments)]
    pub fn record_blob_progress(
        &mut self,
        peer_id: [u8; 32],
        file_hash: BlobHash,
        path: String,
        direction: TransferDirection,
        total_bytes: u64,
        transferred_bytes: u64,
        chunks_done: u32,
        chunks_total: u32,
        finished: bool,
    ) {
        let key = (direction, peer_id, file_hash);
        let prev_transferred = self
            .in_flight
            .get(&key)
            .map_or(0, |f| f.transferred_bytes);
        let delta = transferred_bytes.saturating_sub(prev_transferred);
        if delta > 0 {
            match direction {
                TransferDirection::Sending => self.record_peer_bytes_sent(peer_id, delta),
                TransferDirection::Receiving => self.record_peer_bytes_received(peer_id, delta),
            }
        }
        if finished {
            self.in_flight.remove(&key);
        } else {
            self.in_flight.insert(
                key,
                InFlightFile {
                    path,
                    direction,
                    total_bytes,
                    transferred_bytes,
                    chunks_done,
                    chunks_total,
                },
            );
        }
    }

    /// Remove any in-flight receive entries for `file_hash` (called on fetch completion or error).
    pub fn clear_in_flight_receive(&mut self, file_hash: &BlobHash) {
        self.in_flight
            .retain(|(dir, _, fh), _| !(*dir == TransferDirection::Receiving && fh == file_hash));
    }

    /// Build a [`SyncProgressSnapshot`] from the current tracker state plus session counters.
    #[allow(clippy::too_many_arguments)]
    pub fn snapshot(
        &self,
        confirm: &SyncConfirmSnapshot,
        net_sent: u64,
        net_recv: u64,
        blob_sent: u64,
        blob_recv: u64,
        pending_inbound_blobs: usize,
        outbound_queued_bytes: usize,
        neighbors: &[[u8; 32]],
        updated_at_ms: u64,
    ) -> SyncProgressSnapshot {
        let mut peer_ids: BTreeSet<[u8; 32]> = neighbors.iter().copied().collect();
        peer_ids.extend(confirm.peers.keys().copied());

        let peers: Vec<PeerProgress> = peer_ids
            .into_iter()
            .map(|peer_id| {
                let conn_kind = self
                    .peer_conn_kinds
                    .get(&peer_id)
                    .copied()
                    .unwrap_or(ConnKind::Unknown);
                let (bytes_sent, bytes_received) =
                    self.peer_bytes.get(&peer_id).copied().unwrap_or((0, 0));
                let in_sync = confirm
                    .peer(&peer_id)
                    .is_some_and(|p| p.is_mutually_synced());
                PeerProgress {
                    peer_id,
                    conn_kind,
                    bytes_sent,
                    bytes_received,
                    in_sync,
                }
            })
            .collect();

        let in_flight: Vec<InFlightFile> = self.in_flight.values().cloned().collect();
        let bytes_sent = net_sent.saturating_add(blob_sent);
        let bytes_received = net_recv.saturating_add(blob_recv);

        let mut snap = SyncProgressSnapshot {
            files_sent: self.files_sent,
            files_received: self.files_received,
            bytes_sent,
            bytes_received,
            in_flight,
            peers,
            pending_inbound_blobs,
            outbound_queued_bytes,
            converged: false,
            updated_at_ms,
        };
        snap.converged = is_converged(confirm, &snap, 1);
        snap
    }
}

/// Compare two [`SyncProgressSnapshot`]s ignoring `updated_at_ms` so periodic ticks only
/// broadcast when observable progress actually changes.
pub fn snapshot_changed(a: &SyncProgressSnapshot, b: &SyncProgressSnapshot) -> bool {
    a.files_sent != b.files_sent
        || a.files_received != b.files_received
        || a.bytes_sent != b.bytes_sent
        || a.bytes_received != b.bytes_received
        || a.in_flight != b.in_flight
        || a.peers != b.peers
        || a.pending_inbound_blobs != b.pending_inbound_blobs
        || a.outbound_queued_bytes != b.outbound_queued_bytes
        || a.converged != b.converged
}

#[cfg(test)]
mod tests {
    use super::*;
    use riftpipe_core::sync::confirm::PeerSyncConfirm;

    fn confirmed_snap(peer_ids: &[[u8; 32]], peer_ahead: bool) -> SyncConfirmSnapshot {
        let mut peers = BTreeMap::new();
        for &peer in peer_ids {
            peers.insert(
                peer,
                PeerSyncConfirm {
                    peer,
                    observed_at_ms: 100,
                    paths: BTreeMap::new(),
                    all_local_synced: true,
                    peer_ahead,
                },
            );
        }
        SyncConfirmSnapshot {
            local_wal_writer: "local".to_string(),
            local_generation: 1,
            peers,
            relayed: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn wait_converged_immediate_when_already_synced() {
        let peer = [1u8; 32];
        let (_confirm_tx, mut confirm_rx) = watch::channel(confirmed_snap(&[peer], false));
        let (_prog_tx, mut prog_rx) = watch::channel(SyncProgressSnapshot {
            files_received: 2,
            bytes_received: 4096,
            converged: true,
            ..SyncProgressSnapshot::default()
        });

        let opts = ConvergeOpts {
            min_peers: 1,
            quiet_window: Duration::from_millis(200),
            timeout: Some(Duration::from_secs(5)),
        };

        let start = tokio::time::Instant::now();
        let snap = wait_converged(&mut confirm_rx, &mut prog_rx, opts)
            .await
            .expect("should converge");
        assert!(snap.converged);
        assert_eq!(snap.files_received, 2);
        assert!(start.elapsed() >= Duration::from_millis(200));
    }

    #[tokio::test(start_paused = true)]
    async fn wait_converged_resets_quiet_window_when_new_blob_arrives() {
        let peer = [2u8; 32];
        let (_confirm_tx, mut confirm_rx) = watch::channel(confirmed_snap(&[peer], false));
        let (prog_tx, mut prog_rx) = watch::channel(SyncProgressSnapshot::default());

        let opts = ConvergeOpts {
            min_peers: 1,
            quiet_window: Duration::from_millis(500),
            timeout: Some(Duration::from_secs(5)),
        };

        let mut waiter = tokio::spawn(async move {
            wait_converged(&mut confirm_rx, &mut prog_rx, opts).await
        });

        // Advance 300ms (< 500ms quiet window), then start an in-flight blob.
        tokio::time::advance(Duration::from_millis(300)).await;
        tokio::task::yield_now().await;

        prog_tx
            .send(SyncProgressSnapshot {
                pending_inbound_blobs: 1,
                in_flight: vec![InFlightFile {
                    path: "bin/archive.bin".to_string(),
                    direction: TransferDirection::Receiving,
                    total_bytes: 1024,
                    transferred_bytes: 512,
                    chunks_done: 1,
                    chunks_total: 2,
                }],
                ..SyncProgressSnapshot::default()
            })
            .unwrap();

        // Advance 400ms more: must still NOT be converged while blob is in-flight.
        tokio::time::advance(Duration::from_millis(400)).await;
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished(), "must not converge while blob is in-flight");

        // Complete the blob.
        prog_tx
            .send(SyncProgressSnapshot {
                files_received: 1,
                bytes_received: 1024,
                pending_inbound_blobs: 0,
                in_flight: Vec::new(),
                converged: true,
                ..SyncProgressSnapshot::default()
            })
            .unwrap();

        // Advance 300ms (< 500ms quiet window): still waiting for quiet window.
        tokio::time::advance(Duration::from_millis(300)).await;
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished(), "must wait full quiet window after blob finishes");

        // Advance remaining 250ms -> converges!
        tokio::time::advance(Duration::from_millis(250)).await;
        let snap = (&mut waiter).await.unwrap().expect("should converge");
        assert!(snap.converged);
        assert_eq!(snap.bytes_received, 1024);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_converged_blocks_while_peer_ahead_and_times_out() {
        let peer = [3u8; 32];
        let (_confirm_tx, mut confirm_rx) = watch::channel(confirmed_snap(&[peer], true));
        let (_prog_tx, mut prog_rx) = watch::channel(SyncProgressSnapshot::default());

        let opts = ConvergeOpts {
            min_peers: 1,
            quiet_window: Duration::from_millis(100),
            timeout: Some(Duration::from_millis(500)),
        };

        let err = wait_converged(&mut confirm_rx, &mut prog_rx, opts)
            .await
            .expect_err("should time out while peer_ahead == true");
        assert_eq!(err, ConvergeError::Timeout);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_converged_returns_channel_closed_when_sender_drops() {
        let (confirm_tx, mut confirm_rx) = watch::channel(SyncConfirmSnapshot::default());
        let (_prog_tx, mut prog_rx) = watch::channel(SyncProgressSnapshot::default());

        let opts = ConvergeOpts {
            min_peers: 1,
            quiet_window: Duration::from_millis(100),
            timeout: Some(Duration::from_secs(5)),
        };

        drop(confirm_tx);
        let err = wait_converged(&mut confirm_rx, &mut prog_rx, opts)
            .await
            .expect_err("should return ChannelClosed");
        assert_eq!(err, ConvergeError::ChannelClosed);
    }
}
