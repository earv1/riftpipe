//! Mesh crypto — the "first cut" of the capability model in `SECURITY.md`:
//! a board is identified by a random **secret**, and everything is derived from
//! it so possession of the secret (which rides the share link's URL fragment)
//! is what grants access.
//!
//!   * **Topic = `H(secret)`** ([`topic_from_secret`]) — the gossip rendezvous
//!     id is a one-way function of the secret, so a stranger (or a DHT) that
//!     only learns a host's public key cannot derive the topic. (Contrast the
//!     old scheme, where the topic *was* the host's public EndpointId.)
//!   * **Sealed frames** ([`MeshCipher`]) — every gossip frame is AEAD-sealed
//!     with a key derived from the same secret, so the relay and any non-holder
//!     see only ciphertext and cannot inject accepted messages.
//!
//! Domain-separated derivations (`blake3::derive_key` with distinct contexts)
//! keep the topic id and the AEAD key independent — neither reveals the other,
//! and neither reveals the secret.
//!
//! Deliberately NOT here yet (see `SECURITY.md` follow-ons): per-message
//! **signatures** (one shared symmetric key means any *holder* can still forge
//! authorship — sealing stops outsiders, not insiders) and a **read/write
//! split**. This layer closes the outsider threats; signing closes the rest.
//!
//! [`MeshCipher::from_epoch`] is the inner content cipher for restricted boards
//! (see `core::epoch`): a second AEAD seal, under the current epoch key, inside
//! the outer board-secret seal above.
//!
//! Shared by native (`sync::mesh`) and browser (`web::gossip`) so both derive
//! the identical topic + key from a link and interoperate.

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{Key, KeyInit, XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};

/// Length of a board secret, in bytes.
pub const SECRET_LEN: usize = 32;
/// XChaCha20-Poly1305 nonce length. Big enough (192 bits) that a random nonce
/// per message never realistically collides — essential for a mesh where every
/// peer encrypts under the same key with no shared counter.
const NONCE_LEN: usize = 24;

/// blake3 domain-separation contexts. Changing either string changes the
/// derived value, so they double as a crypto-scheme version tag.
const TOPIC_CONTEXT: &str = "riftpipe board topic v1";
const TOPIC_V2_CONTEXT: &str = "riftpipe board topic v2";
const EPOCH_CONTENT_CONTEXT: &str = "riftpipe epoch content v1";
const AEAD_CONTEXT: &str = "riftpipe mesh aead v1";
const AEAD_V2_CONTEXT: &str = "riftpipe mesh aead v2";
const CREATOR_BASE_CONTEXT: &str = "riftpipe creator secret v1";
const RENDEZVOUS_KEY_V1_CONTEXT: &str = "riftpipe board rendezvous key v1";
const RENDEZVOUS_KEY_V2_CONTEXT: &str = "riftpipe board rendezvous key v2";
const RENDEZVOUS_AEAD_CONTEXT: &str = "riftpipe board rendezvous aead v1";
const RENDEZVOUS_AEAD_V2_CONTEXT: &str = "riftpipe board rendezvous aead v2";
const WAKE_KEY_V1_CONTEXT: &str = "riftpipe board wake key v1";
const WAKE_KEY_V2_CONTEXT: &str = "riftpipe board wake key v2";
const HEAD_KEY_V1_CONTEXT: &str = "riftpipe board head key v1";
const HEAD_KEY_V2_CONTEXT: &str = "riftpipe board head key v2";
const BLOB_OPEN_V1_CONTEXT: &str = "riftpipe-blob-open-v1";
const BLOB_OPEN_V2_CONTEXT: &str = "riftpipe-blob-open-v2";
/// Context for sealing this device's secret files at rest under its master key
/// (`riftpipe::security::secrets`), so the master key never doubles as any mesh key.
pub const LOCAL_SECRETS_CONTEXT: &str = "riftpipe local secrets v1";

/// A fresh random board secret. The caller persists it (a host, so the topic is
/// stable across restarts) or reads it from a share link (a joiner).
pub fn generate_secret() -> [u8; SECRET_LEN] {
    let mut s = [0u8; SECRET_LEN];
    getrandom::getrandom(&mut s).expect("OS RNG unavailable");
    s
}

