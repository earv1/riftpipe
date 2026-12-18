//! On-demand board-server wake request authentication and replay protection.
//!
//! Devices authenticate `POST /wake` either with an Ed25519 signature ([`WakeAuth::Device`])
//! or a board-capability BLAKE3 keyed MAC ([`WakeAuth::Link`]) derived from
//! [`BoardSecret::wake_key`].

use std::collections::{HashMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::security::crypto::BoardSecret;
use crate::security::identity::{verify, DeviceId, DeviceKey};

/// Maximum allowed clock skew between client `ts` and server wall-clock time (seconds).
pub const WAKE_MAX_SKEW_SECS: u64 = 60;
/// Replay-cache retention window (seconds): covers the full `[-60, +60]` skew window.
pub const WAKE_REPLAY_TTL_SECS: u64 = 120;
/// Maximum number of `(topic, nonce)` entries kept in [`WakeReplayCache`].
pub const WAKE_REPLAY_CAP: usize = 4096;

/// Reason a client is waking the board server.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum WakeReason {
    Edit = 0,
    Catchup = 1,
    Invite = 2,
}

impl WakeReason {
    /// Canonical wire discriminant used in [`wake_signing_bytes`].
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Canonical lowercase JSON string representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Edit => "edit",
            Self::Catchup => "catchup",
            Self::Invite => "invite",
        }
    }

    /// Parse a wire reason string (`"edit"`, `"catchup"`, or `"invite"`).
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "edit" => Some(Self::Edit),
            "catchup" => Some(Self::Catchup),
            "invite" => Some(Self::Invite),
            _ => None,
        }
    }
}

/// Cryptographic proof attached to a `POST /wake` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WakeAuth {
    Device { device_id: DeviceId, sig: Vec<u8> },
    Link { mac: [u8; 32] },
}

/// Canonical domain-separated bytes signed or MAC'd by a wake requester.
///
/// Binds `topic`, `server_endpoint_id` (preventing hint-relay attacks), `ts`, `nonce`,
/// `peer_addr_bytes` (preventing dial redirection), and `reason`.
pub fn wake_signing_bytes(
    topic: &[u8; 32],
    server_endpoint_id: &[u8; 32],
    ts: u64,
    nonce: &[u8; 16],
    peer_addr_bytes: &[u8],
    reason: WakeReason,
) -> Vec<u8> {
    postcard::to_allocvec(&(
        "riftpipe-wake-v1",
        topic,
        server_endpoint_id,
        ts,
        nonce,
        peer_addr_bytes,
        reason.as_u8(),
    ))
    .expect("encode")
}

/// Sign a wake request using an enrolled device's Ed25519 key.
pub fn sign_wake_device(
    key: &DeviceKey,
    topic: &[u8; 32],
    server_endpoint_id: &[u8; 32],
    ts: u64,
    nonce: [u8; 16],
    peer_addr_bytes: &[u8],
    reason: WakeReason,
) -> WakeAuth {
    let msg = wake_signing_bytes(topic, server_endpoint_id, ts, &nonce, peer_addr_bytes, reason);
    WakeAuth::Device { device_id: key.id(), sig: key.sign(&msg).to_vec() }
}

/// Verify a [`WakeAuth::Device`] signature; returns the verified [`DeviceId`] on success.
pub fn verify_wake_device(
    auth: &WakeAuth,
    topic: &[u8; 32],
    server_endpoint_id: &[u8; 32],
    ts: u64,
    nonce: &[u8; 16],
    peer_addr_bytes: &[u8],
    reason: WakeReason,
) -> Option<DeviceId> {
    let WakeAuth::Device { device_id, sig } = auth else {
        return None;
    };
    let msg = wake_signing_bytes(topic, server_endpoint_id, ts, nonce, peer_addr_bytes, reason);
    verify(device_id, &msg, sig).then_some(*device_id)
}

/// Compute a [`WakeAuth::Link`] keyed MAC using [`BoardSecret::wake_key`].
pub fn mac_wake_link(
    board: &BoardSecret,
    topic: &[u8; 32],
    server_endpoint_id: &[u8; 32],
    ts: u64,
    nonce: &[u8; 16],
    peer_addr_bytes: &[u8],
    reason: WakeReason,
) -> WakeAuth {
    let msg = wake_signing_bytes(topic, server_endpoint_id, ts, nonce, peer_addr_bytes, reason);
    let mac = *blake3::keyed_hash(&board.wake_key(), &msg).as_bytes();
    WakeAuth::Link { mac }
}

