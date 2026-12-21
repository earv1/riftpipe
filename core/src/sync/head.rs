//! Fixed-size (161-byte) two-layer public head object for skipping unneeded server wakes.
//!
//! Devices fetch `{head_base_url}/{head_id_hex}` directly from public-read object storage
//! before calling `POST /wake`:
//! - Layer 1 ([`HeadOuter`]): sealed under a [`BoardSecret`]-derived key so any board holder
//!   (including `Admit::Pending` joiners) can inspect `auth_digest` and `epoch_id`.
//! - Layer 2 ([`StatePayload`]): sealed inside `state_box` under a [`BoardSecret`]-derived key
//!   for non-Restricted boards or the current [`EpochKey`] for `AccessMode::Restricted` boards,
//!   so revoked devices cannot read `updated_ms` or offline-guess `state_digest`.

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{Key, KeyInit, XChaCha20Poly1305, XNonce};

use crate::security::crypto::BoardSecret;
use crate::security::epoch::{AccessMode, EpochBook, EpochId};
use crate::security::identity::TrustLog;
use crate::security::keywrap::EpochKey;
use crate::sync::HeadStateInput;

/// Wire version of the public head object.
pub const HEAD_VERSION: u8 = 1;
/// Exact stored wire size of a sealed head object (`24 + 121 + 16 = 161` bytes).
pub const HEAD_BLOB_LEN: usize = 161;
/// Exact size of the inner AEAD box (`24 + 40 + 16 = 80` bytes).
pub const STATE_BOX_LEN: usize = 80;
/// Exact plaintext size of [`HeadOuter`] (`1 + 32 + 8 + 80 = 121` bytes).
pub const HEAD_OUTER_LEN: usize = 121;

const NONCE_LEN: usize = 24;
const STATE_PAYLOAD_LEN: usize = 40;

const HEAD_ID_CONTEXT: &str = "riftpipe head object name v1";
const HEAD_AUTH_DIGEST_KEY_CONTEXT: &str = "riftpipe head auth digest key v1";
const HEAD_OUTER_AEAD_CONTEXT: &str = "riftpipe head aead v1";
const HEAD_STATE_DIGEST_KEY_CONTEXT: &str = "riftpipe head state digest key v1";
const HEAD_STATE_AEAD_CONTEXT: &str = "riftpipe head state aead v1";
const HEAD_EPOCH_STATE_DIGEST_KEY_CONTEXT: &str = "riftpipe head epoch state digest v1";
const HEAD_EPOCH_STATE_AEAD_CONTEXT: &str = "riftpipe head epoch state aead v1";

/// Decoded outer layer of a public head object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadOuter {
    pub version: u8,
    pub auth_digest: [u8; 32],
    pub epoch_id: EpochId,
    pub state_box: [u8; STATE_BOX_LEN],
}

/// Decoded inner state payload of a public head object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatePayload {
    pub state_digest: [u8; 32],
    pub updated_ms: u64,
}

/// Public object identifier derived from [`BoardSecret::head_key`].
pub fn head_id(board: &BoardSecret) -> [u8; 32] {
    blake3::derive_key(HEAD_ID_CONTEXT, &board.head_key())
}

/// 64-character lowercase hex representation of [`head_id`].
pub fn head_id_hex(board: &BoardSecret) -> String {
    data_encoding::HEXLOWER.encode(&head_id(board))
}

fn head_auth_mac_key(board: &BoardSecret) -> [u8; 32] {
    blake3::derive_key(HEAD_AUTH_DIGEST_KEY_CONTEXT, &board.head_key())
}

fn head_outer_aead_key(board: &BoardSecret) -> [u8; 32] {
    blake3::derive_key(HEAD_OUTER_AEAD_CONTEXT, &board.head_key())
}

fn open_state_mac_key(board: &BoardSecret) -> [u8; 32] {
    blake3::derive_key(HEAD_STATE_DIGEST_KEY_CONTEXT, &board.head_key())
}

fn open_state_aead_key(board: &BoardSecret) -> [u8; 32] {
    blake3::derive_key(HEAD_STATE_AEAD_CONTEXT, &board.head_key())
}

fn epoch_state_mac_key(epoch_key: &EpochKey) -> [u8; 32] {
    blake3::derive_key(HEAD_EPOCH_STATE_DIGEST_KEY_CONTEXT, epoch_key)
}

fn epoch_state_aead_key(epoch_key: &EpochKey) -> [u8; 32] {
    blake3::derive_key(HEAD_EPOCH_STATE_AEAD_CONTEXT, epoch_key)
}

