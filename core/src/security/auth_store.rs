//! Pure authenticated persistence codec for a board's auth state (`auth.state`):
//! the trust log entries and the ACCEPTED epoch announces, never a raw epoch key
//! (an announce carries the key only wrapped to each recipient; a device re-opens
//! its own wraps with its `.device` seed on restore).
//!
//! Wire/storage format: `postcard(Body) ‖ 32-byte keyed-BLAKE3 tag`, where the MAC
//! key is `blake3::derive_key("riftpipe auth-state mac v1", &key.seed())`.
//! Also provides content-addressed dedup/union helpers shared by native and browser
//! persistence shells.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::security::epoch::EpochAnnounce;
use crate::security::identity::{DeviceKey, TrustEntry};

pub const AUTH_FILE: &str = "auth.state";
pub const FORMAT: u32 = 1;
const MAC_CONTEXT: &str = "riftpipe auth-state mac v1";
const MAC_LEN: usize = 32;

#[derive(Serialize, Deserialize)]
struct Body {
    format: u32,
    board: [u8; 32],
    device: [u8; 32],
    trust: Vec<TrustEntry>,
    epochs: Vec<EpochAnnounce>,
}

/// What a restricted peer persists for one board.
#[derive(Clone, Debug, Default)]
pub struct AuthState {
    pub trust: Vec<TrustEntry>,
    pub epochs: Vec<EpochAnnounce>,
}

/// Outcome of loading persisted auth state from storage.
#[derive(Debug)]
pub enum Loaded {
    Absent,
    Found(AuthState),
    Corrupt(String),
}

/// Content-addressed dedup id for a trust entry — shared across native `auth.state`,
/// `AuthSession::trust_seen`, and browser `localStorage` union persistence.
pub fn trust_id(e: &TrustEntry) -> [u8; 32] {
    *blake3::hash(&postcard::to_allocvec(e).unwrap_or_default()).as_bytes()
}

/// Content-addressed dedup id for an epoch announce.
pub fn announce_id(a: &EpochAnnounce) -> [u8; 32] {
    *blake3::hash(&a.sig).as_bytes()
}

/// `stored` plus every item of `ours` not already in it (by `id`) — the
/// persisted sets are content-addressed, so a union never loses anything.
pub fn union_by<T: Clone>(mut stored: Vec<T>, ours: &[T], id: impl Fn(&T) -> [u8; 32]) -> Vec<T> {
    let have: HashSet<[u8; 32]> = stored.iter().map(&id).collect();
    stored.extend(ours.iter().filter(|e| !have.contains(&id(e))).cloned());
    stored
}

/// Union `stored` with `trust` and `epochs` by content address.
pub fn merge_auth_state(
    stored: AuthState,
    trust: &[TrustEntry],
    epochs: &[EpochAnnounce],
) -> AuthState {
    AuthState {
        trust: union_by(stored.trust, trust, trust_id),
        epochs: union_by(stored.epochs, epochs, announce_id),
    }
}

fn mac_key(key: &DeviceKey) -> [u8; 32] {
    blake3::derive_key(MAC_CONTEXT, &key.seed())
}

/// Serialize `s` bound to `(board, key)` with a trailing 32-byte keyed-BLAKE3 MAC.
pub fn encode(board: &[u8; 32], key: &DeviceKey, s: &AuthState) -> Vec<u8> {
    let body = Body {
        format: FORMAT,
        board: *board,
        device: key.id(),
        trust: s.trust.clone(),
        epochs: s.epochs.clone(),
    };
    let mut out = postcard::to_allocvec(&body).expect("encode");
    let tag = blake3::keyed_hash(&mac_key(key), &out);
    out.extend_from_slice(tag.as_bytes());
    out
}