/// The gossip topic id for a board — `blake3::derive_key(TOPIC_CONTEXT, secret)`.
/// Underivable without the secret, so the discovery layer stays blind.
pub fn topic_from_secret(secret: &[u8; SECRET_LEN]) -> [u8; 32] {
    blake3::derive_key(TOPIC_CONTEXT, secret)
}
/// Capability secret for a board: legacy v1 random secret or v2 creator-bound secret.
/// Never exposes the underlying bytes directly so callers cannot downgrade v2 to v1.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoardSecret {
    Legacy([u8; SECRET_LEN]),
    CreatorBound { nonce: [u8; SECRET_LEN], creator: [u8; 32] },
}

impl BoardSecret {
    /// Mint a fresh creator-bound board secret tied to `creator`'s DeviceId bytes.
    pub fn generate_bound(creator: [u8; 32]) -> Self {
        Self::CreatorBound { nonce: generate_secret(), creator }
    }

    /// Creator's DeviceId bytes when this is a creator-bound board; `None` for legacy boards.
    pub fn creator(&self) -> Option<[u8; 32]> {
        match self {
            Self::Legacy(_) => None,
            Self::CreatorBound { creator, .. } => Some(*creator),
        }
    }

    fn creator_base(nonce: &[u8; 32], creator: &[u8; 32]) -> [u8; 32] {
        let mut buf = [0u8; 64];
        buf[..32].copy_from_slice(nonce);
        buf[32..].copy_from_slice(creator);
        blake3::derive_key(CREATOR_BASE_CONTEXT, &buf)
    }

    /// Gossip topic id for this board.
    pub fn topic(&self) -> [u8; 32] {
        match self {
            Self::Legacy(s) => topic_from_secret(s),
            Self::CreatorBound { nonce, creator } => {
                blake3::derive_key(TOPIC_V2_CONTEXT, &Self::creator_base(nonce, creator))
            }
        }
    }

    /// AEAD cipher for sealing and opening mesh gossip frames.
    pub fn mesh_cipher(&self) -> MeshCipher {
        match self {
            Self::Legacy(s) => MeshCipher::from_secret(s),
            Self::CreatorBound { nonce, creator } => {
                MeshCipher::from_key(blake3::derive_key(AEAD_V2_CONTEXT, &Self::creator_base(nonce, creator)))
            }
        }
    }

    /// Seed for the board's rendezvous pkarr/DHT signing key.
    pub fn rendezvous_signing_seed(&self) -> [u8; 32] {
        match self {
            Self::Legacy(s) => blake3::derive_key(RENDEZVOUS_KEY_V1_CONTEXT, s),
            Self::CreatorBound { nonce, creator } => {
                blake3::derive_key(RENDEZVOUS_KEY_V2_CONTEXT, &Self::creator_base(nonce, creator))
            }
        }
    }

    /// AEAD cipher for sealing and opening rendezvous DNS-TXT / DHT records.
    pub fn rendezvous_cipher(&self) -> MeshCipher {
        match self {
            Self::Legacy(s) => MeshCipher::from_rendezvous(s),
            Self::CreatorBound { nonce, creator } => MeshCipher::from_key(blake3::derive_key(
                RENDEZVOUS_AEAD_V2_CONTEXT,
                &Self::creator_base(nonce, creator),
            )),
        }
    }

    /// Domain-separated wake key for board-server push notifications.
    pub fn wake_key(&self) -> [u8; 32] {
        match self {
            Self::Legacy(s) => blake3::derive_key(WAKE_KEY_V1_CONTEXT, s),
            Self::CreatorBound { nonce, creator } => {
                blake3::derive_key(WAKE_KEY_V2_CONTEXT, &Self::creator_base(nonce, creator))
            }
        }
    }

