//! Pure sans-I/O content-addressed blob manifest, chunk verification, capability
//! tracking, and authenticated stream framing for `BLOB_ALPN` (`b"riftpipe/blob/1"`).
//!
//! Zero I/O, zero async, wasm32-safe. Native transport (`src/sync/blob_transport.rs`)
//! and staging (`src/sync/blob_store.rs`) build directly on these primitives.

use std::collections::BTreeMap;
use std::fmt;

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{Key, KeyInit, XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};

use crate::security::crypto::BoardSecret;
use crate::security::identity::DeviceId;

/// Large-file transport capability version advertised in [`super::MeshMsg::Capabilities`].
pub const LARGE_FILE_TRANSPORT_VERSION: u16 = 1;
/// Dedicated iroh ALPN for content-addressed chunked blob streaming.
pub const BLOB_ALPN: &[u8] = b"riftpipe/blob/1";
/// Default fixed chunk size (512 KiB).
pub const DEFAULT_CHUNK_SIZE: u32 = 512 * 1024;
/// Minimum permitted chunk size (64 KiB).
pub const MIN_CHUNK_SIZE: u32 = 64 * 1024;
/// Maximum permitted chunk size (1 MiB).
pub const MAX_CHUNK_SIZE: u32 = 1024 * 1024;
/// Default LWW file size threshold above which files switch to `BlobManifest` + `BLOB_ALPN`.
pub const DEFAULT_LARGE_FILE_THRESHOLD: u64 = 512 * 1024;
/// Maximum supported blob size (16 GiB safety cap).
pub const MAX_BLOB_BYTES: u64 = 16 * 1024 * 1024 * 1024;
/// Maximum chunk indices permitted in a single `BlobRequest::GetChunks`.
pub const MAX_CHUNK_REQUEST_BATCH: usize = 32;
/// Maximum AEAD wire frame size (1 MiB chunk + envelope + AEAD tag headroom).
pub const MAX_WIRE_FRAME_BYTES: usize = (MAX_CHUNK_SIZE as usize) + 4096;
/// Maximum size of the initial cleartext `BlobStreamOpen` handshake frame.
pub const MAX_STREAM_OPEN_BYTES: usize = 64 * 1024;
/// Maximum size of the responder's `BlobHandshakeReply` frame.
pub const MAX_HANDSHAKE_REPLY_BYTES: usize = 4 * 1024;

const BLOB_FRAME_KEY_CONTEXT: &str = "riftpipe blob frame key v1";
const BLOB_FRAME_NONCE_DOMAIN: &[u8] = b"riftpipe-blob-nonce-v1";
const BLOB_AUTH_DOMAIN: &str = "riftpipe-blob-auth-v1";

/// 32-byte BLAKE3 hash of a full file or individual chunk.
pub type BlobHash = [u8; 32];

/// Content-addressed manifest for a large LWW binary file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobManifest {
    /// Raw BLAKE3 hash of the entire file (matches `blake3::hash(&file)` used elsewhere).
    pub file_hash: BlobHash,
    pub total_len: u64,
    pub chunk_size: u32,
    pub chunk_hashes: Vec<BlobHash>,
}

/// Errors returned by pure blob manifest, chunk, and frame validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobError {
    InvalidChunkSize(u32),
    EmptyBlob,
    TooLarge(u64),
    ChunkCountMismatch { expected: usize, got: usize },
    ChunkIndexOutOfRange { index: u32, total: usize },
    ChunkSizeMismatch { index: u32, expected: usize, got: usize },
    ChunkHashMismatch { index: u32 },
    FileHashMismatch,
    AuthFailed(&'static str),
    CryptoFailed,
    FrameTooLarge(usize),
    WireDecode,
}

impl fmt::Display for BlobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidChunkSize(s) => write!(f, "invalid blob chunk size: {s}"),
            Self::EmptyBlob => write!(f, "blob manifest must not be empty"),
            Self::TooLarge(len) => write!(f, "blob too large: {len} bytes (max {MAX_BLOB_BYTES})"),
            Self::ChunkCountMismatch { expected, got } => {
                write!(f, "blob chunk count mismatch: expected {expected}, got {got}")
            }
            Self::ChunkIndexOutOfRange { index, total } => {
                write!(f, "blob chunk index {index} out of range (total {total})")
            }
            Self::ChunkSizeMismatch { index, expected, got } => {
                write!(f, "blob chunk {index} size mismatch: expected {expected}, got {got}")
            }
            Self::ChunkHashMismatch { index } => write!(f, "blob chunk {index} hash mismatch"),
            Self::FileHashMismatch => write!(f, "blob full-file hash mismatch"),
            Self::AuthFailed(reason) => write!(f, "blob auth failed: {reason}"),
            Self::CryptoFailed => write!(f, "blob frame AEAD crypto failed"),
            Self::FrameTooLarge(n) => write!(f, "blob frame too large: {n} bytes"),
            Self::WireDecode => write!(f, "blob wire decode failed"),
        }
    }
}