/// Verify a [`WakeAuth::Link`] MAC in constant time using `blake3::Hash::eq`.
#[allow(clippy::too_many_arguments)]
pub fn verify_wake_link(
    board: &BoardSecret,
    auth: &WakeAuth,
    topic: &[u8; 32],
    server_endpoint_id: &[u8; 32],
    ts: u64,
    nonce: &[u8; 16],
    peer_addr_bytes: &[u8],
    reason: WakeReason,
) -> bool {
    let WakeAuth::Link { mac } = auth else {
        return false;
    };
    let msg = wake_signing_bytes(topic, server_endpoint_id, ts, nonce, peer_addr_bytes, reason);
    let expected = blake3::keyed_hash(&board.wake_key(), &msg);
    expected == blake3::Hash::from(*mac)
}

/// Return `true` when `ts` is within `±WAKE_MAX_SKEW_SECS` of `now_secs`.
pub fn within_clock_skew(now_secs: u64, ts: u64) -> bool {
    now_secs.abs_diff(ts) <= WAKE_MAX_SKEW_SECS
}

type WakeReplayKey = ([u8; 32], [u8; 16]);

/// Bounded in-memory replay cache keyed by `(topic, nonce)` failing closed at [`WAKE_REPLAY_CAP`].
#[derive(Default, Debug)]
pub struct WakeReplayCache {
    seen: HashMap<WakeReplayKey, u64>,
    order: VecDeque<(WakeReplayKey, u64)>,
}