    /// Domain-separated head key for board-server stored heads.
    pub fn head_key(&self) -> [u8; 32] {
        match self {
            Self::Legacy(s) => blake3::derive_key(HEAD_KEY_V1_CONTEXT, s),
            Self::CreatorBound { nonce, creator } => {
                blake3::derive_key(HEAD_KEY_V2_CONTEXT, &Self::creator_base(nonce, creator))
            }
        }
    }
    /// Domain-separated stream key for Open-mode `BLOB_ALPN` transfers.
    pub fn blob_open_stream_key(&self) -> [u8; 32] {
        match self {
            Self::Legacy(s) => blake3::derive_key(BLOB_OPEN_V1_CONTEXT, s),
            Self::CreatorBound { nonce, creator } => blake3::derive_key(
                BLOB_OPEN_V2_CONTEXT,
                &Self::creator_base(nonce, creator),
            ),
        }
    }
}


/// AEAD-seals mesh frames under a key derived from the board secret. Cheaply
/// constructed per session; holds only the cipher (the key material is consumed
/// into it).
pub struct MeshCipher {
    cipher: XChaCha20Poly1305,
}

impl MeshCipher {
    fn from_key(key: [u8; 32]) -> Self {
        MeshCipher { cipher: XChaCha20Poly1305::new(&Key::from(key)) }
    }

    /// Derive the sealing key from `secret` and build the cipher.
    pub fn from_secret(secret: &[u8; SECRET_LEN]) -> Self {
        Self::from_key(blake3::derive_key(AEAD_CONTEXT, secret))
    }

    /// Content cipher for one epoch key (restricted boards): a domain-separated KDF of
    /// the epoch key, so the same 32 bytes used as a board secret and as an epoch key
    /// never yield the same AEAD key.
    pub fn from_epoch(epoch_key: &[u8; 32]) -> Self {
        let key = blake3::derive_key(EPOCH_CONTENT_CONTEXT, epoch_key);
        let cipher = XChaCha20Poly1305::new(&Key::from(key));
        MeshCipher { cipher }
    }

    /// Content cipher for the board rendezvous record (`core::rendezvous`): a
    /// domain-separated KDF of the board secret, independent of the topic and
    /// the mesh-frame AEAD key derived from the same secret.
    pub fn from_rendezvous(secret: &[u8; SECRET_LEN]) -> Self {
        let key = blake3::derive_key(RENDEZVOUS_AEAD_CONTEXT, secret);
        let cipher = XChaCha20Poly1305::new(&Key::from(key));
        MeshCipher { cipher }
    }

    /// Cipher for secrets sealed at rest on this device: a domain-separated KDF of
    /// the device master key held in the OS key store.
    pub fn from_local_key(key: &[u8; SECRET_LEN]) -> Self {
        let key = blake3::derive_key(LOCAL_SECRETS_CONTEXT, key);
        let cipher = XChaCha20Poly1305::new(&Key::from(key));
        MeshCipher { cipher }
    }

    /// Seal `plaintext` into a self-contained frame `nonce(24) ‖ ciphertext‖tag`
    /// with a fresh random nonce. The nonce travels in the clear (it must — the
    /// receiver needs it); confidentiality rests on the key, integrity on the tag.
    pub fn seal(&self, plaintext: &[u8]) -> Vec<u8> {
        self.seal_aad(plaintext, &[])
    }

