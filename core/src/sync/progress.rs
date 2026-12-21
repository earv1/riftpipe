//! Platform-agnostic live sync progress snapshot types.
//!
//! Pure Rust, sans-I/O, wasm32-safe, zero transport dependencies — shared by
//! native (`riftpipe`), CLI (`riftpipe-cli`), and browser (`riftpipe-web`).

use serde::{Deserialize, Serialize};

use crate::sync::telemetry::ConnKind;

/// Direction of an in-flight large-file (`BLOB_ALPN`) transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum TransferDirection {
    Sending,
    Receiving,
}

/// Live chunk-level progress for an active large-file transfer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InFlightFile {
    pub path: String,
    pub direction: TransferDirection,
    pub total_bytes: u64,
    pub transferred_bytes: u64,
    pub chunks_done: u32,
    pub chunks_total: u32,
}

/// Per-peer progress summary inside [`SyncProgressSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerProgress {
    pub peer_id: [u8; 32],
    pub conn_kind: ConnKind,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub in_sync: bool,
}

/// Point-in-time snapshot of live sync progress across gossip and `BLOB_ALPN`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncProgressSnapshot {
    pub files_sent: u64,
    pub files_received: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub in_flight: Vec<InFlightFile>,
    pub peers: Vec<PeerProgress>,
    pub pending_inbound_blobs: usize,
    pub outbound_queued_bytes: usize,
    pub converged: bool,
    pub updated_at_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_snapshot_is_empty_and_not_converged() {
        let snap = SyncProgressSnapshot::default();
        assert_eq!(snap.files_sent, 0);
        assert_eq!(snap.files_received, 0);
        assert_eq!(snap.bytes_sent, 0);
        assert_eq!(snap.bytes_received, 0);
        assert!(snap.in_flight.is_empty());
        assert!(snap.peers.is_empty());
        assert_eq!(snap.pending_inbound_blobs, 0);
        assert_eq!(snap.outbound_queued_bytes, 0);
        assert!(!snap.converged);
        assert_eq!(snap.updated_at_ms, 0);
    }

    #[test]
    fn snapshot_roundtrips_json_and_postcard() {
        let snap = SyncProgressSnapshot {
            files_sent: 2,
            files_received: 5,
            bytes_sent: 1024,
            bytes_received: 10 * 1024 * 1024,
            in_flight: vec![InFlightFile {
                path: "bin/archive.bin".to_string(),
                direction: TransferDirection::Receiving,
                total_bytes: 10 * 1024 * 1024,
                transferred_bytes: 5 * 1024 * 1024,
                chunks_done: 10,
                chunks_total: 20,
            }],
            peers: vec![PeerProgress {
                peer_id: [7u8; 32],
                conn_kind: ConnKind::Direct,
                bytes_sent: 1024,
                bytes_received: 5 * 1024 * 1024,
                in_sync: false,
            }],
            pending_inbound_blobs: 1,
            outbound_queued_bytes: 0,
            converged: false,
            updated_at_ms: 123_456,
        };

        let bytes = postcard::to_allocvec(&snap).expect("serialize postcard");
        let from_bytes: SyncProgressSnapshot =
            postcard::from_bytes(&bytes).expect("deserialize postcard");
        assert_eq!(from_bytes, snap);
    }
}
