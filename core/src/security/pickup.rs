//! Zero-knowledge E2EE offline pickup cryptography, envelope validation, and invite URL helpers.
//!
//! Pure Rust, sans-I/O, zero-async, and `wasm32-unknown-unknown`-safe. All time checks take an
//! explicit `now_ms: u64` and all nonces are supplied by the caller.
//!
//! An offline pickup rides on an unchanged `inv1.<key>.<board>.<expires_ms>` fragment attached to
//! a server URL (`<server_url>/#inv1...`). Because URL fragments are never sent in HTTP requests
//! (RFC 3986), the server never learns the invite secret, envelope key, blob key, or plaintext
//! file contents.

use std::collections::BTreeSet;
use std::fmt;

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{Key, KeyInit, XChaCha20Poly1305, XNonce};
use serde::{Deserialize, Serialize};

use crate::security::identity::{validate_server_url, verify, DeviceId, DeviceKey};
use crate::security::invite::{BoardId, InviteLink};
use crate::sync::blob::{BlobHash, BlobManifest};
use crate::sync::share_mode::ShareMode;

/// Current version of [`PickupEnvelopeV1`].
pub const PICKUP_ENVELOPE_VERSION: u8 = 1;
/// Maximum sealed envelope ciphertext size (16 MiB).
pub const MAX_PICKUP_ENVELOPE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum number of inline files allowed in a single pickup envelope.
pub const MAX_PICKUP_FILES: usize = 100_000;
/// Maximum number of large-file blob entries allowed in a single pickup envelope.
pub const MAX_PICKUP_BLOBS: usize = 1_024;
/// Maximum number of chunks per blob (covers `MAX_BLOB_BYTES = 16 GiB` at `MAX_CHUNK_SIZE = 1 MiB`).
pub const MAX_PICKUP_CHUNKS_PER_BLOB: u32 = 16_384;
/// XChaCha20-Poly1305 nonce length in bytes.
pub const PICKUP_NONCE_LEN: usize = 24;
/// Pickup identifier length in bytes.
pub const PICKUP_ID_LEN: usize = 32;

const AEAD_TAG_LEN: usize = 16;

const CTX_PICKUP_ID: &str = "riftpipe.pickup.v1.id";
const CTX_CLAIM_TOKEN: &str = "riftpipe.pickup.v1.claim_token";
const CTX_CLAIM_HASH: &str = "riftpipe.pickup.v1.claim_hash";
const CTX_REVOKE_HASH: &str = "riftpipe.pickup.v1.revoke_hash";
const CTX_ENVELOPE_KEY: &str = "riftpipe.pickup.v1.envelope_key";
const CTX_ENVELOPE_AAD: &str = "riftpipe.pickup.v1.envelope.aad";
const CTX_ENVELOPE_SIG: &str = "riftpipe.pickup.v1.envelope.sig";
const CTX_BLOB_KEY: &str = "riftpipe.pickup.v1.blob_key";
const CTX_BLOB_ID: &str = "riftpipe.pickup.v1.blob_id";
const CTX_BLOB_AAD: &str = "riftpipe.pickup.v1.blob.aad";

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use core::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid, aligned, mutable reference to a `u8`.
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

/// Domain-separated keys derived from an [`InviteLink`] for zero-knowledge offline pickup.
///
/// Secret fields (`claim_token`, `envelope_key`, `blob_key`) are volatile-zeroed on [`Drop`] and
/// redacted in [`fmt::Debug`].
pub struct PickupKeys {
    pub pickup_id: [u8; 32],
    pub claim_token: [u8; 32],
    pub claim_token_hash: [u8; 32],
    pub envelope_key: [u8; 32],
    pub blob_key: [u8; 32],
}

impl Drop for PickupKeys {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.claim_token);
        zeroize_bytes(&mut self.envelope_key);
        zeroize_bytes(&mut self.blob_key);
    }
}

impl fmt::Debug for PickupKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PickupKeys")
            .field("pickup_id", &self.pickup_id_hex())
            .field("claim_token", &"[REDACTED]")
            .field("claim_token_hash", &self.claim_token_hash_hex())
            .field("envelope_key", &"[REDACTED]")
            .field("blob_key", &"[REDACTED]")
            .finish()
    }
}

impl PickupKeys {
    /// Derive all pickup keys from `invite.key || invite.board || invite.expires_ms.to_le_bytes()`.
    ///
    /// Binding `board` and `expires_ms` ensures any invite-link tampering invalidates every derived
    /// key and fails AEAD decryption.
    pub fn derive(invite: &InviteLink) -> Self {
        let mut ikm = [0u8; 40];
        ikm[..16].copy_from_slice(&invite.key);
        ikm[16..32].copy_from_slice(&invite.board);
        ikm[32..40].copy_from_slice(&invite.expires_ms.to_le_bytes());

        let pickup_id = blake3::derive_key(CTX_PICKUP_ID, &ikm);
        let claim_token = blake3::derive_key(CTX_CLAIM_TOKEN, &ikm);
        let claim_token_hash = claim_token_hash(&claim_token);
        let envelope_key = blake3::derive_key(CTX_ENVELOPE_KEY, &ikm);
        let blob_key = blake3::derive_key(CTX_BLOB_KEY, &ikm);

        zeroize_bytes(&mut ikm);

        Self {
            pickup_id,
            claim_token,
            claim_token_hash,
            envelope_key,
            blob_key,
        }
    }

    /// Lowercase 64-char hex encoding of [`Self::pickup_id`].
    pub fn pickup_id_hex(&self) -> String {
        hex_encode(&self.pickup_id)
    }

    /// Lowercase 64-char hex encoding of [`Self::claim_token`].
    pub fn claim_token_hex(&self) -> String {
        hex_encode(&self.claim_token)
    }

    /// Lowercase 64-char hex encoding of [`Self::claim_token_hash`].
    pub fn claim_token_hash_hex(&self) -> String {
        hex_encode(&self.claim_token_hash)
    }

    /// Derive a per-pickup blinded blob identifier to prevent server-side cross-pickup
    /// content fingerprinting.
    pub fn blinded_blob_id(&self, blob_hash: &BlobHash) -> [u8; 32] {
        let mut input = [0u8; 64];
        input[..32].copy_from_slice(&self.pickup_id);
        input[32..64].copy_from_slice(blob_hash);
        blake3::derive_key(CTX_BLOB_ID, &input)
    }

    /// Lowercase 64-char hex encoding of [`Self::blinded_blob_id`].
    pub fn blinded_blob_id_hex(&self, blob_hash: &BlobHash) -> String {
        hex_encode(&self.blinded_blob_id(blob_hash))
    }
}