impl std::error::Error for BlobError {}

impl BlobManifest {
    /// Expected number of fixed-size chunks for `total_len` and `chunk_size`.
    pub fn expected_chunk_count(total_len: u64, chunk_size: u32) -> usize {
        if total_len == 0 || chunk_size == 0 {
            return 0;
        }
        total_len.div_ceil(chunk_size as u64) as usize
    }

    /// Number of chunks in this manifest.
    pub fn chunk_count(&self) -> usize {
        self.chunk_hashes.len()
    }

    /// Exact byte length of chunk `index`, accounting for a shorter final tail chunk.
    pub fn expected_chunk_len(&self, index: u32) -> Option<usize> {
        let idx = index as usize;
        if idx >= self.chunk_hashes.len() || self.chunk_size == 0 || self.total_len == 0 {
            return None;
        }
        let start = (index as u64).checked_mul(self.chunk_size as u64)?;
        if start >= self.total_len {
            return None;
        }
        let remaining = self.total_len - start;
        Some(remaining.min(self.chunk_size as u64) as usize)
    }

    /// Validate structural invariants of this manifest.
    pub fn validate(&self) -> Result<(), BlobError> {
        if self.chunk_size < MIN_CHUNK_SIZE || self.chunk_size > MAX_CHUNK_SIZE {
            return Err(BlobError::InvalidChunkSize(self.chunk_size));
        }
        if self.total_len == 0 {
            return Err(BlobError::EmptyBlob);
        }
        if self.total_len > MAX_BLOB_BYTES {
            return Err(BlobError::TooLarge(self.total_len));
        }
        let expected = Self::expected_chunk_count(self.total_len, self.chunk_size);
        if self.chunk_hashes.len() != expected {
            return Err(BlobError::ChunkCountMismatch {
                expected,
                got: self.chunk_hashes.len(),
            });
        }
        Ok(())
    }

    /// Verify that `bytes` has the exact expected length and BLAKE3 hash for chunk `index`.
    pub fn verify_chunk(&self, index: u32, bytes: &[u8]) -> Result<(), BlobError> {
        let idx = index as usize;
        if idx >= self.chunk_hashes.len() {
            return Err(BlobError::ChunkIndexOutOfRange {
                index,
                total: self.chunk_hashes.len(),
            });
        }
        let expected_len = self.expected_chunk_len(index).ok_or(BlobError::ChunkIndexOutOfRange {
            index,
            total: self.chunk_hashes.len(),
        })?;
        if bytes.len() != expected_len {
            return Err(BlobError::ChunkSizeMismatch {
                index,
                expected: expected_len,
                got: bytes.len(),
            });
        }
        let actual = *blake3::hash(bytes).as_bytes();
        if actual != self.chunk_hashes[idx] {
            return Err(BlobError::ChunkHashMismatch { index });
        }
        Ok(())
    }
}

/// Tracks each peer's advertised `large_file_transport` capability version (default `0`).
#[derive(Debug, Default, Clone)]
pub struct PeerCapabilities {
    large_file_transport: BTreeMap<[u8; 32], u16>,
}

impl PeerCapabilities {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&mut self, id: [u8; 32], large_file_transport: u16) {
        self.large_file_transport.insert(id, large_file_transport);
    }

    pub fn large_file_transport(&self, id: &[u8; 32]) -> u16 {
        self.large_file_transport.get(id).copied().unwrap_or(0)
    }

    pub fn supports_large_files(&self, id: &[u8; 32]) -> bool {
        self.large_file_transport(id) >= LARGE_FILE_TRANSPORT_VERSION
    }

    pub fn remove(&mut self, id: &[u8; 32]) {
        self.large_file_transport.remove(id);
    }

    pub fn peers_supporting_large_files(&self) -> Vec<[u8; 32]> {
        self.large_file_transport
            .iter()
            .filter_map(|(id, ver)| (*ver >= LARGE_FILE_TRANSPORT_VERSION).then_some(*id))
            .collect()
    }
}

