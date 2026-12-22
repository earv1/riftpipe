//! Periodic and on-demand out-of-sync detection with cooldown-gated full resend.
//!
//! Pure Rust, sans-I/O, explicit `now_ms`: owned by [`super::session::MeshSession`].
//!
//! Full (`SyncMode::ReadWrite`) peers periodically broadcast their live-state
//! [`super::head::sync_state_digest`] (tombstones excluded) to direct neighbors.
//! A single mismatch triggers a `Hello` exchange first; only if the mismatch
//! persists past [`OUT_OF_SYNC_CONFIRM_MS`] (and outside [`RESEND_COOLDOWN_MS`]
//! with no bulk pacer active) does the tracker escalate to a paced full resend
//! and `ResyncRequest`.

use std::collections::BTreeMap;

use super::mode::SyncMode;

/// How often a `SyncMode::ReadWrite` peer broadcasts its `StateDigest` to direct neighbors.
pub const DIGEST_CHECK_INTERVAL_MS: u64 = 30_000;
/// How long a digest mismatch with a peer must persist before escalating from `Hello` to full resend.
pub const OUT_OF_SYNC_CONFIRM_MS: u64 = 10_000;
/// Minimum interval between automatic full resends / resync requests.
pub const RESEND_COOLDOWN_MS: u64 = 60_000;

/// Action requested after observing a peer's `SyncMsg::StateDigest`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigestAction {
    /// Digests matched, peer is scoped, mismatch not yet confirmed, or resend is on cooldown.
    None,
    /// First mismatch observed with this peer: try a cheap `Hello` diff first.
    SendHello,
    /// Confirmed mismatch on a `SyncMode::Sink` peer: ask full peers for a paced resend.
    SendResyncRequest,
    /// Confirmed mismatch on a `SyncMode::ReadWrite` peer: send a paced full resend and ask peers to do the same.
    TriggerFullResendAndRequest,
}

/// Action requested for an explicit user/operator manual resync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManualResyncAction {
    /// `SyncMode::Scoped`: broadcast a `Hello` only (full-tree digest/resend is meaningless).
    HelloOnly,
    /// `SyncMode::Sink`: broadcast `Hello` and `ResyncRequest` without sending full state.
    HelloAndRequest,
    /// `SyncMode::ReadWrite`: broadcast `Hello`, `ResyncRequest`, and enqueue a paced full resend.
    HelloRequestAndResend,
}

/// Sans-I/O out-of-sync detector and resend cooldown state machine.
#[derive(Debug)]
pub struct OutOfSyncTracker {
    last_digest_sent_ms: Option<u64>,
    suspected_since: BTreeMap<[u8; 32], u64>,
    last_resend_ms: Option<u64>,
    mismatch_resends: u64,
}

impl OutOfSyncTracker {
    pub fn new(now_ms: u64) -> Self {
        Self {
            last_digest_sent_ms: Some(now_ms),
            suspected_since: BTreeMap::new(),
            last_resend_ms: None,
            mismatch_resends: 0,
        }
    }

    /// Periodic tick: returns `true` when this peer should broadcast `SyncMsg::StateDigest`
    /// to its direct neighbors.
    pub fn tick(
        &mut self,
        now_ms: u64,
        mode: &SyncMode,
        has_neighbors: bool,
        pacer_active: bool,
    ) -> bool {
        if !mode.is_read_write() || !has_neighbors || pacer_active {
            return false;
        }
        let due = self
            .last_digest_sent_ms
            .is_none_or(|t| now_ms.saturating_sub(t) >= DIGEST_CHECK_INTERVAL_MS);
        if due {
            self.last_digest_sent_ms = Some(now_ms);
        }
        due
    }