/// One-way domain-separated hash of a pickup claim token, stored server-side.
pub fn claim_token_hash(claim_token: &[u8; 32]) -> [u8; 32] {
    blake3::derive_key(CTX_CLAIM_HASH, claim_token)
}

/// One-way domain-separated hash of a host revocation secret, stored server-side.
pub fn revoke_token_hash(revoke_secret: &[u8; 32]) -> [u8; 32] {
    blake3::derive_key(CTX_REVOKE_HASH, revoke_secret)
}

/// Constant-time 32-byte equality comparison (no early returns).
pub fn constant_time_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= core::hint::black_box(a[i] ^ b[i]);
    }
    core::hint::black_box(diff) == 0
}

/// Verify a presented claim token against its stored hash in constant time.
pub fn verify_claim_token(claim_token: &[u8; 32], expected_hash: &[u8; 32]) -> bool {
    constant_time_eq_32(&claim_token_hash(claim_token), expected_hash)
}

/// Verify a presented revocation secret against its stored hash in constant time.
pub fn verify_revoke_token(revoke_secret: &[u8; 32], expected_hash: &[u8; 32]) -> bool {
    constant_time_eq_32(&revoke_token_hash(revoke_secret), expected_hash)
}

/// Errors returned by offline pickup validation, cryptography, and URL parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickupError {
    Expired,
    UnsupportedVersion(u8),
    UnsupportedMode(ShareMode),
    EnvelopeTooLarge(usize),
    TooManyFiles(usize),
    TooManyBlobs(usize),
    TooManyChunks(u32),
    InvalidPath(String),
    BoardMismatch,
    ExpiryMismatch,
    MissingSignature,
    InvalidSignature,
    BlobManifestMismatch(String),
    DecryptFailed,
    Codec(String),
    InvalidServerUrl(String),
}

impl fmt::Display for PickupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Expired => write!(f, "pickup invite has expired"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported pickup envelope version: {v}"),
            Self::UnsupportedMode(m) => write!(f, "unsupported share mode for offline pickup: {m}"),
            Self::EnvelopeTooLarge(n) => {
                write!(f, "pickup envelope too large: {n} bytes (max {MAX_PICKUP_ENVELOPE_BYTES})")
            }
            Self::TooManyFiles(n) => {
                write!(f, "pickup contains too many files: {n} (max {MAX_PICKUP_FILES})")
            }
            Self::TooManyBlobs(n) => {
                write!(f, "pickup contains too many blobs: {n} (max {MAX_PICKUP_BLOBS})")
            }
            Self::TooManyChunks(n) => {
                write!(f, "pickup blob has too many chunks: {n} (max {MAX_PICKUP_CHUNKS_PER_BLOB})")
            }
            Self::InvalidPath(p) => write!(f, "invalid pickup path: {p}"),
            Self::BoardMismatch => write!(f, "pickup envelope board_id does not match invite"),
            Self::ExpiryMismatch => write!(f, "pickup envelope expires_at_ms does not match invite"),
            Self::MissingSignature => write!(f, "pickup envelope is missing host signature"),
            Self::InvalidSignature => write!(f, "pickup envelope host signature is invalid"),
            Self::BlobManifestMismatch(msg) => write!(f, "pickup blob manifest mismatch: {msg}"),
            Self::DecryptFailed => write!(f, "pickup AEAD decryption failed"),
            Self::Codec(msg) => write!(f, "pickup codec error: {msg}"),
            Self::InvalidServerUrl(url) => write!(f, "invalid or disallowed pickup server URL: {url}"),
        }
    }
}

impl std::error::Error for PickupError {}

/// Whether an offline pickup snapshot represents a directory tree or a single file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PickupTargetKind {
    Dir,
    File { name: String },
}

/// Large-file blob entry referenced by a [`PickupEnvelopeV1`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickupBlobEntry {
    pub path: String,
    pub manifest: BlobManifest,
    pub blinded_blob_id: [u8; 32],
}

/// Signed, AEAD-sealed offline pickup envelope (v1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickupEnvelopeV1 {
    pub version: u8,
    pub board_id: BoardId,
    pub share_mode: ShareMode,
    pub target_kind: PickupTargetKind,
    pub share_name: Option<String>,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    pub host_device_id: DeviceId,
    pub files: Vec<(String, Vec<u8>)>,
    pub blobs: Vec<PickupBlobEntry>,
    pub host_sig: Vec<u8>,
}

/// Validate that a relative file path inside a pickup envelope is safe to materialize.
///
/// Rejects empty paths, leading/trailing/repeated slashes, `.` and `..` segments, NUL bytes,
/// backslashes, Windows drive-letter prefixes, case-insensitive `.riftpipe*` and `.riftpipe-tmp`
/// segments, and `invites` / `invites/...`.
pub fn is_safe_pickup_path(path: &str) -> bool {
    if path.is_empty()
        || path.starts_with('/')
        || path.ends_with('/')
        || path.contains('\0')
        || path.contains('\\')
    {
        return false;
    }
    let mut segments = path.split('/');
    let Some(first) = segments.next() else {
        return false;
    };
    let fb = first.as_bytes();
    if fb.len() >= 2 && fb[0].is_ascii_alphabetic() && fb[1] == b':' {
        return false;
    }
    if first.eq_ignore_ascii_case("invites") {
        return false;
    }
    for seg in core::iter::once(first).chain(segments) {
        if seg.is_empty() || seg == "." || seg == ".." {
            return false;
        }
        let lower = seg.to_ascii_lowercase();
        if lower.starts_with(".riftpipe")
            || (lower.starts_with('.')
                && (lower.contains(".riftpipe-tmp.") || lower.ends_with(".riftpipe-tmp")))
        {
            return false;
        }
    }
    true
}

fn envelope_sig_digest(env: &PickupEnvelopeV1) -> Result<[u8; 32], PickupError> {
    let body = postcard::to_allocvec(&(
        env.version,
        env.board_id,
        env.share_mode,
        &env.target_kind,
        &env.share_name,
        env.created_at_ms,
        env.expires_at_ms,
        env.host_device_id,
        &env.files,
        &env.blobs,
    ))
    .map_err(|e| PickupError::Codec(e.to_string()))?;
    Ok(blake3::derive_key(CTX_ENVELOPE_SIG, &body))
}