/// Stream frame direction for nonce and AAD domain separation so frames can never
/// be reflected across directions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum BlobDirection {
    ClientToServer = 1,
    ServerToClient = 2,
}

impl BlobDirection {
    pub const fn as_byte(self) -> u8 {
        self as u8
    }
}

/// Cleartext outer header sent first on every `BLOB_ALPN` QUIC bi-stream so a multi-board
/// `MeshNode` can dispatch the stream to the right board by `topic`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobStreamOpen {
    pub topic: [u8; 32],
    /// `MeshCipher::seal_aad(&postcard(BlobAuthPayload), &topic)` using the board's `BoardSecret`.
    pub sealed_auth: Vec<u8>,
}

/// Authenticated stream handshake payload carried inside [`BlobStreamOpen::sealed_auth`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobAuthPayload {
    pub transport_version: u16,
    pub stream_nonce: [u8; 24],
    /// Present and MANDATORY when the board is in Restricted mode / has an active EpochBook.
    pub restricted_auth: Option<RestrictedBlobAuth>,
}

/// Device-signed authentication proof for Restricted-mode `BLOB_ALPN` streams.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestrictedBlobAuth {
    pub device_id: DeviceId,
    pub epoch_gen: u64,
    /// Ed25519 signature by `device_id` over [`blob_auth_sign_bytes`].
    pub sig: Vec<u8>,
}

/// Unambiguous handshake reply sent ONCE by the responder immediately after processing
/// [`BlobStreamOpen`], before switching the stream to AEAD-encrypted
/// [`BlobRequest`] / [`BlobResponse`] frames (starting at `seq = 0`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlobHandshakeReply {
    Ready {
        transport_version: u16,
        active_epoch: Option<u64>,
    },
    Denied {
        reason: BlobDenyReason,
    },
}

/// Post-handshake client request carried inside an AEAD-sealed blob frame
/// (`BlobDirection::ClientToServer`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlobRequest {
    /// Request specific chunk indices (supports resumable sparse fetch).
    GetChunks {
        file_hash: BlobHash,
        indices: Vec<u32>,
    },
    Close,
}

/// Post-handshake server response carried inside an AEAD-sealed blob frame
/// (`BlobDirection::ServerToClient`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlobResponse {
    /// Optional in-band readiness notice (handshake uses [`BlobHandshakeReply`]).
    Ready {
        transport_version: u16,
        active_epoch: Option<u64>,
    },
    Chunk {
        file_hash: BlobHash,
        index: u32,
        data: Vec<u8>,
    },
    Missing {
        file_hash: BlobHash,
        index: u32,
    },
    Denied {
        reason: BlobDenyReason,
    },
    Done,
}

/// Reason a `BLOB_ALPN` handshake or chunk request was denied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlobDenyReason {
    UnknownBoard,
    Unauthorized,
    EpochMismatch,
    NotFound,
    InvalidRequest,
}

/// Derive the Open-mode blob stream symmetric key from a board's [`BoardSecret`].
/// Never used in Restricted mode (which MUST use the active `EpochKey` from `EpochBook`).
pub fn board_secret_stream_key(secret: &BoardSecret) -> [u8; 32] {
    secret.blob_open_stream_key()
}

/// Canonical signing payload for [`RestrictedBlobAuth::sig`].
/// Cryptographically binds both QUIC TLS endpoint IDs, the exact board (`board_binding`),
/// the active epoch generation, and the fresh 24-byte `stream_nonce`.
pub fn blob_auth_sign_bytes(
    board_binding: &[u8; 32],
    requester_endpoint: &[u8; 32],
    responder_endpoint: &[u8; 32],
    epoch_gen: u64,
    stream_nonce: &[u8; 24],
) -> Vec<u8> {
    postcard::to_allocvec(&(
        BLOB_AUTH_DOMAIN,
        board_binding,
        requester_endpoint,
        responder_endpoint,
        epoch_gen,
        stream_nonce,
    ))
    .expect("encode blob auth sign bytes")
}

/// Canonical 65-byte AAD binding `board_binding`, `stream_nonce`, `direction`, and `seq`.
pub fn blob_frame_aad(
    board_binding: &[u8; 32],
    stream_nonce: &[u8; 24],
    direction: BlobDirection,
    seq: u64,
) -> [u8; 65] {
    let mut aad = [0u8; 65];
    aad[..32].copy_from_slice(board_binding);
    aad[32..56].copy_from_slice(stream_nonce);
    aad[56] = direction.as_byte();
    aad[57..65].copy_from_slice(&seq.to_be_bytes());
    aad
}