    /// Compare a remote peer's `StateDigest` against our local live-state digest.
    pub fn on_peer_digest(
        &mut self,
        from: [u8; 32],
        remote_digest: [u8; 32],
        local_digest: [u8; 32],
        now_ms: u64,
        mode: &SyncMode,
        pacer_active: bool,
    ) -> DigestAction {
        if !mode.allows_all_inbound() {
            return DigestAction::None;
        }
        if remote_digest == local_digest {
            self.suspected_since.remove(&from);
            return DigestAction::None;
        }
        let Some(&first) = self.suspected_since.get(&from) else {
            self.suspected_since.insert(from, now_ms);
            return DigestAction::SendHello;
        };
        if now_ms.saturating_sub(first) < OUT_OF_SYNC_CONFIRM_MS {
            return DigestAction::None;
        }
        if pacer_active || !self.cooldown_clear(now_ms) {
            return DigestAction::None;
        }
        self.last_resend_ms = Some(now_ms);
        self.suspected_since.clear();
        if mode.is_read_write() {
            self.mismatch_resends += 1;
            DigestAction::TriggerFullResendAndRequest
        } else {
            DigestAction::SendResyncRequest
        }
    }

    /// Decide whether to answer an incoming `SyncMsg::ResyncRequest` with a paced full resend.
    pub fn on_resync_request(
        &mut self,
        now_ms: u64,
        mode: &SyncMode,
        pacer_active: bool,
    ) -> bool {
        if !mode.is_read_write() || pacer_active || !self.cooldown_clear(now_ms) {
            return false;
        }
        self.last_resend_ms = Some(now_ms);
        self.suspected_since.clear();
        self.mismatch_resends += 1;
        true
    }

    /// Clear any pending mismatch suspicion for a disconnected neighbor.
    pub fn on_neighbor_down(&mut self, peer: [u8; 32]) {
        self.suspected_since.remove(&peer);
    }

    /// Explicit operator/user resync (bypasses automatic cooldown and resets suspicion).
    pub fn request_manual_resync(&mut self, now_ms: u64, mode: &SyncMode) -> ManualResyncAction {
        self.suspected_since.clear();
        match mode {
            SyncMode::ReadWrite => {
                self.last_resend_ms = Some(now_ms);
                ManualResyncAction::HelloRequestAndResend
            }
            SyncMode::Sink(_) => {
                self.last_resend_ms = Some(now_ms);
                ManualResyncAction::HelloAndRequest
            }
            SyncMode::Scoped { .. } | SyncMode::Source => ManualResyncAction::HelloOnly,
        }
    }

    /// Number of automatic mismatch/request-driven full resends triggered.
    pub fn mismatch_resends(&self) -> u64 {
        self.mismatch_resends
    }