fn inner_aad(hid: &[u8; 32], epoch_id: &EpochId, auth_digest: &[u8; 32]) -> [u8; 72] {
    let mut aad = [0u8; 72];
    aad[..32].copy_from_slice(hid);
    aad[32..40].copy_from_slice(epoch_id);
    aad[40..72].copy_from_slice(auth_digest);
    aad
}

/// Compute the BoardSecret-keyed digest over applied [`TrustLog`] entries and accepted
/// [`EpochBook`] announces.
pub fn auth_digest(board: &BoardSecret, trust: &TrustLog, epochs: &EpochBook) -> [u8; 32] {
    let trust_ids = trust.applied_entry_ids();
    let announce_ids = epochs.accepted_announce_ids();
    let bytes = postcard::to_allocvec(&("riftpipe-head-auth-v1", &trust_ids, &announce_ids))
        .expect("encode head auth input");
    *blake3::keyed_hash(&head_auth_mac_key(board), &bytes).as_bytes()
}

/// Compute the state digest over `auth_digest` and the canonical [`HeadStateInput`].
///
/// For `AccessMode::Restricted`, keyed by the held [`EpochKey`]; returns `[0u8; 32]` when
/// `mode.seals_content()` and `epoch_key` is `None`.
pub fn state_digest(
    board: &BoardSecret,
    mode: AccessMode,
    epoch_key: Option<&EpochKey>,
    auth_digest: &[u8; 32],
    input: &HeadStateInput,
) -> [u8; 32] {
    let mac_key = if mode.seals_content() {
        let Some(ek) = epoch_key else {
            return [0u8; 32];
        };
        epoch_state_mac_key(ek)
    } else {
        open_state_mac_key(board)
    };
    let bytes = postcard::to_allocvec(&("riftpipe-head-state-v1", auth_digest, input))
        .expect("encode head state input");
    *blake3::keyed_hash(&mac_key, &bytes).as_bytes()
}

/// Compute a canonical digest over live replicated tree state (excluding tombstones)
/// for peer-to-peer out-of-sync detection (`SyncMsg::StateDigest`).
///
/// Tombstones are intentionally omitted: if peer A holds a tombstone for a path peer B
/// never held, their live digests match (zero false-positive resends). If peer B still
/// holds that path live while peer A deleted it, their live digests differ until B
/// applies the `Delete`.
pub fn sync_state_digest(input: &HeadStateInput) -> [u8; 32] {
    let bytes = postcard::to_allocvec(&(
        "riftpipe-sync-digest-v1",
        &input.docs,
        &input.wals,
        &input.lww,
        &input.records,
        &input.images,
    ))
    .expect("encode sync state digest input");
    *blake3::hash(&bytes).as_bytes()
}

/// Seal a 161-byte two-layer public head blob.
///
/// When `mode.seals_content()` and `epoch` is `None`, `epoch_id` is `[0u8; 8]` and the inner
/// `state_box` is sealed under a fresh random throwaway key so only `auth_digest` is usable.
pub fn seal_head(
    board: &BoardSecret,
    mode: AccessMode,
    epoch: Option<(EpochId, &EpochKey)>,
    auth_digest: [u8; 32],
    state_digest: [u8; 32],
    updated_ms: u64,
) -> [u8; HEAD_BLOB_LEN] {
    let hid = head_id(board);
    let (epoch_id, state_key) = if !mode.seals_content() {
        ([0u8; 8], open_state_aead_key(board))
    } else if let Some((eid, ek)) = epoch {
        (eid, epoch_state_aead_key(ek))
    } else {
        let mut throwaway = [0u8; 32];
        getrandom::getrandom(&mut throwaway).expect("OS RNG unavailable");
        ([0u8; 8], throwaway)
    };

    let mut state_pt = [0u8; STATE_PAYLOAD_LEN];
    state_pt[..32].copy_from_slice(&state_digest);
    state_pt[32..40].copy_from_slice(&updated_ms.to_be_bytes());

    let mut inner_nonce = [0u8; NONCE_LEN];
    getrandom::getrandom(&mut inner_nonce).expect("OS RNG unavailable");
    let inner_aad_bytes = inner_aad(&hid, &epoch_id, &auth_digest);
    let inner_ct = XChaCha20Poly1305::new(&Key::from(state_key))
        .encrypt(&XNonce::from(inner_nonce), Payload { msg: &state_pt, aad: &inner_aad_bytes })
        .expect("head inner AEAD seal");
    debug_assert_eq!(NONCE_LEN + inner_ct.len(), STATE_BOX_LEN);

    let mut state_box = [0u8; STATE_BOX_LEN];
    state_box[..NONCE_LEN].copy_from_slice(&inner_nonce);
    state_box[NONCE_LEN..].copy_from_slice(&inner_ct);

    let mut outer_pt = [0u8; HEAD_OUTER_LEN];
    outer_pt[0] = HEAD_VERSION;
    outer_pt[1..33].copy_from_slice(&auth_digest);
    outer_pt[33..41].copy_from_slice(&epoch_id);
    outer_pt[41..121].copy_from_slice(&state_box);

    let mut outer_nonce = [0u8; NONCE_LEN];
    getrandom::getrandom(&mut outer_nonce).expect("OS RNG unavailable");
    let outer_ct = XChaCha20Poly1305::new(&Key::from(head_outer_aead_key(board)))
        .encrypt(&XNonce::from(outer_nonce), Payload { msg: &outer_pt, aad: &hid })
        .expect("head outer AEAD seal");
    debug_assert_eq!(NONCE_LEN + outer_ct.len(), HEAD_BLOB_LEN);

    let mut out = [0u8; HEAD_BLOB_LEN];
    out[..NONCE_LEN].copy_from_slice(&outer_nonce);
    out[NONCE_LEN..].copy_from_slice(&outer_ct);
    out
}