    /// `seal` with associated data bound into the tag (not encrypted, not transmitted).
    pub fn seal_aad(&self, plaintext: &[u8], aad: &[u8]) -> Vec<u8> {
        let mut nonce = [0u8; NONCE_LEN];
        getrandom::getrandom(&mut nonce).expect("OS RNG unavailable");
        // AEAD encryption fails only on absurd (multi-GiB) inputs; a mesh frame
        // is at most a few KiB, so this cannot fail in practice.
        let ct = self
            .cipher
            .encrypt(&XNonce::from(nonce), Payload { msg: plaintext, aad })
            .expect("AEAD seal");
        let mut out = Vec::with_capacity(NONCE_LEN + ct.len());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);
        out
    }

    /// Open a frame produced by [`seal`](Self::seal). `None` if it's too short,
    /// sealed under a different secret, or tampered with — the caller drops such
    /// frames (an outsider's traffic, or corruption), exactly like an
    /// undecodable message.
    pub fn open(&self, framed: &[u8]) -> Option<Vec<u8>> {
        self.open_aad(framed, &[])
    }

    /// Inverse of `seal_aad`; `None` if the aad, key, or bytes don't match.
    pub fn open_aad(&self, framed: &[u8], aad: &[u8]) -> Option<Vec<u8>> {
        if framed.len() < NONCE_LEN {
            return None;
        }
        let (nonce, ct) = framed.split_at(NONCE_LEN);
        let nonce = XNonce::try_from(nonce).ok()?;
        self.cipher.decrypt(&nonce, Payload { msg: ct, aad }).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topic_is_deterministic_and_secret_dependent() {
        let s1 = [7u8; SECRET_LEN];
        let s2 = [8u8; SECRET_LEN];
        assert_eq!(topic_from_secret(&s1), topic_from_secret(&s1), "deterministic");
        assert_ne!(topic_from_secret(&s1), topic_from_secret(&s2), "secret-dependent");
        // The topic must not equal the secret (it's a one-way derivation).
        assert_ne!(topic_from_secret(&s1), s1);
    }

    #[test]
    fn topic_and_aead_key_are_independent() {
        // Same secret, different domain-separation contexts -> unrelated outputs.
        let s = [3u8; SECRET_LEN];
        let topic = topic_from_secret(&s);
        let aead = blake3::derive_key(AEAD_CONTEXT, &s);
        assert_ne!(topic, aead, "domain separation: topic id != aead key");
    }

    #[test]
    fn seal_open_roundtrips() {
        let cipher = MeshCipher::from_secret(&[42u8; SECRET_LEN]);
        for msg in [&b""[..], b"hi", &[0u8; 4000][..]] {
            let sealed = cipher.seal(msg);
            assert!(sealed.len() > msg.len(), "envelope adds nonce + tag");
            assert_eq!(cipher.open(&sealed).as_deref(), Some(msg));
        }
    }

    #[test]
    fn fresh_nonce_per_seal() {
        // Two seals of identical plaintext differ (random nonce) yet both open.
        let cipher = MeshCipher::from_secret(&[1u8; SECRET_LEN]);
        let (a, b) = (cipher.seal(b"same"), cipher.seal(b"same"));
        assert_ne!(a, b, "nonce reuse would make identical plaintexts identical");
        assert_eq!(cipher.open(&a).as_deref(), Some(&b"same"[..]));
        assert_eq!(cipher.open(&b).as_deref(), Some(&b"same"[..]));
    }

    #[test]
    fn wrong_secret_cannot_open() {
        let sealed = MeshCipher::from_secret(&[1u8; SECRET_LEN]).seal(b"secret board data");
        let outsider = MeshCipher::from_secret(&[2u8; SECRET_LEN]);
        assert!(outsider.open(&sealed).is_none(), "a different secret must not decrypt");
    }

    #[test]
    fn tampering_is_rejected() {
        let cipher = MeshCipher::from_secret(&[9u8; SECRET_LEN]);
        let mut sealed = cipher.seal(b"authentic");
        let last = sealed.len() - 1;
        sealed[last] ^= 0x01; // flip a ciphertext/tag bit
        assert!(cipher.open(&sealed).is_none(), "the auth tag must catch tampering");
        assert!(cipher.open(&sealed[..NONCE_LEN]).is_none(), "truncation is rejected");
        assert!(cipher.open(b"short").is_none(), "under-length frame is rejected");
    }

    #[test]
    fn seal_is_seal_aad_with_empty_aad() {
        let cipher = MeshCipher::from_secret(&[5u8; SECRET_LEN]);
        let x = b"cross-path equivalence";
        assert_eq!(cipher.open_aad(&cipher.seal(x), b"").as_deref(), Some(&x[..]));
        assert_eq!(cipher.open(&cipher.seal_aad(x, b"")).as_deref(), Some(&x[..]));
    }

    #[test]
    fn aad_mismatch_is_rejected() {
        let cipher = MeshCipher::from_secret(&[6u8; SECRET_LEN]);
        let sealed = cipher.seal_aad(b"content", b"a");
        assert!(cipher.open_aad(&sealed, b"b").is_none(), "aad is bound into the tag");
    }

    #[test]
    fn epoch_cipher_is_domain_separated_from_board_cipher() {
        let k = [4u8; 32];
        let sealed = MeshCipher::from_epoch(&k).seal(b"x");
        assert!(
            MeshCipher::from_secret(&k).open(&sealed).is_none(),
            "epoch content key and board secret key must differ even for the same bytes"
        );
    }

    #[test]
    fn local_key_cipher_roundtrips_and_another_key_cannot_open() {
        let key = [11u8; SECRET_LEN];
        let sealed = MeshCipher::from_local_key(&key).seal(b"host file");
        assert_eq!(MeshCipher::from_local_key(&key).open(&sealed).as_deref(), Some(&b"host file"[..]));
        assert!(
            MeshCipher::from_local_key(&[12u8; SECRET_LEN]).open(&sealed).is_none(),
            "another master key must not open it"
        );
        assert!(
            MeshCipher::from_secret(&key).open(&sealed).is_none(),
            "the local-secrets key is domain-separated from the mesh key"
        );
    }

    #[test]
    fn board_secret_legacy_matches_v1_functions() {
        let s = [7u8; SECRET_LEN];
        let b = BoardSecret::Legacy(s);
        assert_eq!(b.creator(), None);
        assert_eq!(b.topic(), topic_from_secret(&s));
        let frame = b.mesh_cipher().seal(b"mesh");
        assert_eq!(MeshCipher::from_secret(&s).open(&frame).as_deref(), Some(&b"mesh"[..]));
        assert_eq!(b.rendezvous_signing_seed(), blake3::derive_key(RENDEZVOUS_KEY_V1_CONTEXT, &s));
        let rec = b.rendezvous_cipher().seal_aad(b"rec", b"aad");
        assert_eq!(MeshCipher::from_rendezvous(&s).open_aad(&rec, b"aad").as_deref(), Some(&b"rec"[..]));
        assert_eq!(b.wake_key(), blake3::derive_key(WAKE_KEY_V1_CONTEXT, &s));
        assert_eq!(b.head_key(), blake3::derive_key(HEAD_KEY_V1_CONTEXT, &s));
    }

    #[test]
    fn board_secret_v2_contexts_prevent_downgrade_to_legacy() {
        let nonce = [0x11u8; SECRET_LEN];
        let creator = [0x22u8; 32];
        let bound = BoardSecret::CreatorBound { nonce, creator };
        assert_eq!(bound.creator(), Some(creator));
        let base = BoardSecret::creator_base(&nonce, &creator);
        let downgraded = BoardSecret::Legacy(base);
        assert_ne!(bound.topic(), downgraded.topic());
        let sealed_mesh = bound.mesh_cipher().seal(b"hello");
        assert!(downgraded.mesh_cipher().open(&sealed_mesh).is_none());
        assert_ne!(bound.rendezvous_signing_seed(), downgraded.rendezvous_signing_seed());
        let sealed_rec = bound.rendezvous_cipher().seal_aad(b"rec", b"aad");
        assert!(downgraded.rendezvous_cipher().open_aad(&sealed_rec, b"aad").is_none());
        assert_ne!(bound.wake_key(), downgraded.wake_key());
        assert_ne!(bound.head_key(), downgraded.head_key());
    }

    #[test]
    fn board_secret_v2_changes_with_nonce_and_creator() {
        let n1 = [1u8; SECRET_LEN];
        let n2 = [2u8; SECRET_LEN];
        let c1 = [3u8; 32];
        let c2 = [4u8; 32];
        let b_11 = BoardSecret::CreatorBound { nonce: n1, creator: c1 };
        let b_21 = BoardSecret::CreatorBound { nonce: n2, creator: c1 };
        let b_12 = BoardSecret::CreatorBound { nonce: n1, creator: c2 };
        assert_ne!(b_11.topic(), b_21.topic());
        assert_ne!(b_11.topic(), b_12.topic());
        assert_ne!(b_11.rendezvous_signing_seed(), b_12.rendezvous_signing_seed());
        assert_ne!(b_11.wake_key(), b_12.wake_key());
        assert_ne!(b_11.head_key(), b_12.head_key());
        let frame = b_11.mesh_cipher().seal(b"payload");
        assert!(b_21.mesh_cipher().open(&frame).is_none());
        assert!(b_12.mesh_cipher().open(&frame).is_none());
    }
}