    fn cooldown_clear(&self, now_ms: u64) -> bool {
        self.last_resend_ms
            .is_none_or(|t| now_ms.saturating_sub(t) >= RESEND_COOLDOWN_MS)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periodic_digest_fires_only_for_read_write_with_neighbors_and_idle_pacer() {
        let mut t = OutOfSyncTracker::new(1_000);
        let rw = SyncMode::ReadWrite;
        let sink = SyncMode::sink();
        let scoped = SyncMode::scoped(["a/"], ["b/"]);

        assert!(!t.tick(1_000 + DIGEST_CHECK_INTERVAL_MS - 1, &rw, true, false));
        assert!(!t.tick(1_000 + DIGEST_CHECK_INTERVAL_MS, &sink, true, false));
        assert!(!t.tick(1_000 + DIGEST_CHECK_INTERVAL_MS, &scoped, true, false));
        assert!(!t.tick(1_000 + DIGEST_CHECK_INTERVAL_MS, &rw, false, false));
        assert!(!t.tick(1_000 + DIGEST_CHECK_INTERVAL_MS, &rw, true, true));

        assert!(t.tick(1_000 + DIGEST_CHECK_INTERVAL_MS, &rw, true, false));
        assert!(!t.tick(1_000 + DIGEST_CHECK_INTERVAL_MS + 1, &rw, true, false));
        assert!(t.tick(1_000 + 2 * DIGEST_CHECK_INTERVAL_MS, &rw, true, false));
    }

    #[test]
    fn first_mismatch_sends_hello_confirmed_mismatch_triggers_resend_then_cooldown() {
        let mut t = OutOfSyncTracker::new(0);
        let peer = [7u8; 32];
        let a = [1u8; 32];
        let b = [2u8; 32];
        let rw = SyncMode::ReadWrite;

        // First mismatch -> Hello only.
        assert_eq!(t.on_peer_digest(peer, b, a, 10_000, &rw, false), DigestAction::SendHello);
        // Before confirm window -> None.
        assert_eq!(
            t.on_peer_digest(peer, b, a, 10_000 + OUT_OF_SYNC_CONFIRM_MS - 1, &rw, false),
            DigestAction::None
        );
        // At confirm window while pacer active -> suppressed.
        assert_eq!(
            t.on_peer_digest(peer, b, a, 10_000 + OUT_OF_SYNC_CONFIRM_MS, &rw, true),
            DigestAction::None
        );
        // At confirm window with idle pacer -> TriggerFullResendAndRequest.
        let trigger_at = 10_000 + OUT_OF_SYNC_CONFIRM_MS;
        assert_eq!(
            t.on_peer_digest(peer, b, a, trigger_at, &rw, false),
            DigestAction::TriggerFullResendAndRequest
        );
        assert_eq!(t.mismatch_resends(), 1);

        // Cooldown suppresses both another confirmed mismatch and incoming ResyncRequest.
        assert!(!t.on_resync_request(trigger_at + RESEND_COOLDOWN_MS - 1, &rw, false));
        assert_eq!(
            t.on_peer_digest(peer, b, a, trigger_at + 1_000, &rw, false),
            DigestAction::SendHello
        );
        assert_eq!(
            t.on_peer_digest(peer, b, a, trigger_at + 1_000 + OUT_OF_SYNC_CONFIRM_MS, &rw, false),
            DigestAction::None
        );

        // After cooldown expires, ResyncRequest is answered.
        assert!(t.on_resync_request(trigger_at + RESEND_COOLDOWN_MS, &rw, false));
        assert_eq!(t.mismatch_resends(), 2);
    }

    #[test]
    fn equal_digest_and_neighbor_down_clear_suspicion() {
        let mut t = OutOfSyncTracker::new(0);
        let peer = [9u8; 32];
        let rw = SyncMode::ReadWrite;

        assert_eq!(
            t.on_peer_digest(peer, [1; 32], [2; 32], 5_000, &rw, false),
            DigestAction::SendHello
        );
        // Equal digest clears suspicion.
        assert_eq!(
            t.on_peer_digest(peer, [2; 32], [2; 32], 8_000, &rw, false),
            DigestAction::None
        );
        // Next mismatch starts fresh with SendHello even past old confirm time.
        assert_eq!(
            t.on_peer_digest(peer, [1; 32], [2; 32], 25_000, &rw, false),
            DigestAction::SendHello
        );
        // NeighborDown also clears suspicion.
        t.on_neighbor_down(peer);
        assert_eq!(
            t.on_peer_digest(peer, [1; 32], [2; 32], 40_000, &rw, false),
            DigestAction::SendHello
        );
    }

    #[test]
    fn sink_and_scoped_policies() {
        let mut t = OutOfSyncTracker::new(0);
        let peer = [3u8; 32];
        let sink = SyncMode::sink();
        let scoped = SyncMode::scoped(["in/"], ["out/"]);

        // Scoped ignores digests and resync requests.
        assert_eq!(
            t.on_peer_digest(peer, [1; 32], [2; 32], 1_000, &scoped, false),
            DigestAction::None
        );
        assert!(!t.on_resync_request(2_000, &scoped, false));
        assert_eq!(t.request_manual_resync(3_000, &scoped), ManualResyncAction::HelloOnly);

        // Sink sends Hello on first mismatch, SendResyncRequest on confirm, never answers ResyncRequest.
        assert_eq!(
            t.on_peer_digest(peer, [1; 32], [2; 32], 10_000, &sink, false),
            DigestAction::SendHello
        );
        assert_eq!(
            t.on_peer_digest(peer, [1; 32], [2; 32], 10_000 + OUT_OF_SYNC_CONFIRM_MS, &sink, false),
            DigestAction::SendResyncRequest
        );
        assert!(!t.on_resync_request(100_000, &sink, false));
        assert_eq!(t.request_manual_resync(100_000, &sink), ManualResyncAction::HelloAndRequest);
        assert_eq!(
            t.request_manual_resync(100_000, &SyncMode::ReadWrite),
            ManualResyncAction::HelloRequestAndResend
        );
    }
}