impl WakeReplayCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.seen.len()
    }

    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    /// Return `true` when `(topic, nonce)` was recorded within [`WAKE_REPLAY_TTL_SECS`].
    /// Checked before verifying a signature/MAC so replays are rejected without crypto work.
    pub fn contains(&self, topic: [u8; 32], nonce: [u8; 16], now_secs: u64) -> bool {
        self.seen
            .get(&(topic, nonce))
            .is_some_and(|&inserted_at| now_secs.saturating_sub(inserted_at) <= WAKE_REPLAY_TTL_SECS)
    }

    /// Record `(topic, nonce)` after cryptographic verification succeeds. Returns `false` if
    /// already seen within [`WAKE_REPLAY_TTL_SECS`] or if [`WAKE_REPLAY_CAP`] unexpired entries
    /// are held (fails closed without evicting unexpired entries).
    pub fn insert(&mut self, topic: [u8; 32], nonce: [u8; 16], now_secs: u64) -> bool {
        while let Some(&(old_key, inserted_at)) = self.order.front() {
            if now_secs.saturating_sub(inserted_at) > WAKE_REPLAY_TTL_SECS {
                self.order.pop_front();
                if self.seen.get(&old_key) == Some(&inserted_at) {
                    self.seen.remove(&old_key);
                }
            } else {
                break;
            }
        }
        let key = (topic, nonce);
        if self.seen.contains_key(&key) {
            return false;
        }
        if self.seen.len() >= WAKE_REPLAY_CAP {
            return false;
        }
        self.seen.insert(key, now_secs);
        self.order.push_back((key, now_secs));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reason_roundtrip() {
        for (reason, text, code) in [
            (WakeReason::Edit, "edit", 0),
            (WakeReason::Catchup, "catchup", 1),
            (WakeReason::Invite, "invite", 2),
        ] {
            assert_eq!(reason.as_str(), text);
            assert_eq!(reason.as_u8(), code);
            assert_eq!(WakeReason::parse(text), Some(reason));
        }
        assert_eq!(WakeReason::parse("unknown"), None);
    }

    #[test]
    fn device_sign_verify_and_tamper_checks() {
        let key = DeviceKey::from_seed(&[1u8; 32]);
        let topic = [2u8; 32];
        let ep = [3u8; 32];
        let ts = 1_766_000_000;
        let nonce = [4u8; 16];
        let addr = b"endpoint-addr-bytes";

        let auth = sign_wake_device(&key, &topic, &ep, ts, nonce, addr, WakeReason::Edit);
        assert_eq!(
            verify_wake_device(&auth, &topic, &ep, ts, &nonce, addr, WakeReason::Edit),
            Some(key.id())
        );

        // Tampering any bound field fails verification.
        assert_eq!(verify_wake_device(&auth, &[9u8; 32], &ep, ts, &nonce, addr, WakeReason::Edit), None);
        assert_eq!(verify_wake_device(&auth, &topic, &[9u8; 32], ts, &nonce, addr, WakeReason::Edit), None);
        assert_eq!(verify_wake_device(&auth, &topic, &ep, ts + 1, &nonce, addr, WakeReason::Edit), None);
        assert_eq!(verify_wake_device(&auth, &topic, &ep, ts, &[9u8; 16], addr, WakeReason::Edit), None);
        assert_eq!(verify_wake_device(&auth, &topic, &ep, ts, &nonce, b"other-addr", WakeReason::Edit), None);
        assert_eq!(verify_wake_device(&auth, &topic, &ep, ts, &nonce, addr, WakeReason::Catchup), None);

        // Cross-variant auth fails.
        let link_auth = mac_wake_link(&BoardSecret::Legacy([5u8; 32]), &topic, &ep, ts, &nonce, addr, WakeReason::Invite);
        assert_eq!(verify_wake_device(&link_auth, &topic, &ep, ts, &nonce, addr, WakeReason::Invite), None);
    }

    #[test]
    fn link_mac_verify_and_v1_v2_separation() {
        let raw = [0x42u8; 32];
        let v1 = BoardSecret::Legacy(raw);
        let v2 = BoardSecret::CreatorBound { nonce: raw, creator: [0x11; 32] };
        let ep = [0x77; 32];
        let ts = 1_766_000_123;
        let nonce = [0x88; 16];
        let addr = b"addr";

        let mac_v1 = mac_wake_link(&v1, &v1.topic(), &ep, ts, &nonce, addr, WakeReason::Invite);
        assert!(verify_wake_link(&v1, &mac_v1, &v1.topic(), &ep, ts, &nonce, addr, WakeReason::Invite));
        assert!(!verify_wake_link(&v2, &mac_v1, &v1.topic(), &ep, ts, &nonce, addr, WakeReason::Invite));
        assert!(!verify_wake_link(&v1, &mac_v1, &v1.topic(), &[0x99; 32], ts, &nonce, addr, WakeReason::Invite));
        assert!(!verify_wake_link(&v1, &mac_v1, &v1.topic(), &ep, ts, &nonce, b"tampered", WakeReason::Invite));
        assert!(!verify_wake_link(&v1, &mac_v1, &v1.topic(), &ep, ts, &nonce, addr, WakeReason::Edit));

        let mac_v2 = mac_wake_link(&v2, &v2.topic(), &ep, ts, &nonce, addr, WakeReason::Catchup);
        assert!(verify_wake_link(&v2, &mac_v2, &v2.topic(), &ep, ts, &nonce, addr, WakeReason::Catchup));
        assert!(!verify_wake_link(&v1, &mac_v2, &v2.topic(), &ep, ts, &nonce, addr, WakeReason::Catchup));
    }

    #[test]
    fn clock_skew_enforces_60s_bounds() {
        let now = 1_766_000_000;
        assert!(within_clock_skew(now, now));
        assert!(within_clock_skew(now, now - 60));
        assert!(within_clock_skew(now, now + 60));
        assert!(!within_clock_skew(now, now - 61));
        assert!(!within_clock_skew(now, now + 61));
    }

    #[test]
    fn replay_cache_splits_contains_insert_and_fails_closed_at_cap() {
        let mut cache = WakeReplayCache::new();
        let topic = [0xaa; 32];
        let nonce = [0xbb; 16];

        assert!(!cache.contains(topic, nonce, 1000));
        assert!(cache.insert(topic, nonce, 1000));
        assert!(cache.contains(topic, nonce, 1000));
        assert!(!cache.insert(topic, nonce, 1000));
        assert!(cache.contains(topic, nonce, 1000 + WAKE_REPLAY_TTL_SECS));
        assert!(!cache.insert(topic, nonce, 1000 + WAKE_REPLAY_TTL_SECS));
        assert!(!cache.contains(topic, nonce, 1000 + WAKE_REPLAY_TTL_SECS + 1));
        assert!(cache.insert(topic, nonce, 1000 + WAKE_REPLAY_TTL_SECS + 1));

        // Different topic with same nonce is distinct.
        assert!(!cache.contains([0xcc; 32], nonce, 1200));
        assert!(cache.insert([0xcc; 32], nonce, 1200));

        // Fill up to WAKE_REPLAY_CAP and verify failing closed without evicting unexpired entries.
        let mut capped = WakeReplayCache::new();
        for i in 0..WAKE_REPLAY_CAP {
            let mut n = [0u8; 16];
            n[..8].copy_from_slice(&(i as u64).to_le_bytes());
            assert!(capped.insert(topic, n, 2000));
        }
        assert_eq!(capped.len(), WAKE_REPLAY_CAP);

        let extra_nonce = [0xff; 16];
        assert!(!capped.contains(topic, extra_nonce, 2000));
        assert!(!capped.insert(topic, extra_nonce, 2000));
        assert_eq!(capped.len(), WAKE_REPLAY_CAP);

        // Oldest unexpired entry (i == 0) was NOT evicted.
        let first_nonce = [0u8; 16];
        assert!(capped.contains(topic, first_nonce, 2000));
        assert!(!capped.insert(topic, first_nonce, 2000));
        assert_eq!(capped.len(), WAKE_REPLAY_CAP);

        // Once the TTL expires, expired entries drain and new inserts succeed again.
        assert!(capped.insert(topic, extra_nonce, 2000 + WAKE_REPLAY_TTL_SECS + 1));
        assert_eq!(capped.len(), 1);
    }
}