fn validate_envelope_contents(
    env: &PickupEnvelopeV1,
    keys: &PickupKeys,
    invite: &InviteLink,
) -> Result<(), PickupError> {
    if env.share_mode == ShareMode::Drop {
        return Err(PickupError::UnsupportedMode(env.share_mode));
    }
    if env.board_id != invite.board {
        return Err(PickupError::BoardMismatch);
    }
    if env.expires_at_ms != invite.expires_ms {
        return Err(PickupError::ExpiryMismatch);
    }
    if env.files.len() > MAX_PICKUP_FILES {
        return Err(PickupError::TooManyFiles(env.files.len()));
    }
    if env.blobs.len() > MAX_PICKUP_BLOBS {
        return Err(PickupError::TooManyBlobs(env.blobs.len()));
    }

    let mut seen_paths = BTreeSet::new();
    for (path, _) in &env.files {
        if !is_safe_pickup_path(path) {
            return Err(PickupError::InvalidPath(path.clone()));
        }
        if !seen_paths.insert(path.as_str()) {
            return Err(PickupError::InvalidPath(format!("duplicate path: {path}")));
        }
    }

    for entry in &env.blobs {
        if !is_safe_pickup_path(&entry.path) {
            return Err(PickupError::InvalidPath(entry.path.clone()));
        }
        if !seen_paths.insert(entry.path.as_str()) {
            return Err(PickupError::InvalidPath(format!("duplicate path: {}", entry.path)));
        }
        entry
            .manifest
            .validate()
            .map_err(|e| PickupError::BlobManifestMismatch(e.to_string()))?;
        let chunks = entry.manifest.chunk_count();
        if chunks > MAX_PICKUP_CHUNKS_PER_BLOB as usize {
            return Err(PickupError::TooManyChunks(chunks.min(u32::MAX as usize) as u32));
        }
        let expected_blinded = keys.blinded_blob_id(&entry.manifest.file_hash);
        if entry.blinded_blob_id != expected_blinded {
            return Err(PickupError::BlobManifestMismatch(format!(
                "blinded_blob_id mismatch for {}",
                entry.path
            )));
        }
    }

    if let PickupTargetKind::File { name } = &env.target_kind {
        if name.contains('/') || !is_safe_pickup_path(name) {
            return Err(PickupError::InvalidPath(name.clone()));
        }
        if env.files.len() + env.blobs.len() != 1 {
            return Err(PickupError::InvalidPath(format!(
                "single-file pickup must contain exactly one entry matching '{name}'"
            )));
        }
        if let Some((p, _)) = env.files.first() {
            if p != name {
                return Err(PickupError::InvalidPath(p.clone()));
            }
        }
        if let Some(b) = env.blobs.first() {
            if &b.path != name {
                return Err(PickupError::InvalidPath(b.path.clone()));
            }
        }
    }

    Ok(())
}

/// Validate `env`, stamp `version` and `host_device_id`, and attach the Ed25519 `host_sig`.
pub fn sign_pickup_envelope(
    mut env: PickupEnvelopeV1,
    host_key: &DeviceKey,
    keys: &PickupKeys,
    invite: &InviteLink,
) -> Result<PickupEnvelopeV1, PickupError> {
    env.version = PICKUP_ENVELOPE_VERSION;
    validate_envelope_contents(&env, keys, invite)?;
    env.host_device_id = host_key.id();
    let digest = envelope_sig_digest(&env)?;
    env.host_sig = host_key.sign(&digest).to_vec();
    Ok(env)
}

/// Verify version, expiry, invariants, paths, blob manifests, and `host_sig` on a decoded envelope.
pub fn verify_pickup_envelope(
    env: &PickupEnvelopeV1,
    keys: &PickupKeys,
    invite: &InviteLink,
    now_ms: u64,
) -> Result<(), PickupError> {
    if env.version != PICKUP_ENVELOPE_VERSION {
        return Err(PickupError::UnsupportedVersion(env.version));
    }
    if invite.expired(now_ms) || now_ms >= env.expires_at_ms {
        return Err(PickupError::Expired);
    }
    validate_envelope_contents(env, keys, invite)?;
    if env.host_sig.is_empty() {
        return Err(PickupError::MissingSignature);
    }
    let digest = envelope_sig_digest(env)?;
    if !verify(&env.host_device_id, &digest, &env.host_sig) {
        return Err(PickupError::InvalidSignature);
    }
    Ok(())
}

fn envelope_aad(invite: &InviteLink, keys: &PickupKeys) -> Result<Vec<u8>, PickupError> {
    postcard::to_allocvec(&(
        CTX_ENVELOPE_AAD,
        PICKUP_ENVELOPE_VERSION,
        keys.pickup_id,
        invite.board,
        invite.expires_ms,
    ))
    .map_err(|e| PickupError::Codec(e.to_string()))
}