/// Open and validate the outer layer of a 161-byte public head blob.
pub fn open_head_outer(board: &BoardSecret, blob: &[u8]) -> Option<HeadOuter> {
    if blob.len() != HEAD_BLOB_LEN {
        return None;
    }
    let hid = head_id(board);
    let (nonce_bytes, ct) = blob.split_at(NONCE_LEN);
    let nonce = XNonce::try_from(nonce_bytes).ok()?;
    let pt = XChaCha20Poly1305::new(&Key::from(head_outer_aead_key(board)))
        .decrypt(&nonce, Payload { msg: ct, aad: &hid })
        .ok()?;
    if pt.len() != HEAD_OUTER_LEN || pt[0] != HEAD_VERSION {
        return None;
    }
    let mut auth_digest = [0u8; 32];
    auth_digest.copy_from_slice(&pt[1..33]);
    let mut epoch_id = [0u8; 8];
    epoch_id.copy_from_slice(&pt[33..41]);
    let mut state_box = [0u8; STATE_BOX_LEN];
    state_box.copy_from_slice(&pt[41..121]);
    Some(HeadOuter { version: pt[0], auth_digest, epoch_id, state_box })
}

/// Open the inner [`StatePayload`] from a validated [`HeadOuter`].
///
/// For `AccessMode::Restricted`, requires `outer.epoch_id` to match `epochs.latest_held()`
/// and be present in `epochs.epoch_key(outer.epoch_id)`. For non-Restricted modes, requires
/// `outer.epoch_id == [0u8; 8]`.
pub fn open_head_state(
    board: &BoardSecret,
    mode: AccessMode,
    outer: &HeadOuter,
    epochs: &EpochBook,
) -> Option<StatePayload> {
    if outer.version != HEAD_VERSION {
        return None;
    }
    let state_key = if !mode.seals_content() {
        if outer.epoch_id != [0u8; 8] {
            return None;
        }
        open_state_aead_key(board)
    } else {
        let (_, latest_eid) = epochs.latest_held()?;
        if outer.epoch_id != latest_eid {
            return None;
        }
        let ek = epochs.epoch_key(outer.epoch_id)?;
        epoch_state_aead_key(ek)
    };

    let (nonce_bytes, ct) = outer.state_box.split_at(NONCE_LEN);
    let nonce = XNonce::try_from(nonce_bytes).ok()?;
    let aad = inner_aad(&head_id(board), &outer.epoch_id, &outer.auth_digest);
    let pt = XChaCha20Poly1305::new(&Key::from(state_key))
        .decrypt(&nonce, Payload { msg: ct, aad: &aad })
        .ok()?;
    if pt.len() != STATE_PAYLOAD_LEN {
        return None;
    }
    let mut state_digest = [0u8; 32];
    state_digest.copy_from_slice(&pt[..32]);
    let updated_ms = u64::from_be_bytes(pt[32..40].try_into().ok()?);
    Some(StatePayload { state_digest, updated_ms })
}
/// Result of fetching and comparing the public head object against local board state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeadCheck {
    /// Server head matches local auth and state digests (carries server's `updated_ms`).
    UpToDate { updated_ms: u64 },
    /// Server head differs from local state (or 404 / unreadable inner box) — wake is needed.
    NeedsWake,
    /// `Admit::Pending` joiner whose `auth_digest` matches the server's — no new grant/epoch.
    PendingNoChange,
    /// Head object could not be checked (no `head_base_url`, network/5xx error, or bad outer blob).
    Unavailable,
}