fn derive_frame_key_and_nonce(
    key: &[u8; 32],
    stream_nonce: &[u8; 24],
    direction: BlobDirection,
    seq: u64,
) -> ([u8; 32], [u8; 24]) {
    let subkey = blake3::derive_key(BLOB_FRAME_KEY_CONTEXT, key);
    let mut nonce_input = Vec::with_capacity(BLOB_FRAME_NONCE_DOMAIN.len() + 24 + 1 + 8);
    nonce_input.extend_from_slice(BLOB_FRAME_NONCE_DOMAIN);
    nonce_input.extend_from_slice(stream_nonce);
    nonce_input.push(direction.as_byte());
    nonce_input.extend_from_slice(&seq.to_be_bytes());
    let digest = blake3::keyed_hash(&subkey, &nonce_input);
    let mut nonce = [0u8; 24];
    nonce.copy_from_slice(&digest.as_bytes()[..24]);
    (subkey, nonce)
}

/// AEAD-seal a post-handshake blob frame using XChaCha20-Poly1305 with a domain-separated
/// per-frame key and nonce derived from `(key, stream_nonce, direction, seq)`.
pub fn seal_blob_frame(
    key: &[u8; 32],
    stream_nonce: &[u8; 24],
    direction: BlobDirection,
    seq: u64,
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>, BlobError> {
    if plaintext.len() > MAX_WIRE_FRAME_BYTES {
        return Err(BlobError::FrameTooLarge(plaintext.len()));
    }
    let (subkey, nonce) = derive_frame_key_and_nonce(key, stream_nonce, direction, seq);
    let cipher = XChaCha20Poly1305::new(&Key::from(subkey));
    cipher
        .encrypt(&XNonce::from(nonce), Payload { msg: plaintext, aad })
        .map_err(|_| BlobError::CryptoFailed)
}

/// AEAD-open a post-handshake blob frame produced by [`seal_blob_frame`].
pub fn open_blob_frame(
    key: &[u8; 32],
    stream_nonce: &[u8; 24],
    direction: BlobDirection,
    seq: u64,
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>, BlobError> {
    if ciphertext.len() > MAX_WIRE_FRAME_BYTES + 64 {
        return Err(BlobError::FrameTooLarge(ciphertext.len()));
    }
    let (subkey, nonce) = derive_frame_key_and_nonce(key, stream_nonce, direction, seq);
    let cipher = XChaCha20Poly1305::new(&Key::from(subkey));
    cipher
        .decrypt(&XNonce::from(nonce), Payload { msg: ciphertext, aad })
        .map_err(|_| BlobError::CryptoFailed)
}

/// Return all chunk indices in `0..manifest.chunk_count()` whose `have_bitmap` entry is
/// `false` (or out of bounds).
pub fn missing_chunk_indices(manifest: &BlobManifest, have_bitmap: &[bool]) -> Vec<u32> {
    let total = manifest.chunk_hashes.len();
    let mut missing = Vec::new();
    for idx in 0..total {
        if !have_bitmap.get(idx).copied().unwrap_or(false) {
            missing.push(idx as u32);
        }
    }
    missing
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::identity::{verify, DeviceKey};
    use crate::sync::wire::{MeshMsg, SyncMsg, PROTOCOL_VERSION};

    fn make_manifest(data: &[u8], chunk_size: u32) -> BlobManifest {
        let file_hash = *blake3::hash(data).as_bytes();
        let chunk_hashes = data
            .chunks(chunk_size as usize)
            .map(|c| *blake3::hash(c).as_bytes())
            .collect();
        BlobManifest {
            file_hash,
            total_len: data.len() as u64,
            chunk_size,
            chunk_hashes,
        }
    }

    #[test]
    fn manifest_validate_and_verify_chunks_including_short_tail() {
        let mut data = vec![0u8; (MIN_CHUNK_SIZE as usize) * 2 + 137];
        for (i, b) in data.iter_mut().enumerate() {
            *b = (i.wrapping_mul(31) ^ 0x5A) as u8;
        }
        let manifest = make_manifest(&data, MIN_CHUNK_SIZE);
        assert_eq!(manifest.chunk_count(), 3);
        assert_eq!(manifest.expected_chunk_len(0), Some(MIN_CHUNK_SIZE as usize));
        assert_eq!(manifest.expected_chunk_len(1), Some(MIN_CHUNK_SIZE as usize));
        assert_eq!(manifest.expected_chunk_len(2), Some(137));
        assert_eq!(manifest.expected_chunk_len(3), None);
        assert!(manifest.validate().is_ok());

        for (i, chunk) in data.chunks(MIN_CHUNK_SIZE as usize).enumerate() {
            assert!(manifest.verify_chunk(i as u32, chunk).is_ok());
        }

        // Tampered byte fails hash check.
        let mut bad = data[..MIN_CHUNK_SIZE as usize].to_vec();
        bad[42] ^= 0x01;
        assert_eq!(manifest.verify_chunk(0, &bad), Err(BlobError::ChunkHashMismatch { index: 0 }));

        // Wrong length fails size check.
        let short = &data[..100];
        assert_eq!(
            manifest.verify_chunk(0, short),
            Err(BlobError::ChunkSizeMismatch {
                index: 0,
                expected: MIN_CHUNK_SIZE as usize,
                got: 100
            })
        );

        // Out-of-range index fails.
        assert_eq!(
            manifest.verify_chunk(3, &[]),
            Err(BlobError::ChunkIndexOutOfRange { index: 3, total: 3 })
        );
    }

    #[test]
    fn manifest_validate_rejects_invalid_shapes() {
        let good_hash = [1u8; 32];
        let zero = BlobManifest {
            file_hash: good_hash,
            total_len: 0,
            chunk_size: DEFAULT_CHUNK_SIZE,
            chunk_hashes: vec![],
        };
        assert_eq!(zero.validate(), Err(BlobError::EmptyBlob));

        let too_small_chunk = BlobManifest {
            file_hash: good_hash,
            total_len: 1024,
            chunk_size: MIN_CHUNK_SIZE - 1,
            chunk_hashes: vec![good_hash],
        };
        assert_eq!(
            too_small_chunk.validate(),
            Err(BlobError::InvalidChunkSize(MIN_CHUNK_SIZE - 1))
        );

        let too_big_chunk = BlobManifest {
            file_hash: good_hash,
            total_len: 1024,
            chunk_size: MAX_CHUNK_SIZE + 1,
            chunk_hashes: vec![good_hash],
        };
        assert_eq!(
            too_big_chunk.validate(),
            Err(BlobError::InvalidChunkSize(MAX_CHUNK_SIZE + 1))
        );

        let too_large = BlobManifest {
            file_hash: good_hash,
            total_len: MAX_BLOB_BYTES + 1,
            chunk_size: MAX_CHUNK_SIZE,
            chunk_hashes: vec![],
        };
        assert_eq!(too_large.validate(), Err(BlobError::TooLarge(MAX_BLOB_BYTES + 1)));

        let bad_count = BlobManifest {
            file_hash: good_hash,
            total_len: (DEFAULT_CHUNK_SIZE as u64) * 2,
            chunk_size: DEFAULT_CHUNK_SIZE,
            chunk_hashes: vec![good_hash],
        };
        assert_eq!(
            bad_count.validate(),
            Err(BlobError::ChunkCountMismatch { expected: 2, got: 1 })
        );
    }

    #[test]
    fn auth_sign_bytes_binds_all_fields() {
        let signer = DeviceKey::from_seed(&[9u8; 32]);
        let board_binding = [1u8; 32];
        let req_ep = [2u8; 32];
        let resp_ep = [3u8; 32];
        let epoch_gen = 7u64;
        let nonce = [4u8; 24];

        let msg = blob_auth_sign_bytes(&board_binding, &req_ep, &resp_ep, epoch_gen, &nonce);
        let sig = signer.sign(&msg);
        assert!(verify(&signer.id(), &msg, &sig));

        // Altering any single field must fail verification.
        let mut b2 = board_binding;
        b2[0] ^= 1;
        assert!(!verify(&signer.id(), &blob_auth_sign_bytes(&b2, &req_ep, &resp_ep, epoch_gen, &nonce), &sig));

        let mut req2 = req_ep;
        req2[0] ^= 1;
        assert!(!verify(&signer.id(), &blob_auth_sign_bytes(&board_binding, &req2, &resp_ep, epoch_gen, &nonce), &sig));

        let mut resp2 = resp_ep;
        resp2[0] ^= 1;
        assert!(!verify(&signer.id(), &blob_auth_sign_bytes(&board_binding, &req_ep, &resp2, epoch_gen, &nonce), &sig));

        assert!(!verify(&signer.id(), &blob_auth_sign_bytes(&board_binding, &req_ep, &resp_ep, epoch_gen + 1, &nonce), &sig));

        let mut nonce2 = nonce;
        nonce2[0] ^= 1;
        assert!(!verify(&signer.id(), &blob_auth_sign_bytes(&board_binding, &req_ep, &resp_ep, epoch_gen, &nonce2), &sig));
    }

    #[test]
    fn aead_frame_roundtrip_and_domain_separation() {
        let key = [0x42u8; 32];
        let wrong_key = [0x43u8; 32];
        let board_binding = [0x11u8; 32];
        let stream_nonce = [0x22u8; 24];
        let plaintext = b"chunk payload bytes";

        let aad = blob_frame_aad(&board_binding, &stream_nonce, BlobDirection::ClientToServer, 0);
        let ct = seal_blob_frame(
            &key,
            &stream_nonce,
            BlobDirection::ClientToServer,
            0,
            &aad,
            plaintext,
        )
        .expect("seal");

        let pt = open_blob_frame(
            &key,
            &stream_nonce,
            BlobDirection::ClientToServer,
            0,
            &aad,
            &ct,
        )
        .expect("open");
        assert_eq!(pt, plaintext);

        // Wrong key fails.
        assert_eq!(
            open_blob_frame(&wrong_key, &stream_nonce, BlobDirection::ClientToServer, 0, &aad, &ct),
            Err(BlobError::CryptoFailed)
        );
        // Wrong seq fails.
        assert_eq!(
            open_blob_frame(&key, &stream_nonce, BlobDirection::ClientToServer, 1, &aad, &ct),
            Err(BlobError::CryptoFailed)
        );
        // Wrong direction (reflection attack) fails.
        assert_eq!(
            open_blob_frame(&key, &stream_nonce, BlobDirection::ServerToClient, 0, &aad, &ct),
            Err(BlobError::CryptoFailed)
        );
        // Tampered AAD fails.
        let mut bad_aad = aad;
        bad_aad[0] ^= 0xFF;
        assert_eq!(
            open_blob_frame(&key, &stream_nonce, BlobDirection::ClientToServer, 0, &bad_aad, &ct),
            Err(BlobError::CryptoFailed)
        );
    }

    #[test]
    fn missing_chunk_indices_plans_sparse_resume() {
        let manifest = BlobManifest {
            file_hash: [0u8; 32],
            total_len: (DEFAULT_CHUNK_SIZE as u64) * 5,
            chunk_size: DEFAULT_CHUNK_SIZE,
            chunk_hashes: vec![[0u8; 32]; 5],
        };
        assert_eq!(
            missing_chunk_indices(&manifest, &[true, false, true, false]),
            vec![1, 3, 4]
        );
        assert_eq!(missing_chunk_indices(&manifest, &[true; 5]), Vec::<u32>::new());
    }

    #[test]
    fn wire_compat_trailing_variants_preserve_protocol_v10() {
        assert_eq!(PROTOCOL_VERSION, 10);

        // Existing variants keep exact postcard variant indices.
        let lww_bytes = postcard::to_allocvec(&SyncMsg::Lww {
            path: "a.bin".into(),
            version: 7,
            bytes: vec![1, 2, 3],
        })
        .unwrap();
        assert_eq!(lww_bytes[0], 3, "SyncMsg::Lww must remain variant index 3");

        let ver_bytes = postcard::to_allocvec(&MeshMsg::Version {
            id: [7u8; 32],
            proto: 10,
        })
        .unwrap();
        assert_eq!(ver_bytes[0], 3, "MeshMsg::Version must remain variant index 3");

        // New trailing variants sit at the very end (SyncMsg=15, MeshMsg=13).
        let manifest = BlobManifest {
            file_hash: [9u8; 32],
            total_len: DEFAULT_CHUNK_SIZE as u64,
            chunk_size: DEFAULT_CHUNK_SIZE,
            chunk_hashes: vec![[9u8; 32]],
        };
        let blob_bytes = postcard::to_allocvec(&SyncMsg::BlobManifest {
            path: "big.bin".into(),
            version: 1,
            manifest: manifest.clone(),
        })
        .unwrap();
        assert_eq!(blob_bytes[0], 15, "SyncMsg::BlobManifest must be appended at index 15");

        let cap_bytes = postcard::to_allocvec(&MeshMsg::Capabilities {
            id: [1u8; 32],
            large_file_transport: LARGE_FILE_TRANSPORT_VERSION,
        })
        .unwrap();
        assert_eq!(cap_bytes[0], 13, "MeshMsg::Capabilities must be appended at index 13");
    }
}