/// Verify MAC and decode `bytes` for `(board, key)`. Any tamper, truncation,
/// unsupported format, foreign board, or foreign device rejects the whole payload.
pub fn decode(bytes: &[u8], board: &[u8; 32], key: &DeviceKey) -> Result<AuthState, String> {
    if bytes.len() < MAC_LEN {
        return Err("truncated".to_string());
    }
    let (body, tag) = bytes.split_at(bytes.len() - MAC_LEN);
    let tag: [u8; MAC_LEN] = tag.try_into().expect("exact length");
    if blake3::keyed_hash(&mac_key(key), body) != tag {
        return Err(
            "integrity check failed (corrupt, edited, or written for a different .device)"
                .to_string(),
        );
    }
    let b: Body = postcard::from_bytes(body).map_err(|e| format!("undecodable: {e}"))?;
    if b.format != FORMAT {
        return Err(format!("unsupported format {}", b.format));
    }
    if b.board != *board {
        return Err("written for another board".to_string());
    }
    if b.device != key.id() {
        return Err("written for another device".to_string());
    }
    Ok(AuthState { trust: b.trust, epochs: b.epochs })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::identity::Role;

    #[test]
    fn encode_decode_roundtrip() {
        let board = [0xaa; 32];
        let f = DeviceKey::from_seed(&[1; 32]);
        let state = AuthState {
            trust: vec![f.genesis(), f.grant([2; 32], Role::Member, [1; 16])],
            epochs: vec![EpochAnnounce::create(&f, 1, [7; 8], vec![])],
        };
        let bytes = encode(&board, &f, &state);
        let decoded = decode(&bytes, &board, &f).expect("valid auth state decodes");
        assert_eq!(
            decoded.trust.iter().map(trust_id).collect::<Vec<_>>(),
            state.trust.iter().map(trust_id).collect::<Vec<_>>()
        );
        assert_eq!(
            decoded.epochs.iter().map(announce_id).collect::<Vec<_>>(),
            state.epochs.iter().map(announce_id).collect::<Vec<_>>()
        );
    }

    #[test]
    fn merge_auth_state_unions_without_duplicates() {
        let f = DeviceKey::from_seed(&[1; 32]);
        let g = f.genesis();
        let grant = f.grant([2; 32], Role::Member, [1; 16]);
        let revoke = f.revoke([2; 32], [3; 16]);
        let a1 = EpochAnnounce::create(&f, 1, [1; 8], vec![]);
        let a2 = EpochAnnounce::create(&f, 2, [2; 8], vec![]);

        let first = merge_auth_state(AuthState::default(), &[g.clone(), grant.clone()], std::slice::from_ref(&a1));
        let merged = merge_auth_state(first, &[g.clone(), revoke.clone()], &[a1.clone(), a2.clone()]);

        assert_eq!(
            merged.trust.iter().map(trust_id).collect::<Vec<_>>(),
            vec![trust_id(&g), trust_id(&grant), trust_id(&revoke)]
        );
        assert_eq!(
            merged.epochs.iter().map(announce_id).collect::<Vec<_>>(),
            vec![announce_id(&a1), announce_id(&a2)]
        );
    }

    #[test]
    fn tampered_truncated_and_garbage_inputs_are_rejected() {
        let board = [0xaa; 32];
        let f = DeviceKey::from_seed(&[1; 32]);
        let state = AuthState { trust: vec![f.genesis()], epochs: vec![] };
        let good = encode(&board, &f, &state);

        let mut flipped_body = good.clone();
        flipped_body[3] ^= 0x01;
        assert!(decode(&flipped_body, &board, &f).unwrap_err().contains("integrity"));

        let mut flipped_tag = good.clone();
        let last = flipped_tag.len() - 1;
        flipped_tag[last] ^= 0x01;
        assert!(decode(&flipped_tag, &board, &f).unwrap_err().contains("integrity"));

        assert_eq!(decode(&good[..10], &board, &f).unwrap_err(), "truncated");
        assert_eq!(decode(b"", &board, &f).unwrap_err(), "truncated");
        assert_eq!(decode(b"garbage", &board, &f).unwrap_err(), "truncated");
    }

    #[test]
    fn foreign_device_board_and_format_are_rejected() {
        let board = [0xaa; 32];
        let f = DeviceKey::from_seed(&[1; 32]);
        let state = AuthState { trust: vec![f.genesis()], epochs: vec![] };
        let good = encode(&board, &f, &state);

        let other_device = DeviceKey::from_seed(&[9; 32]);
        assert!(decode(&good, &board, &other_device).unwrap_err().contains("integrity"));

        let other_board = [0xbb; 32];
        assert!(decode(&good, &other_board, &f).unwrap_err().contains("another board"));

        // Valid MAC over an unsupported format version must still be rejected.
        let bad_body = Body {
            format: FORMAT + 1,
            board,
            device: f.id(),
            trust: vec![],
            epochs: vec![],
        };
        let mut bad = postcard::to_allocvec(&bad_body).unwrap();
        let tag = blake3::keyed_hash(&mac_key(&f), &bad);
        bad.extend_from_slice(tag.as_bytes());
        assert!(decode(&bad, &board, &f).unwrap_err().contains("unsupported format"));
    }
}