/// Build the public head object URL `{head_base_url}/{head_id_hex}` (stripping trailing slashes).
pub fn head_object_url(head_base_url: &str, board: &BoardSecret) -> String {
    format!("{}/{}", head_base_url.trim_end_matches('/'), head_id_hex(board))
}

/// Evaluate a fetched public head blob against local board state (`docs/server.md` §2).
///
/// - Invalid length or outer AEAD failure returns [`HeadCheck::Unavailable`].
/// - For `is_pending == true` (`Admit::Pending` joiners or revoked devices), compares only the
///   outer `auth_digest` (requiring an established local `TrustLog` founder so first-open joiners
///   always wake to pull `TrustLog` and deposit their `JoinRequest`).
/// - For admitted / open peers, compares both `auth_digest` and the inner `state_digest`
///   (decrypted under `epochs.latest_held()` on `Restricted` or `BoardSecret` on Open).
pub fn evaluate_head_blob(
    blob: &[u8],
    board: &BoardSecret,
    mode: AccessMode,
    trust: &TrustLog,
    epochs: &EpochBook,
    state_input: &HeadStateInput,
    is_pending: bool,
) -> HeadCheck {
    let Some(outer) = open_head_outer(board, blob) else {
        return HeadCheck::Unavailable;
    };
    let local_auth = auth_digest(board, trust, epochs);
    if is_pending {
        return if trust.founder().is_some() && outer.auth_digest == local_auth {
            HeadCheck::PendingNoChange
        } else {
            HeadCheck::NeedsWake
        };
    }
    if outer.auth_digest != local_auth {
        return HeadCheck::NeedsWake;
    }
    let Some(payload) = open_head_state(board, mode, &outer, epochs) else {
        return HeadCheck::NeedsWake;
    };
    let epoch_key = if mode.seals_content() {
        epochs.latest_held().and_then(|(_, eid)| epochs.epoch_key(eid))
    } else {
        None
    };
    let local_state = state_digest(board, mode, epoch_key, &local_auth, state_input);
    if payload.state_digest == local_state {
        HeadCheck::UpToDate { updated_ms: payload.updated_ms }
    } else {
        HeadCheck::NeedsWake
    }
}
/// Pre-computed, `Send + Sync + Clone` snapshot of local board state for async head-check
/// evaluation (avoids borrowing or cloning `Syncer`/`TrustLog`/`EpochBook` across `.await`).
#[derive(Clone, Debug)]
pub struct HeadCheckSnapshot {
    pub board: BoardSecret,
    pub mode: AccessMode,
    pub has_founder: bool,
    pub local_auth: [u8; 32],
    pub local_state: [u8; 32],
    pub latest_epoch: Option<(EpochId, EpochKey)>,
    pub is_pending: bool,
}

impl HeadCheckSnapshot {
    pub fn capture(
        board: BoardSecret,
        mode: AccessMode,
        trust: &TrustLog,
        epochs: Option<&EpochBook>,
        state_input: &HeadStateInput,
        is_pending: bool,
    ) -> Self {
        let trust_ids = trust.applied_entry_ids();
        let announce_ids = epochs.map(EpochBook::accepted_announce_ids).unwrap_or_default();
        let bytes = postcard::to_allocvec(&("riftpipe-head-auth-v1", &trust_ids, &announce_ids))
            .expect("encode head auth input");
        let local_auth = *blake3::keyed_hash(&head_auth_mac_key(&board), &bytes).as_bytes();
        let latest_epoch = epochs.and_then(|book| {
            let (_, eid) = book.latest_held()?;
            let ek = book.epoch_key(eid)?;
            Some((eid, *ek))
        });
        let epoch_key = if mode.seals_content() {
            latest_epoch.as_ref().map(|(_, ek)| ek)
        } else {
            None
        };
        let local_state = state_digest(&board, mode, epoch_key, &local_auth, state_input);
        Self {
            board,
            mode,
            has_founder: trust.founder().is_some(),
            local_auth,
            local_state,
            latest_epoch,
            is_pending,
        }
    }