/// Postcard-encode and AEAD-seal `env` as `nonce (24B) || ciphertext || tag (16B)`.
pub fn seal_pickup_envelope(
    env: &PickupEnvelopeV1,
    invite: &InviteLink,
    keys: &PickupKeys,
    nonce: &[u8; PICKUP_NONCE_LEN],
) -> Result<Vec<u8>, PickupError> {
    let encoded = postcard::to_allocvec(env).map_err(|e| PickupError::Codec(e.to_string()))?;
    let total_len = encoded.len().saturating_add(PICKUP_NONCE_LEN + AEAD_TAG_LEN);
    if total_len > MAX_PICKUP_ENVELOPE_BYTES {
        return Err(PickupError::EnvelopeTooLarge(total_len));
    }
    let aad = envelope_aad(invite, keys)?;
    let cipher = XChaCha20Poly1305::new(&Key::from(keys.envelope_key));
    let ct = cipher
        .encrypt(&XNonce::from(*nonce), Payload { msg: &encoded, aad: &aad })
        .map_err(|_| PickupError::DecryptFailed)?;
    let mut out = Vec::with_capacity(PICKUP_NONCE_LEN + ct.len());
    out.extend_from_slice(nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Decrypt, decode (rejecting trailing bytes), and verify a sealed [`PickupEnvelopeV1`].
///
/// Fails closed with [`PickupError::Expired`] before attempting decryption if `invite.expired(now_ms)`.
pub fn open_pickup_envelope(
    ciphertext: &[u8],
    invite: &InviteLink,
    keys: &PickupKeys,
    now_ms: u64,
) -> Result<PickupEnvelopeV1, PickupError> {
    if invite.expired(now_ms) {
        return Err(PickupError::Expired);
    }
    if ciphertext.len() > MAX_PICKUP_ENVELOPE_BYTES {
        return Err(PickupError::EnvelopeTooLarge(ciphertext.len()));
    }
    if ciphertext.len() < PICKUP_NONCE_LEN + AEAD_TAG_LEN {
        return Err(PickupError::DecryptFailed);
    }
    let (nonce_bytes, ct) = ciphertext.split_at(PICKUP_NONCE_LEN);
    let aad = envelope_aad(invite, keys)?;
    let cipher = XChaCha20Poly1305::new(&Key::from(keys.envelope_key));
    let plain = cipher
        .decrypt(
            &XNonce::try_from(nonce_bytes).map_err(|_| PickupError::DecryptFailed)?,
            Payload { msg: ct, aad: &aad },
        )
        .map_err(|_| PickupError::DecryptFailed)?;
    let (env, trailing): (PickupEnvelopeV1, &[u8]) =
        postcard::take_from_bytes(&plain).map_err(|e| PickupError::Codec(e.to_string()))?;
    if !trailing.is_empty() {
        return Err(PickupError::Codec(format!(
            "unexpected trailing bytes in pickup envelope: {}",
            trailing.len()
        )));
    }
    verify_pickup_envelope(&env, keys, invite, now_ms)?;
    Ok(env)
}

fn blob_chunk_aad(
    pickup_id: &[u8; 32],
    manifest: &BlobManifest,
    chunk_index: u32,
) -> Result<Vec<u8>, PickupError> {
    postcard::to_allocvec(&(
        CTX_BLOB_AAD,
        PICKUP_ENVELOPE_VERSION,
        *pickup_id,
        manifest.file_hash,
        chunk_index,
        manifest.chunk_size,
        manifest.total_len,
    ))
    .map_err(|e| PickupError::Codec(e.to_string()))
}

/// Verify `plaintext` against `manifest` at `chunk_index` and AEAD-seal it under `keys.blob_key`.
pub fn seal_pickup_blob_chunk(
    plaintext: &[u8],
    manifest: &BlobManifest,
    chunk_index: u32,
    keys: &PickupKeys,
    nonce: &[u8; PICKUP_NONCE_LEN],
) -> Result<Vec<u8>, PickupError> {
    manifest
        .validate()
        .map_err(|e| PickupError::BlobManifestMismatch(e.to_string()))?;
    let chunks = manifest.chunk_count();
    if chunks > MAX_PICKUP_CHUNKS_PER_BLOB as usize {
        return Err(PickupError::TooManyChunks(chunks.min(u32::MAX as usize) as u32));
    }
    manifest
        .verify_chunk(chunk_index, plaintext)
        .map_err(|e| PickupError::BlobManifestMismatch(e.to_string()))?;
    let aad = blob_chunk_aad(&keys.pickup_id, manifest, chunk_index)?;
    let cipher = XChaCha20Poly1305::new(&Key::from(keys.blob_key));
    let ct = cipher
        .encrypt(&XNonce::from(*nonce), Payload { msg: plaintext, aad: &aad })
        .map_err(|_| PickupError::DecryptFailed)?;
    let mut out = Vec::with_capacity(PICKUP_NONCE_LEN + ct.len());
    out.extend_from_slice(nonce);
    out.extend_from_slice(&ct);
    Ok(out)
}

/// AEAD-decrypt a pickup blob chunk and verify its length and BLAKE3 hash against `manifest`.
pub fn open_pickup_blob_chunk(
    ciphertext: &[u8],
    manifest: &BlobManifest,
    chunk_index: u32,
    keys: &PickupKeys,
) -> Result<Vec<u8>, PickupError> {
    manifest
        .validate()
        .map_err(|e| PickupError::BlobManifestMismatch(e.to_string()))?;
    let chunks = manifest.chunk_count();
    if chunks > MAX_PICKUP_CHUNKS_PER_BLOB as usize {
        return Err(PickupError::TooManyChunks(chunks.min(u32::MAX as usize) as u32));
    }
    if manifest.expected_chunk_len(chunk_index).is_none() {
        return Err(PickupError::BlobManifestMismatch(format!(
            "chunk index {chunk_index} out of range (total {chunks})"
        )));
    }
    let max_ct_len = (manifest.chunk_size as usize).saturating_add(PICKUP_NONCE_LEN + AEAD_TAG_LEN);
    if ciphertext.len() < PICKUP_NONCE_LEN + AEAD_TAG_LEN || ciphertext.len() > max_ct_len {
        return Err(PickupError::DecryptFailed);
    }
    let (nonce_bytes, ct) = ciphertext.split_at(PICKUP_NONCE_LEN);
    let aad = blob_chunk_aad(&keys.pickup_id, manifest, chunk_index)?;
    let cipher = XChaCha20Poly1305::new(&Key::from(keys.blob_key));
    let plain = cipher
        .decrypt(
            &XNonce::try_from(nonce_bytes).map_err(|_| PickupError::DecryptFailed)?,
            Payload { msg: ct, aad: &aad },
        )
        .map_err(|_| PickupError::DecryptFailed)?;
    manifest
        .verify_chunk(chunk_index, &plain)
        .map_err(|e| PickupError::BlobManifestMismatch(e.to_string()))?;
    Ok(plain)
}

/// Format `<server_url>/#inv1.<key>.<board>.<expires_ms>` after validating `server_url`.
pub fn format_offline_invite_url(
    server_url: &str,
    invite: &InviteLink,
    allow_dev: bool,
) -> Result<String, PickupError> {
    if !validate_server_url(server_url, allow_dev) {
        return Err(PickupError::InvalidServerUrl(server_url.to_string()));
    }
    let base = server_url.trim_end_matches('/');
    if !validate_server_url(base, allow_dev) {
        return Err(PickupError::InvalidServerUrl(server_url.to_string()));
    }
    Ok(format!("{base}/#{}", invite.encode()))
}

/// Extract and validate the server base URL prefix before `#` in an invite link, if present.
///
/// Returns `Ok(None)` for bare `inv1...` or `#inv1...` links without a URL prefix, and fails
/// closed with [`PickupError::InvalidServerUrl`] if a non-empty prefix is malformed or disallowed.
pub fn extract_invite_server_url(
    raw_link: &str,
    allow_dev: bool,
) -> Result<Option<String>, PickupError> {
    let trimmed = raw_link.trim();
    let Some((prefix, _frag)) = trimmed.rsplit_once('#') else {
        return Ok(None);
    };
    if prefix.is_empty() {
        return Ok(None);
    }
    let base = prefix.trim_end_matches('/');
    if !validate_server_url(base, allow_dev) {
        return Err(PickupError::InvalidServerUrl(base.to_string()));
    }
    Ok(Some(base.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::blob::DEFAULT_CHUNK_SIZE;

    fn sample_invite() -> InviteLink {
        InviteLink {
            key: [0x11; 16],
            board: [0x22; 16],
            expires_ms: 1_700_000_000_000,
        }
    }

    fn sample_host_key() -> DeviceKey {
        DeviceKey::from_seed(&[0x33; 32])
    }

    fn sample_nonce(tag: u8) -> [u8; PICKUP_NONCE_LEN] {
        [tag; PICKUP_NONCE_LEN]
    }

    fn sample_manifest_and_chunks() -> (BlobManifest, Vec<Vec<u8>>) {
        let chunk_size = DEFAULT_CHUNK_SIZE;
        let c0 = vec![0xAB; chunk_size as usize];
        let c1 = vec![0xCD; 1234];
        let mut full = Vec::with_capacity(c0.len() + c1.len());
        full.extend_from_slice(&c0);
        full.extend_from_slice(&c1);
        let manifest = BlobManifest {
            file_hash: *blake3::hash(&full).as_bytes(),
            total_len: full.len() as u64,
            chunk_size,
            chunk_hashes: vec![
                *blake3::hash(&c0).as_bytes(),
                *blake3::hash(&c1).as_bytes(),
            ],
        };
        (manifest, vec![c0, c1])
    }

    fn base_dir_envelope(invite: &InviteLink) -> PickupEnvelopeV1 {
        PickupEnvelopeV1 {
            version: PICKUP_ENVELOPE_VERSION,
            board_id: invite.board,
            share_mode: ShareMode::Rw,
            target_kind: PickupTargetKind::Dir,
            share_name: Some("project".into()),
            created_at_ms: invite.expires_ms - 60_000,
            expires_at_ms: invite.expires_ms,
            host_device_id: [0u8; 32],
            files: vec![
                ("README.md".into(), b"hello world\n".to_vec()),
                ("src/lib.rs".into(), b"pub fn x() {}\n".to_vec()),
            ],
            blobs: vec![],
            host_sig: vec![],
        }
    }

    #[test]
    fn key_derivation_independence_and_link_binding() {
        let inv = sample_invite();
        let keys = PickupKeys::derive(&inv);
        let blob_hash = *blake3::hash(b"blob-data").as_bytes();
        let blinded = keys.blinded_blob_id(&blob_hash);

        // Pairwise distinct across all derived outputs.
        let all = [
            keys.pickup_id,
            keys.claim_token,
            keys.claim_token_hash,
            keys.envelope_key,
            keys.blob_key,
            blinded,
        ];
        for i in 0..all.len() {
            for j in (i + 1)..all.len() {
                assert_ne!(all[i], all[j], "derived keys {i} and {j} must be distinct");
            }
        }

        // Changing key, board, or expires_ms changes every derived key.
        let mut inv_key = inv;
        inv_key.key[0] ^= 1;
        let mut inv_board = inv;
        inv_board.board[0] ^= 1;
        let mut inv_exp = inv;
        inv_exp.expires_ms += 1;

        for (label, altered) in [("key", inv_key), ("board", inv_board), ("expires_ms", inv_exp)] {
            let k2 = PickupKeys::derive(&altered);
            assert_ne!(keys.pickup_id, k2.pickup_id, "{label} must alter pickup_id");
            assert_ne!(keys.claim_token, k2.claim_token, "{label} must alter claim_token");
            assert_ne!(keys.claim_token_hash, k2.claim_token_hash, "{label} must alter claim_token_hash");
            assert_ne!(keys.envelope_key, k2.envelope_key, "{label} must alter envelope_key");
            assert_ne!(keys.blob_key, k2.blob_key, "{label} must alter blob_key");
            assert_ne!(
                keys.blinded_blob_id(&blob_hash),
                k2.blinded_blob_id(&blob_hash),
                "{label} must alter blinded_blob_id"
            );
        }

        // Token verification and Debug redaction.
        assert!(verify_claim_token(&keys.claim_token, &keys.claim_token_hash));
        let mut wrong_claim = keys.claim_token;
        wrong_claim[31] ^= 0x80;
        assert!(!verify_claim_token(&wrong_claim, &keys.claim_token_hash));

        let revoke_secret = [0x99; 32];
        let revoke_hash = revoke_token_hash(&revoke_secret);
        assert!(verify_revoke_token(&revoke_secret, &revoke_hash));
        let mut wrong_revoke = revoke_secret;
        wrong_revoke[0] ^= 1;
        assert!(!verify_revoke_token(&wrong_revoke, &revoke_hash));
        assert_ne!(claim_token_hash(&revoke_secret), revoke_hash, "claim and revoke hashes must be domain-separated");

        let dbg = format!("{keys:?}");
        assert!(dbg.contains(&keys.pickup_id_hex()));
        assert!(dbg.contains("[REDACTED]"));
        assert!(!dbg.contains(&keys.claim_token_hex()));
        assert!(!dbg.contains(&hex_encode(&keys.envelope_key)));
        assert!(!dbg.contains(&hex_encode(&keys.blob_key)));
    }

    #[test]
    fn envelope_roundtrip_for_dir_and_file() {
        let inv = sample_invite();
        let keys = PickupKeys::derive(&inv);
        let host = sample_host_key();
        let now_ms = inv.expires_ms - 1_000;

        // Directory pickup with both inline files and a large blob entry.
        let (manifest, _) = sample_manifest_and_chunks();
        let mut dir_env = base_dir_envelope(&inv);
        dir_env.blobs.push(PickupBlobEntry {
            path: "assets/video.bin".into(),
            blinded_blob_id: keys.blinded_blob_id(&manifest.file_hash),
            manifest,
        });
        let signed_dir = sign_pickup_envelope(dir_env, &host, &keys, &inv).expect("sign dir");
        let sealed_dir =
            seal_pickup_envelope(&signed_dir, &inv, &keys, &sample_nonce(1)).expect("seal dir");
        let opened_dir = open_pickup_envelope(&sealed_dir, &inv, &keys, now_ms).expect("open dir");
        assert_eq!(opened_dir, signed_dir);

        // Single-file pickup (inline).
        let file_env = PickupEnvelopeV1 {
            version: PICKUP_ENVELOPE_VERSION,
            board_id: inv.board,
            share_mode: ShareMode::Ro,
            target_kind: PickupTargetKind::File { name: "notes.md".into() },
            share_name: Some("notes.md".into()),
            created_at_ms: inv.expires_ms - 5_000,
            expires_at_ms: inv.expires_ms,
            host_device_id: [0u8; 32],
            files: vec![("notes.md".into(), b"# Notes\n".to_vec())],
            blobs: vec![],
            host_sig: vec![],
        };
        let signed_file = sign_pickup_envelope(file_env, &host, &keys, &inv).expect("sign file");
        let sealed_file =
            seal_pickup_envelope(&signed_file, &inv, &keys, &sample_nonce(2)).expect("seal file");
        let opened_file =
            open_pickup_envelope(&sealed_file, &inv, &keys, now_ms).expect("open file");
        assert_eq!(opened_file, signed_file);

        // Single-file pickup (large blob).
        let (big_manifest, _) = sample_manifest_and_chunks();
        let big_file_env = PickupEnvelopeV1 {
            version: PICKUP_ENVELOPE_VERSION,
            board_id: inv.board,
            share_mode: ShareMode::Rw,
            target_kind: PickupTargetKind::File { name: "archive.bin".into() },
            share_name: None,
            created_at_ms: inv.expires_ms - 5_000,
            expires_at_ms: inv.expires_ms,
            host_device_id: [0u8; 32],
            files: vec![],
            blobs: vec![PickupBlobEntry {
                path: "archive.bin".into(),
                blinded_blob_id: keys.blinded_blob_id(&big_manifest.file_hash),
                manifest: big_manifest,
            }],
            host_sig: vec![],
        };
        let signed_big = sign_pickup_envelope(big_file_env, &host, &keys, &inv).expect("sign big");
        let sealed_big =
            seal_pickup_envelope(&signed_big, &inv, &keys, &sample_nonce(3)).expect("seal big");
        let opened_big =
            open_pickup_envelope(&sealed_big, &inv, &keys, now_ms).expect("open big");
        assert_eq!(opened_big, signed_big);
    }

    #[test]
    fn fail_closed_on_tampering_expiry_and_signature() {
        let inv = sample_invite();
        let keys = PickupKeys::derive(&inv);
        let host = sample_host_key();
        let now_ms = inv.expires_ms - 1_000;

        let signed = sign_pickup_envelope(base_dir_envelope(&inv), &host, &keys, &inv).unwrap();
        let sealed = seal_pickup_envelope(&signed, &inv, &keys, &sample_nonce(7)).unwrap();

        // 1-bit flip in ciphertext/tag -> DecryptFailed.
        let mut flipped_ct = sealed.clone();
        let last = flipped_ct.len() - 1;
        flipped_ct[last] ^= 0x01;
        assert_eq!(
            open_pickup_envelope(&flipped_ct, &inv, &keys, now_ms),
            Err(PickupError::DecryptFailed)
        );

        // 1-bit flip in nonce -> DecryptFailed.
        let mut flipped_nonce = sealed.clone();
        flipped_nonce[0] ^= 0x01;
        assert_eq!(
            open_pickup_envelope(&flipped_nonce, &inv, &keys, now_ms),
            Err(PickupError::DecryptFailed)
        );

        // Tampered invite.expires_ms -> DecryptFailed (both key and AAD change).
        let mut bad_exp_inv = inv;
        bad_exp_inv.expires_ms += 1;
        let bad_exp_keys = PickupKeys::derive(&bad_exp_inv);
        assert_eq!(
            open_pickup_envelope(&sealed, &bad_exp_inv, &bad_exp_keys, now_ms),
            Err(PickupError::DecryptFailed)
        );
        // Even if caller passes original keys with mismatched invite -> AAD mismatch -> DecryptFailed.
        assert_eq!(
            open_pickup_envelope(&sealed, &bad_exp_inv, &keys, now_ms),
            Err(PickupError::DecryptFailed)
        );

        // Tampered invite.board -> DecryptFailed.
        let mut bad_board_inv = inv;
        bad_board_inv.board[0] ^= 0x01;
        let bad_board_keys = PickupKeys::derive(&bad_board_inv);
        assert_eq!(
            open_pickup_envelope(&sealed, &bad_board_inv, &bad_board_keys, now_ms),
            Err(PickupError::DecryptFailed)
        );

        // Expired at exact boundary and beyond -> Expired (fail-closed before decrypt).
        assert_eq!(
            open_pickup_envelope(&flipped_ct, &inv, &keys, inv.expires_ms),
            Err(PickupError::Expired)
        );
        assert_eq!(
            open_pickup_envelope(&sealed, &inv, &keys, inv.expires_ms + 1),
            Err(PickupError::Expired)
        );

        // Tampered host_sig -> InvalidSignature.
        let mut bad_sig_env = signed.clone();
        bad_sig_env.host_sig[0] ^= 0x01;
        let sealed_bad_sig =
            seal_pickup_envelope(&bad_sig_env, &inv, &keys, &sample_nonce(8)).unwrap();
        assert_eq!(
            open_pickup_envelope(&sealed_bad_sig, &inv, &keys, now_ms),
            Err(PickupError::InvalidSignature)
        );

        // Wrong signer device_id -> InvalidSignature.
        let mut wrong_signer = signed.clone();
        wrong_signer.host_device_id = DeviceKey::from_seed(&[0x44; 32]).id();
        let sealed_wrong_signer =
            seal_pickup_envelope(&wrong_signer, &inv, &keys, &sample_nonce(9)).unwrap();
        assert_eq!(
            open_pickup_envelope(&sealed_wrong_signer, &inv, &keys, now_ms),
            Err(PickupError::InvalidSignature)
        );

        // Missing signature -> MissingSignature.
        let mut missing_sig = signed.clone();
        missing_sig.host_sig.clear();
        let sealed_missing =
            seal_pickup_envelope(&missing_sig, &inv, &keys, &sample_nonce(10)).unwrap();
        assert_eq!(
            open_pickup_envelope(&sealed_missing, &inv, &keys, now_ms),
            Err(PickupError::MissingSignature)
        );

        // Trailing garbage bytes after postcard payload -> Codec error.
        let mut encoded = postcard::to_allocvec(&signed).unwrap();
        encoded.push(0xFF);
        let aad = envelope_aad(&inv, &keys).unwrap();
        let cipher = XChaCha20Poly1305::new(&Key::from(keys.envelope_key));
        let nonce = sample_nonce(11);
        let ct = cipher
            .encrypt(&XNonce::from(nonce), Payload { msg: &encoded, aad: &aad })
            .unwrap();
        let mut with_trailing = Vec::with_capacity(PICKUP_NONCE_LEN + ct.len());
        with_trailing.extend_from_slice(&nonce);
        with_trailing.extend_from_slice(&ct);
        assert!(matches!(
            open_pickup_envelope(&with_trailing, &inv, &keys, now_ms),
            Err(PickupError::Codec(_))
        ));
    }

    #[test]
    fn rejects_drop_mode_and_unsafe_paths_and_file_target_mismatches() {
        let inv = sample_invite();
        let keys = PickupKeys::derive(&inv);
        let host = sample_host_key();

        // ShareMode::Drop rejected.
        let mut drop_env = base_dir_envelope(&inv);
        drop_env.share_mode = ShareMode::Drop;
        assert_eq!(
            sign_pickup_envelope(drop_env, &host, &keys, &inv),
            Err(PickupError::UnsupportedMode(ShareMode::Drop))
        );

        // Unsafe paths rejected.
        for bad in [
            "",
            "/etc/passwd",
            "../evil",
            "a/../b",
            ".",
            "./a",
            "a/./b",
            "a\\b",
            "a\0b",
            ".riftpipe",
            ".riftpipe-host",
            ".RIFTPIPE-host",
            "sub/.riftpipe-state",
            "sub/.RiftPipe-state",
            ".foo.riftpipe-tmp",
            ".foo.riftpipe-tmp.123",
            "sub/.Bar.RIFTPIPE-TMP.456",
            "invites",
            "invites/abc.rec",
            "INVITES",
            "INVITES/a.rec",
            "C:evil.txt",
            "C:/evil.txt",
            "d:file",
            "a//b",
            "a/",
        ] {
            assert!(!is_safe_pickup_path(bad), "expected unsafe path: {bad:?}");
            let mut env = base_dir_envelope(&inv);
            env.files = vec![(bad.into(), b"x".to_vec())];
            assert!(
                matches!(
                    sign_pickup_envelope(env, &host, &keys, &inv),
                    Err(PickupError::InvalidPath(_))
                ),
                "expected InvalidPath for {bad:?}"
            );
        }

        // Duplicate paths rejected.
        let mut dup_env = base_dir_envelope(&inv);
        dup_env.files = vec![("a.txt".into(), b"1".to_vec()), ("a.txt".into(), b"2".to_vec())];
        assert!(matches!(
            sign_pickup_envelope(dup_env, &host, &keys, &inv),
            Err(PickupError::InvalidPath(_))
        ));

        // PickupTargetKind::File with mismatched filename rejected.
        let mut mismatch_env = base_dir_envelope(&inv);
        mismatch_env.target_kind = PickupTargetKind::File { name: "expected.txt".into() };
        mismatch_env.files = vec![("other.txt".into(), b"x".to_vec())];
        assert!(matches!(
            sign_pickup_envelope(mismatch_env, &host, &keys, &inv),
            Err(PickupError::InvalidPath(_))
        ));

        // PickupTargetKind::File with multiple files rejected.
        let mut multi_env = base_dir_envelope(&inv);
        multi_env.target_kind = PickupTargetKind::File { name: "README.md".into() };
        assert!(matches!(
            sign_pickup_envelope(multi_env, &host, &keys, &inv),
            Err(PickupError::InvalidPath(_))
        ));

        // PickupTargetKind::File with slash in name rejected.
        let mut nested_name_env = base_dir_envelope(&inv);
        nested_name_env.target_kind = PickupTargetKind::File { name: "sub/a.txt".into() };
        nested_name_env.files = vec![("sub/a.txt".into(), b"x".to_vec())];
        assert!(matches!(
            sign_pickup_envelope(nested_name_env, &host, &keys, &inv),
            Err(PickupError::InvalidPath(_))
        ));

        // Same path appearing in both env.files and env.blobs rejected.
        let (manifest, _) = sample_manifest_and_chunks();
        let mut overlap_env = base_dir_envelope(&inv);
        overlap_env.files = vec![("dup.bin".into(), b"small".to_vec())];
        overlap_env.blobs = vec![PickupBlobEntry {
            path: "dup.bin".into(),
            blinded_blob_id: keys.blinded_blob_id(&manifest.file_hash),
            manifest: manifest.clone(),
        }];
        assert!(matches!(
            sign_pickup_envelope(overlap_env, &host, &keys, &inv),
            Err(PickupError::InvalidPath(_))
        ));

        // PickupTargetKind::File with 0 entries rejected.
        let mut empty_file_env = base_dir_envelope(&inv);
        empty_file_env.target_kind = PickupTargetKind::File { name: "only.txt".into() };
        empty_file_env.files.clear();
        empty_file_env.blobs.clear();
        assert!(matches!(
            sign_pickup_envelope(empty_file_env, &host, &keys, &inv),
            Err(PickupError::InvalidPath(_))
        ));

        // PickupTargetKind::File with 1 file + 1 blob rejected.
        let mut file_and_blob_env = base_dir_envelope(&inv);
        file_and_blob_env.target_kind = PickupTargetKind::File { name: "only.txt".into() };
        file_and_blob_env.files = vec![("only.txt".into(), b"x".to_vec())];
        file_and_blob_env.blobs = vec![PickupBlobEntry {
            path: "extra.bin".into(),
            blinded_blob_id: keys.blinded_blob_id(&manifest.file_hash),
            manifest: manifest.clone(),
        }];
        assert!(matches!(
            sign_pickup_envelope(file_and_blob_env, &host, &keys, &inv),
            Err(PickupError::InvalidPath(_))
        ));

        // PickupTargetKind::File with mismatched blobs[0].path rejected.
        let mut mismatched_blob_env = base_dir_envelope(&inv);
        mismatched_blob_env.target_kind = PickupTargetKind::File { name: "expected.bin".into() };
        mismatched_blob_env.files.clear();
        mismatched_blob_env.blobs = vec![PickupBlobEntry {
            path: "other.bin".into(),
            blinded_blob_id: keys.blinded_blob_id(&manifest.file_hash),
            manifest,
        }];
        assert!(matches!(
            sign_pickup_envelope(mismatched_blob_env, &host, &keys, &inv),
            Err(PickupError::InvalidPath(_))
        ));
    }

    #[test]
    fn rejects_blob_entry_tampering_and_envelope_header_mismatches() {
        let inv = sample_invite();
        let keys = PickupKeys::derive(&inv);
        let host = sample_host_key();
        let now_ms = inv.expires_ms - 1_000;
        let (manifest, _) = sample_manifest_and_chunks();

        // Blinded blob ID mismatch -> BlobManifestMismatch.
        let mut bad_blinded_env = base_dir_envelope(&inv);
        let mut wrong_blinded = keys.blinded_blob_id(&manifest.file_hash);
        wrong_blinded[0] ^= 0x01;
        bad_blinded_env.blobs.push(PickupBlobEntry {
            path: "assets/video.bin".into(),
            blinded_blob_id: wrong_blinded,
            manifest: manifest.clone(),
        });
        assert!(matches!(
            sign_pickup_envelope(bad_blinded_env.clone(), &host, &keys, &inv),
            Err(PickupError::BlobManifestMismatch(_))
        ));
        assert!(matches!(
            verify_pickup_envelope(&bad_blinded_env, &keys, &inv, now_ms),
            Err(PickupError::BlobManifestMismatch(_))
        ));

        // Invalid BlobManifest (empty blob) -> BlobManifestMismatch.
        let mut bad_manifest = manifest;
        bad_manifest.total_len = 0;
        bad_manifest.chunk_hashes.clear();
        let mut invalid_manifest_env = base_dir_envelope(&inv);
        invalid_manifest_env.blobs.push(PickupBlobEntry {
            path: "assets/empty.bin".into(),
            blinded_blob_id: keys.blinded_blob_id(&bad_manifest.file_hash),
            manifest: bad_manifest,
        });
        assert!(matches!(
            sign_pickup_envelope(invalid_manifest_env.clone(), &host, &keys, &inv),
            Err(PickupError::BlobManifestMismatch(_))
        ));
        assert!(matches!(
            verify_pickup_envelope(&invalid_manifest_env, &keys, &inv, now_ms),
            Err(PickupError::BlobManifestMismatch(_))
        ));

        // UnsupportedVersion -> UnsupportedVersion(2).
        let mut bad_ver = sign_pickup_envelope(base_dir_envelope(&inv), &host, &keys, &inv).unwrap();
        bad_ver.version = PICKUP_ENVELOPE_VERSION + 1;
        assert_eq!(
            verify_pickup_envelope(&bad_ver, &keys, &inv, now_ms),
            Err(PickupError::UnsupportedVersion(PICKUP_ENVELOPE_VERSION + 1))
        );
        let sealed_bad_ver = seal_pickup_envelope(&bad_ver, &inv, &keys, &sample_nonce(30)).unwrap();
        assert_eq!(
            open_pickup_envelope(&sealed_bad_ver, &inv, &keys, now_ms),
            Err(PickupError::UnsupportedVersion(PICKUP_ENVELOPE_VERSION + 1))
        );

        // BoardMismatch on sign and verify.
        let mut bad_board = base_dir_envelope(&inv);
        bad_board.board_id[0] ^= 0xFF;
        assert_eq!(
            sign_pickup_envelope(bad_board.clone(), &host, &keys, &inv),
            Err(PickupError::BoardMismatch)
        );
        assert_eq!(
            verify_pickup_envelope(&bad_board, &keys, &inv, now_ms),
            Err(PickupError::BoardMismatch)
        );

        // ExpiryMismatch on sign and verify.
        let mut bad_exp = base_dir_envelope(&inv);
        bad_exp.expires_at_ms += 1;
        assert_eq!(
            sign_pickup_envelope(bad_exp.clone(), &host, &keys, &inv),
            Err(PickupError::ExpiryMismatch)
        );
        assert_eq!(
            verify_pickup_envelope(&bad_exp, &keys, &inv, now_ms),
            Err(PickupError::ExpiryMismatch)
        );
    }

    #[test]
    fn blob_chunk_roundtrip_and_aad_swap_rejection() {
        let inv1 = sample_invite();
        let keys1 = PickupKeys::derive(&inv1);
        let mut inv2 = inv1;
        inv2.key[0] ^= 0xFF;
        let keys2 = PickupKeys::derive(&inv2);

        let (manifest1, chunks1) = sample_manifest_and_chunks();
        let ct0 = seal_pickup_blob_chunk(&chunks1[0], &manifest1, 0, &keys1, &sample_nonce(20))
            .expect("seal chunk 0");
        let ct1 = seal_pickup_blob_chunk(&chunks1[1], &manifest1, 1, &keys1, &sample_nonce(21))
            .expect("seal chunk 1");

        assert_eq!(open_pickup_blob_chunk(&ct0, &manifest1, 0, &keys1).unwrap(), chunks1[0]);
        assert_eq!(open_pickup_blob_chunk(&ct1, &manifest1, 1, &keys1).unwrap(), chunks1[1]);

        // Moving chunk 0 ciphertext into chunk 1 fails AAD check.
        assert_eq!(
            open_pickup_blob_chunk(&ct0, &manifest1, 1, &keys1),
            Err(PickupError::DecryptFailed)
        );
        // Swapping into another pickup fails key + AAD check.
        assert_eq!(
            open_pickup_blob_chunk(&ct0, &manifest1, 0, &keys2),
            Err(PickupError::DecryptFailed)
        );
        // Swapping into another blob manifest fails AAD check.
        let mut manifest2 = manifest1.clone();
        manifest2.file_hash[0] ^= 1;
        assert_eq!(
            open_pickup_blob_chunk(&ct0, &manifest2, 0, &keys1),
            Err(PickupError::DecryptFailed)
        );
    }

    #[test]
    fn offline_invite_url_format_parse_and_ssrf_defenses() {
        let inv = sample_invite();

        let url = format_offline_invite_url("https://sync.example.com/", &inv, false).unwrap();
        assert_eq!(url, format!("https://sync.example.com/#{}", inv.encode()));
        assert_eq!(InviteLink::parse(&url), Some(inv));
        assert_eq!(
            extract_invite_server_url(&url, false).unwrap(),
            Some("https://sync.example.com".to_string())
        );

        // Bare invite and `#inv1...` return None.
        assert_eq!(extract_invite_server_url(&inv.encode(), false).unwrap(), None);
        assert_eq!(
            extract_invite_server_url(&format!("#{}", inv.encode()), false).unwrap(),
            None
        );

        // Disallowed URLs fail closed when allow_dev = false.
        for bad in [
            "http://example.com",
            "https://169.254.169.254",
            "https://127.0.0.1",
            "http://127.0.0.1:8080",
            "https://user@sync.example.com",
            "https://sync.example.com/?q=1",
            "https://sync.example.com/#foo",
        ] {
            assert!(matches!(
                format_offline_invite_url(bad, &inv, false),
                Err(PickupError::InvalidServerUrl(_))
            ));
            let raw = format!("{bad}/#{}", inv.encode());
            assert!(matches!(
                extract_invite_server_url(&raw, false),
                Err(PickupError::InvalidServerUrl(_))
            ));
        }

        // Double `#` fails closed in extract_invite_server_url (both allow_dev modes).
        let double_hash = format!("https://sync.example.com/#foo#{}", inv.encode());
        assert!(matches!(
            extract_invite_server_url(&double_hash, false),
            Err(PickupError::InvalidServerUrl(_))
        ));
        assert!(matches!(
            extract_invite_server_url(&double_hash, true),
            Err(PickupError::InvalidServerUrl(_))
        ));

        // Plaintext non-loopback HTTP is rejected even when allow_dev = true.
        assert!(matches!(
            format_offline_invite_url("http://example.com", &inv, true),
            Err(PickupError::InvalidServerUrl(_))
        ));
        assert!(matches!(
            extract_invite_server_url(&format!("http://example.com/#{}", inv.encode()), true),
            Err(PickupError::InvalidServerUrl(_))
        ));

        // Loopback HTTP is accepted when allow_dev = true.
        let dev_url = format_offline_invite_url("http://127.0.0.1:8080", &inv, true).unwrap();
        assert_eq!(InviteLink::parse(&dev_url), Some(inv));
        assert_eq!(
            extract_invite_server_url(&dev_url, true).unwrap(),
            Some("http://127.0.0.1:8080".to_string())
        );
    }
}