    pub fn evaluate(&self, blob: &[u8]) -> HeadCheck {
        let Some(outer) = open_head_outer(&self.board, blob) else {
            return HeadCheck::Unavailable;
        };
        if self.is_pending {
            return if self.has_founder && outer.auth_digest == self.local_auth {
                HeadCheck::PendingNoChange
            } else {
                HeadCheck::NeedsWake
            };
        }
        if outer.auth_digest != self.local_auth {
            return HeadCheck::NeedsWake;
        }
        let state_key = if !self.mode.seals_content() {
            if outer.epoch_id != [0u8; 8] {
                return HeadCheck::NeedsWake;
            }
            open_state_aead_key(&self.board)
        } else {
            let Some((latest_eid, ref ek)) = self.latest_epoch else {
                return HeadCheck::NeedsWake;
            };
            if outer.epoch_id != latest_eid {
                return HeadCheck::NeedsWake;
            }
            epoch_state_aead_key(ek)
        };
        let (nonce_bytes, ct) = outer.state_box.split_at(NONCE_LEN);
        let Ok(nonce) = XNonce::try_from(nonce_bytes) else {
            return HeadCheck::NeedsWake;
        };
        let aad = inner_aad(&head_id(&self.board), &outer.epoch_id, &outer.auth_digest);
        let Ok(pt) = XChaCha20Poly1305::new(&Key::from(state_key))
            .decrypt(&nonce, Payload { msg: ct, aad: &aad })
        else {
            return HeadCheck::NeedsWake;
        };
        if pt.len() != STATE_PAYLOAD_LEN {
            return HeadCheck::NeedsWake;
        }
        let mut sd = [0u8; 32];
        sd.copy_from_slice(&pt[..32]);
        let Ok(ms_bytes) = pt[32..40].try_into() else {
            return HeadCheck::NeedsWake;
        };
        let updated_ms = u64::from_be_bytes(ms_bytes);
        if sd == self.local_state {
            HeadCheck::UpToDate { updated_ms }
        } else {
            HeadCheck::NeedsWake
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::identity::{BoardBinding, DeviceKey, Role};
    use crate::security::onboard::JoinRequest;
    use crate::sync::Syncer;

    fn board_v2(creator: [u8; 32]) -> BoardSecret {
        BoardSecret::CreatorBound { nonce: [0x42; 32], creator }
    }

    fn setup_restricted_with_two_members() -> (
        BoardSecret,
        DeviceKey,
        DeviceKey,
        TrustLog,
        EpochBook,
        EpochBook,
    ) {
        let admin = DeviceKey::from_seed(&[1; 32]);
        let member = DeviceKey::from_seed(&[2; 32]);
        let board = board_v2(admin.id());
        let mut trust = TrustLog::new();
        trust.set_board(BoardBinding::from_secret(&board));
        assert!(trust.apply(admin.bound_genesis(&board.topic(), None)));
        assert!(trust.apply(admin.grant(member.id(), Role::Member, [1; 16])));
        assert!(trust.apply(admin.set_access(AccessMode::Restricted, 1, [2; 16])));

        let mut admin_eb = EpochBook::new(&admin);
        assert!(admin_eb.learn_request(&JoinRequest::create(&member, "member")));
        assert_eq!(admin_eb.maintain(&admin, &trust).rotated, Some((1, 2)));

        let mut member_eb = EpochBook::new(&member);
        for a in admin_eb.announces() {
            member_eb.ingest(a.clone(), &trust);
        }
        assert!(member_eb.holds_latest());
        (board, admin, member, trust, admin_eb, member_eb)
    }

    #[test]
    fn head_blob_is_161_bytes_and_round_trips_open_and_restricted() {
        let admin = DeviceKey::from_seed(&[9; 32]);
        let open_board = BoardSecret::Legacy([0x11; 32]);
        let mut open_trust = TrustLog::new();
        open_trust.set_board(BoardBinding::from_secret(&open_board));
        assert!(open_trust.apply(admin.genesis()));
        let open_eb = EpochBook::new(&admin);

        let syncer = Syncer::new("a");
        let ad = auth_digest(&open_board, &open_trust, &open_eb);
        let sd = state_digest(&open_board, AccessMode::LinkEditor, None, &ad, &syncer.head_state_input());
        let open_blob = seal_head(&open_board, AccessMode::LinkEditor, None, ad, sd, 123_456);
        assert_eq!(open_blob.len(), HEAD_BLOB_LEN);
        let open_outer = open_head_outer(&open_board, &open_blob).expect("open outer");
        assert_eq!(open_outer.version, HEAD_VERSION);
        assert_eq!(open_outer.auth_digest, ad);
        assert_eq!(open_outer.epoch_id, [0u8; 8]);
        let open_state =
            open_head_state(&open_board, AccessMode::LinkEditor, &open_outer, &open_eb).expect("open state");
        assert_eq!(open_state.state_digest, sd);
        assert_eq!(open_state.updated_ms, 123_456);

        let (r_board, _, _, r_trust, r_admin_eb, r_member_eb) = setup_restricted_with_two_members();
        let (_, eid) = r_admin_eb.latest_held().expect("latest_held");
        let ek = r_admin_eb.epoch_key(eid).expect("epoch_key");
        let r_ad = auth_digest(&r_board, &r_trust, &r_admin_eb);
        let r_sd = state_digest(&r_board, AccessMode::Restricted, Some(ek), &r_ad, &syncer.head_state_input());
        let r_blob = seal_head(&r_board, AccessMode::Restricted, Some((eid, ek)), r_ad, r_sd, 999_001);
        assert_eq!(r_blob.len(), HEAD_BLOB_LEN);
        let r_outer = open_head_outer(&r_board, &r_blob).expect("restricted outer");
        assert_eq!(r_outer.epoch_id, eid);
        let r_state = open_head_state(&r_board, AccessMode::Restricted, &r_outer, &r_member_eb)
            .expect("member opens restricted state");
        assert_eq!(r_state.state_digest, r_sd);
        assert_eq!(r_state.updated_ms, 999_001);
    }

    #[test]
    fn cross_board_and_cross_epoch_aad_splice_rejected() {
        let (board_a, admin, _, trust_a, admin_eb, _) = setup_restricted_with_two_members();
        let board_b = board_v2(DeviceKey::from_seed(&[3; 32]).id());

        let (_, eid) = admin_eb.latest_held().unwrap();
        let ek = admin_eb.epoch_key(eid).unwrap();
        let ad = auth_digest(&board_a, &trust_a, &admin_eb);
        let sd = state_digest(&board_a, AccessMode::Restricted, Some(ek), &ad, &Syncer::new("a").head_state_input());
        let blob = seal_head(&board_a, AccessMode::Restricted, Some((eid, ek)), ad, sd, 42);

        // Wrong board cannot open outer layer (key + head_id AAD mismatch).
        assert!(open_head_outer(&board_b, &blob).is_none());

        // Tampering outer auth_digest breaks inner state_box AAD check even with valid epoch key.
        let mut outer = open_head_outer(&board_a, &blob).unwrap();
        outer.auth_digest[0] ^= 0xff;
        assert!(open_head_state(&board_a, AccessMode::Restricted, &outer, &admin_eb).is_none());

        // Non-Restricted expects epoch_id == [0; 8].
        let mut non_zero_outer = open_head_outer(&board_a, &blob).unwrap();
        assert!(open_head_state(&board_a, AccessMode::LinkEditor, &non_zero_outer, &admin_eb).is_none());

        // Restricted with no held epoch seals with throwaway key; outer opens, inner does not.
        let empty_eb = EpochBook::new(&admin);
        let throwaway_blob = seal_head(&board_a, AccessMode::Restricted, None, ad, [0; 32], 55);
        let throwaway_outer = open_head_outer(&board_a, &throwaway_blob).expect("outer readable");
        assert_eq!(throwaway_outer.epoch_id, [0u8; 8]);
        assert!(open_head_state(&board_a, AccessMode::Restricted, &throwaway_outer, &empty_eb).is_none());

        // Epoch mismatch against latest_held is rejected.
        non_zero_outer.epoch_id[0] ^= 0x01;
        assert!(open_head_state(&board_a, AccessMode::Restricted, &non_zero_outer, &admin_eb).is_none());
    }

    #[test]
    fn post_revocation_restricted_state_box_unopenable_while_outer_readable() {
        let (board, admin, member, mut trust, mut admin_eb, member_eb) = setup_restricted_with_two_members();

        // Admin revokes member and rotates epoch.
        assert!(trust.apply(admin.revoke(member.id(), [9; 16])));
        assert!(admin_eb.maintain(&admin, &trust).rotated.is_some());
        let (_, new_eid) = admin_eb.latest_held().unwrap();
        let new_ek = admin_eb.epoch_key(new_eid).unwrap();

        let ad = auth_digest(&board, &trust, &admin_eb);
        let sd = state_digest(
            &board,
            AccessMode::Restricted,
            Some(new_ek),
            &ad,
            &Syncer::new("a").head_state_input(),
        );
        let blob = seal_head(&board, AccessMode::Restricted, Some((new_eid, new_ek)), ad, sd, 777);

        // Revoked member still holds BoardSecret so HeadOuter opens (auth_digest + new epoch_id)...
        let outer = open_head_outer(&board, &blob).expect("outer still readable");
        assert_eq!(outer.auth_digest, ad);
        assert_eq!(outer.epoch_id, new_eid);

        // ...but cannot decrypt state_box because it was not wrapped into new_eid.
        assert!(open_head_state(&board, AccessMode::Restricted, &outer, &member_eb).is_none());
        // Admin still opens it cleanly.
        let opened = open_head_state(&board, AccessMode::Restricted, &outer, &admin_eb).expect("admin opens");
        assert_eq!(opened.state_digest, sd);
        assert_eq!(opened.updated_ms, 777);
    }

    #[test]
    fn state_digest_is_deterministic_across_two_converged_syncers() {
        let board = BoardSecret::Legacy([0x55; 32]);
        let admin = DeviceKey::from_seed(&[4; 32]);
        let mut trust = TrustLog::new();
        trust.set_board(BoardBinding::from_secret(&board));
        assert!(trust.apply(admin.genesis()));
        let epochs = EpochBook::new(&admin);

        let mut s1 = Syncer::new("peer-a");
        let mut s2 = Syncer::new("peer-b");

        let m_doc_a = s1.local_text("note.md", "hello world\n").unwrap();
        s2.receive(m_doc_a);
        let m_doc_b = s2.local_text("alpha.md", "second file\n").unwrap();
        s1.receive(m_doc_b);

        let m_tomb = s1.local_text("gone.md", "temp\n").unwrap();
        s2.receive(m_tomb);
        let m_del = s1.local_delete("gone.md").unwrap();
        s2.receive(m_del);

        let m_lww = s1.local_lww("data.bin", vec![1, 2, 3, 4], 200);
        s2.receive(m_lww);

        let m_rec = s1.local_lww("row.toml", b"k = \"v\"\n".to_vec(), 210);
        s2.receive(m_rec);

        let m_wal = s1.local_wal("events.wal", &["{\"x\":1}"]).unwrap();
        s2.receive(m_wal);
        let ad = auth_digest(&board, &trust, &epochs);
        let sd1 = state_digest(&board, AccessMode::LinkEditor, None, &ad, &s1.head_state_input());
        let sd2 = state_digest(&board, AccessMode::LinkEditor, None, &ad, &s2.head_state_input());
        assert_eq!(sd1, sd2);

        // Restoring a third Syncer from all_durable + materialize_files produces identical state_digest.
        let mut s3 = Syncer::new("peer-c");
        let files: std::collections::HashMap<String, Vec<u8>> = s1.materialize_files().into_iter().collect();
        for rec in s1.all_durable() {
            if matches!(
                rec.kind,
                crate::sync::DurableKind::Text { .. } | crate::sync::DurableKind::TextReborn { .. }
            ) {
                s3.import_committed_text(&rec).unwrap();
            } else {
                let f = files.get(&rec.path).map(|v| v.as_slice());
                s3.restore(rec, f, 300);
            }
        }
        if let Some(wal_bytes) = files.get("events.wal") {
            s3.wal_observe("events.wal", &String::from_utf8_lossy(wal_bytes));
        }
        let sd3 = state_digest(&board, AccessMode::LinkEditor, None, &ad, &s3.head_state_input());
        assert_eq!(sd1, sd3);
    }

    #[test]
    fn sync_digest_ignores_tombstones_for_never_held_paths() {
        let mut a = Syncer::new("peer-a");
        let mut b = Syncer::new("peer-b");

        let m = a.local_text("shared.md", "same\n").unwrap();
        b.receive(m);
        assert_eq!(a.sync_digest(), b.sync_digest());

        // Peer A creates and deletes a file that Peer B never held.
        let _ = a.local_text("ephemeral.md", "gone\n");
        let _ = a.local_delete("ephemeral.md").unwrap();
        assert_eq!(
            a.sync_digest(),
            b.sync_digest(),
            "tombstone for never-held path must not cause digest mismatch"
        );
    }

    #[test]
    fn sync_digest_detects_live_vs_deleted_path() {
        let mut a = Syncer::new("peer-a");
        let mut b = Syncer::new("peer-b");

        let m = a.local_text("note.md", "hello\n").unwrap();
        b.receive(m);
        assert_eq!(a.sync_digest(), b.sync_digest());

        // Peer A deletes the file while Peer B still holds it live.
        let del = a.local_delete("note.md").unwrap();
        assert_ne!(
            a.sync_digest(),
            b.sync_digest(),
            "live vs deleted path must produce distinct sync digests"
        );

        // Once Peer B applies the Delete, digests match again.
        b.receive(del);
        assert_eq!(a.sync_digest(), b.sync_digest());
    }

    #[test]
    fn sync_digest_detects_text_reborn_epoch_difference() {
        let mut a = Syncer::new("peer-a");
        let mut b = Syncer::new("peer-b");

        // Both start with identical epoch-0 doc.
        let m = a.local_text("note.md", "same content\n").unwrap();
        b.receive(m);
        assert_eq!(a.sync_digest(), b.sync_digest());

        // Peer A deletes and recreates note.md with the exact same text (new origin/rebirth).
        let _del = a.local_delete("note.md").unwrap();
        let _reborn = a.local_text("note.md", "same content\n").unwrap();
        assert_ne!(
            a.sync_digest(),
            b.sync_digest(),
            "reborn text doc with identical content must differ in sync_digest"
        );
    }

    #[test]
    fn sync_digest_detects_text_wal_lww_record_image_divergence() {
        let mut a = Syncer::new("peer-a");
        let mut b = Syncer::new("peer-b");
        assert_eq!(a.sync_digest(), b.sync_digest());

        // Text
        let m = a.local_text("a.md", "v1\n").unwrap();
        assert_ne!(a.sync_digest(), b.sync_digest());
        b.receive(m);
        assert_eq!(a.sync_digest(), b.sync_digest());

        // WAL
        let m = a.local_wal("log.wal", &["{\"ev\":1}"]).unwrap();
        assert_ne!(a.sync_digest(), b.sync_digest());
        b.receive(m);
        assert_eq!(a.sync_digest(), b.sync_digest());

        // LWW
        let m = a.local_lww("blob.bin", vec![1, 2, 3], 100);
        assert_ne!(a.sync_digest(), b.sync_digest());
        b.receive(m);
        assert_eq!(a.sync_digest(), b.sync_digest());

        // Record
        let m = a.local_lww("row.toml", b"title = \"hi\"\n".to_vec(), 110);
        assert_ne!(a.sync_digest(), b.sync_digest());
        b.receive(m);
        assert_eq!(a.sync_digest(), b.sync_digest());

        // Image (valid 1x1 PNG via TileImage)
        let mut png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png, 1, 1);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&[255, 0, 0, 255]).unwrap();
        }
        let outcome = a.local_image_outcome("pic.png", &png);
        assert!(!outcome.undecodable && !outcome.msgs.is_empty());
        assert_ne!(a.sync_digest(), b.sync_digest());
        for msg in outcome.msgs {
            b.receive(msg);
        }
        assert_eq!(a.sync_digest(), b.sync_digest());
    }
    #[test]
    fn evaluate_head_blob_matches_open_restricted_and_pending() {
        let (board, _admin, _member, trust, admin_eb, member_eb) = setup_restricted_with_two_members();
        let mut s = Syncer::new("peer");
        let _ = s.local_text("note.md", "hello\n").unwrap();
        let input = s.head_state_input();
        let ad = auth_digest(&board, &trust, &admin_eb);
        let (_, eid) = admin_eb.latest_held().unwrap();
        let ek = admin_eb.epoch_key(eid).unwrap();
        let sd = state_digest(&board, AccessMode::Restricted, Some(ek), &ad, &input);
        let blob = seal_head(&board, AccessMode::Restricted, Some((eid, ek)), ad, sd, 12_345);

        // Admitted member matches both auth and state digests -> UpToDate.
        assert_eq!(
            evaluate_head_blob(&blob, &board, AccessMode::Restricted, &trust, &member_eb, &input, false),
            HeadCheck::UpToDate { updated_ms: 12_345 }
        );

        // Divergent local edit -> NeedsWake.
        let _ = s.local_text("note.md", "hello edited\n").unwrap();
        assert_eq!(
            evaluate_head_blob(
                &blob,
                &board,
                AccessMode::Restricted,
                &trust,
                &member_eb,
                &s.head_state_input(),
                false,
            ),
            HeadCheck::NeedsWake
        );

        // Pending joiner who already synced TrustLog sees matching auth_digest -> PendingNoChange.
        let outsider = DeviceKey::from_seed(&[99; 32]);
        let mut outsider_eb = EpochBook::new(&outsider);
        for a in admin_eb.announces() {
            outsider_eb.ingest(a.clone(), &trust);
        }
        assert_eq!(
            evaluate_head_blob(&blob, &board, AccessMode::Restricted, &trust, &outsider_eb, &input, true),
            HeadCheck::PendingNoChange
        );

        // Fresh pending joiner with empty TrustLog -> NeedsWake.
        let empty_trust = TrustLog::new();
        assert_eq!(
            evaluate_head_blob(
                &blob,
                &board,
                AccessMode::Restricted,
                &empty_trust,
                &EpochBook::new(&outsider),
                &input,
                true,
            ),
            HeadCheck::NeedsWake
        );

        // Corrupt blob -> Unavailable.
        let mut bad = blob;
        bad[0] ^= 0xff;
        assert_eq!(
            evaluate_head_blob(&bad, &board, AccessMode::Restricted, &trust, &member_eb, &input, false),
            HeadCheck::Unavailable
        );
    }
}
