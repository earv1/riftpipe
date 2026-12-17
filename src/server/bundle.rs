//! Encrypted board bundles, metadata, server identity, and public head writer.
//!
//! All private server objects are serialized with `postcard`, compressed with
//! `zstd` (level 3), and sealed under the `RPB1` envelope (`XChaCha20-Poly1305`
//! with per-object BLAKE3 subkeys derived from `SERVER_STORAGE_KEY` and
//! `object_name` bound in both key derivation and AAD).

use std::fmt;
use std::io::Read;
use std::collections::BTreeMap;

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{Key, KeyInit, XChaCha20Poly1305, XNonce};
use data_encoding::{BASE64URL, BASE64URL_NOPAD, HEXLOWER, HEXLOWER_PERMISSIVE};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use riftpipe_core::crypto::BoardSecret;
use riftpipe_core::epoch::EpochAnnounce;
use riftpipe_core::head;
use riftpipe_core::identity::{DeviceId, DeviceKey, TrustEntry};
use riftpipe_core::keywrap::ClientEncKey;
use riftpipe_core::onboard::JoinRequest;
use riftpipe_core::sync::DurablePath;

use crate::server::storage::{Storage, StorageError};

pub const RPB1_MAGIC: &[u8; 4] = b"RPB1";
pub const FORMAT_V1: u32 = 1;

pub const MAX_META_COMPRESSED: usize = 256 * 1024;
pub const MAX_META_DECODED: usize = 1024 * 1024;
pub const MAX_BUNDLE_COMPRESSED: usize = 64 * 1024 * 1024;
pub const MAX_BUNDLE_DECODED: usize = 256 * 1024 * 1024;
pub const MAX_IDENTITY_COMPRESSED: usize = 16 * 1024;
pub const MAX_IDENTITY_DECODED: usize = 64 * 1024;
pub const MAX_REGISTRY_COMPRESSED: usize = 4 * 1024 * 1024;
pub const MAX_REGISTRY_DECODED: usize = 16 * 1024 * 1024;

pub const REQUEST_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1000;
pub const MAX_PENDING_REQUESTS: usize = 64;

pub const IDENTITY_KEY: &str = "server/identity.enc";
pub const REGISTRY_KEY: &str = "server/boards.enc";

const NONCE_LEN: usize = 24;
const TAG_LEN: usize = 16;
const SUBKEY_CONTEXT: &str = "riftpipe-server-storage-v1";

pub fn meta_key(topic: &[u8; 32]) -> String {
    format!("meta/{}.rpm", HEXLOWER.encode(topic))
}

pub fn bundle_key(topic: &[u8; 32]) -> String {
    format!("bundles/{}.rpb", HEXLOWER.encode(topic))
}

pub fn head_key(board: &BoardSecret) -> String {
    format!("heads/{}", head::head_id_hex(board))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BundleError {
    Storage(StorageError),
    Crypto(String),
    Codec(String),
    TooLarge,
    Rollback(String),
    Invalid(String),
    Conflict(String),
}

impl fmt::Display for BundleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(e) => write!(f, "{e}"),
            Self::Crypto(msg) => write!(f, "storage crypto error: {msg}"),
            Self::Codec(msg) => write!(f, "bundle codec error: {msg}"),
            Self::TooLarge => write!(f, "bundle exceeds size limit"),
            Self::Rollback(msg) => write!(f, "rollback detected: {msg}"),
            Self::Invalid(msg) => write!(f, "invalid bundle/metadata: {msg}"),
            Self::Conflict(msg) => write!(f, "concurrent update conflict: {msg}"),
        }
    }
}

impl std::error::Error for BundleError {}

impl From<StorageError> for BundleError {
    fn from(err: StorageError) -> Self {
        match err {
            StorageError::TooLarge => Self::TooLarge,
            other => Self::Storage(other),
        }
    }
}

/// Root encryption keys for sealing and opening private `RPB1` server objects.
#[derive(Clone)]
pub struct StorageCrypto {
    primary: [u8; 32],
    prev: Option<[u8; 32]>,
}

impl fmt::Debug for StorageCrypto {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StorageCrypto")
            .field("primary", &"[REDACTED]")
            .field("has_prev", &self.prev.is_some())
            .finish()
    }
}

impl StorageCrypto {
    pub fn new(primary: [u8; 32], prev: Option<[u8; 32]>) -> Self {
        Self { primary, prev }
    }

    /// Load mandatory `SERVER_STORAGE_KEY` and optional `SERVER_STORAGE_KEY_PREV`
    /// from process environment variables. Fails closed if missing or malformed.
    pub fn from_env() -> Result<Self, String> {
        let raw_primary = std::env::var("SERVER_STORAGE_KEY")
            .map_err(|_| "SERVER_STORAGE_KEY is required".to_string())?;
        let primary = parse_key_32(&raw_primary, "SERVER_STORAGE_KEY")?;

        let prev = match std::env::var("SERVER_STORAGE_KEY_PREV") {
            Ok(raw) if !raw.trim().is_empty() => {
                Some(parse_key_32(&raw, "SERVER_STORAGE_KEY_PREV")?)
            }
            Ok(_) => {
                return Err("SERVER_STORAGE_KEY_PREV is set but empty".to_string());
            }
            Err(std::env::VarError::NotPresent) => None,
            Err(e) => return Err(format!("invalid SERVER_STORAGE_KEY_PREV: {e}")),
        };

        Ok(Self { primary, prev })
    }

    fn object_key(root: &[u8; 32], object_name: &str) -> [u8; 32] {
        let input = postcard::to_allocvec(&(SUBKEY_CONTEXT, object_name))
            .expect("postcard encode object key input");
        *blake3::keyed_hash(root, &input).as_bytes()
    }

    fn aad(object_name: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(RPB1_MAGIC.len() + object_name.len());
        out.extend_from_slice(RPB1_MAGIC);
        out.extend_from_slice(object_name.as_bytes());
        out
    }

    /// Encode with `postcard`, compress with `zstd` level 3, and AEAD-seal under `RPB1`.
    pub fn seal<T: Serialize>(
        &self,
        object_name: &str,
        body: &T,
        max_decoded: usize,
    ) -> Result<Vec<u8>, BundleError> {
        let raw = postcard::to_allocvec(body).map_err(|e| BundleError::Codec(e.to_string()))?;
        if raw.len() > max_decoded {
            return Err(BundleError::TooLarge);
        }
        let compressed =
            zstd::bulk::compress(&raw, 3).map_err(|e| BundleError::Codec(e.to_string()))?;

        let subkey = Self::object_key(&self.primary, object_name);
        let nonce: [u8; NONCE_LEN] = rand::random();
        let aad = Self::aad(object_name);
        let ct = XChaCha20Poly1305::new(&Key::from(subkey))
            .encrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: &compressed,
                    aad: &aad,
                },
            )
            .map_err(|_| BundleError::Crypto("AEAD seal failed".to_string()))?;

        let mut out = Vec::with_capacity(RPB1_MAGIC.len() + NONCE_LEN + ct.len());
        out.extend_from_slice(RPB1_MAGIC);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    /// Decrypt `RPB1` under `primary` (falling back to `SERVER_STORAGE_KEY_PREV`),
    /// decompress with a streaming cap of `max_decoded` bytes, and decode `postcard`.
    pub fn open<T: DeserializeOwned>(
        &self,
        object_name: &str,
        framed: &[u8],
        max_decoded: usize,
    ) -> Result<T, BundleError> {
        if framed.len() < RPB1_MAGIC.len() + NONCE_LEN + TAG_LEN {
            return Err(BundleError::Crypto("truncated RPB1 envelope".to_string()));
        }
        if &framed[..RPB1_MAGIC.len()] != RPB1_MAGIC {
            return Err(BundleError::Crypto("invalid RPB1 magic".to_string()));
        }
        let nonce_bytes = &framed[RPB1_MAGIC.len()..RPB1_MAGIC.len() + NONCE_LEN];
        let nonce = XNonce::try_from(nonce_bytes)
            .map_err(|_| BundleError::Crypto("invalid nonce".to_string()))?;
        let ct = &framed[RPB1_MAGIC.len() + NONCE_LEN..];
        let aad = Self::aad(object_name);

        let compressed = self
            .decrypt_with_root(&self.primary, object_name, &nonce, ct, &aad)
            .or_else(|primary_err| {
                if let Some(prev) = &self.prev {
                    self.decrypt_with_root(prev, object_name, &nonce, ct, &aad)
                } else {
                    Err(primary_err)
                }
            })?;

        let decoder = zstd::stream::read::Decoder::new(compressed.as_slice())
            .map_err(|e| BundleError::Codec(e.to_string()))?;
        let mut limited = decoder.take((max_decoded as u64).saturating_add(1));
        let mut decoded = Vec::new();
        limited
            .read_to_end(&mut decoded)
            .map_err(|e| BundleError::Codec(e.to_string()))?;
        if decoded.len() > max_decoded {
            return Err(BundleError::TooLarge);
        }

        postcard::from_bytes(&decoded).map_err(|e| BundleError::Codec(e.to_string()))
    }

    fn decrypt_with_root(
        &self,
        root: &[u8; 32],
        object_name: &str,
        nonce: &XNonce,
        ct: &[u8],
        aad: &[u8],
    ) -> Result<Vec<u8>, BundleError> {
        let subkey = Self::object_key(root, object_name);
        XChaCha20Poly1305::new(&Key::from(subkey))
            .decrypt(nonce, Payload { msg: ct, aad })
            .map_err(|_| BundleError::Crypto("AEAD authentication failed".to_string()))
    }
}

fn parse_key_32(raw: &str, name: &str) -> Result<[u8; 32], String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{name} must not be empty"));
    }
    let decoded = if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        HEXLOWER_PERMISSIVE
            .decode(trimmed.as_bytes())
            .map_err(|e| format!("{name} invalid hex: {e}"))?
    } else if let Ok(bytes) = BASE64URL_NOPAD.decode(trimmed.as_bytes()) {
        bytes
    } else if let Ok(bytes) = BASE64URL.decode(trimmed.as_bytes()) {
        bytes
    } else {
        return Err(format!(
            "{name} must be 32 bytes encoded as 64-char hex or base64url"
        ));
    };
    <[u8; 32]>::try_from(decoded.as_slice())
        .map_err(|_| format!("{name} must decode to exactly 32 bytes"))
}

/// Persistent cryptographic identity of the server (`server/identity.enc`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerIdentityV1 {
    pub format: u32,
    pub device_seed: [u8; 32],
    pub endpoint_seed: [u8; 32],
    pub enc_seed: [u8; 32],
}

impl ServerIdentityV1 {
    pub fn generate() -> Self {
        let device_seed: [u8; 32] = rand::random();
        let endpoint_seed: [u8; 32] = rand::random();
        // `EpochBook::new` and `JoinRequest::create` derive `ClientEncKey` from
        // `device_key.seed()`, so storing `enc_seed = device_seed` keeps the
        // persistent X25519 key consistent with `core::epoch` while preserving
        // the v1 wire schema.
        let enc_seed = device_seed;
        Self {
            format: FORMAT_V1,
            device_seed,
            endpoint_seed,
            enc_seed,
        }
    }

    pub fn device_key(&self) -> DeviceKey {
        DeviceKey::from_seed(&self.device_seed)
    }

    pub fn endpoint_secret_key(&self) -> iroh::SecretKey {
        iroh::SecretKey::from_bytes(&self.endpoint_seed)
    }

    pub fn enc_key(&self) -> ClientEncKey {
        ClientEncKey::from_seed(&self.enc_seed)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrolledBoard {
    pub board: BoardSecret,
    pub host_addr: Vec<u8>,
    pub enrolled_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardRegistryV1 {
    pub format: u32,
    pub boards: BTreeMap<[u8; 32], EnrolledBoard>,
}

impl Default for BoardRegistryV1 {
    fn default() -> Self {
        Self {
            format: FORMAT_V1,
            boards: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BoardMetaV1 {
    pub format: u32,
    pub topic: [u8; 32],
    pub meta_gen: u64,
    pub min_bundle_gen: u64,
    pub claimed: bool,
    pub auth_caught_up: bool,
    pub seed_device_id: Option<DeviceId>,
    pub last_member_wake_ms: u64,
    pub last_link_wake_ms: u64,
    pub trust: Vec<TrustEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BoardBundleV1 {
    pub format: u32,
    pub topic: [u8; 32],
    pub bundle_gen: u64,
    pub board: BoardSecret,
    pub claimed: bool,
    pub auth_caught_up: bool,
    pub inbox_overflow: bool,
    pub durable_paths: Vec<DurablePath>,
    pub files: Vec<(String, Vec<u8>)>,
    pub trust: Vec<TrustEntry>,
    pub epochs: Vec<EpochAnnounce>,
    pub pending_requests: Vec<(JoinRequest, u64)>,
    pub peers: Vec<u8>,
}

/// Load `server/identity.enc`, or atomically create it on first boot with
/// `If-None-Match: *` (re-GETting the winner's object on `PreconditionFailed`).
pub async fn load_or_create_identity(
    storage: &dyn Storage,
    crypto: &StorageCrypto,
) -> Result<(ServerIdentityV1, String), BundleError> {
    match storage.get(IDENTITY_KEY, MAX_IDENTITY_COMPRESSED).await {
        Ok(obj) => {
            let id: ServerIdentityV1 =
                crypto.open(IDENTITY_KEY, &obj.bytes, MAX_IDENTITY_DECODED)?;
            validate_identity(&id)?;
            Ok((id, obj.etag))
        }
        Err(StorageError::NotFound) => {
            let id = ServerIdentityV1::generate();
            let sealed = crypto.seal(IDENTITY_KEY, &id, MAX_IDENTITY_DECODED)?;
            match storage.put_if_absent(IDENTITY_KEY, sealed).await {
                Ok(etag) => Ok((id, etag)),
                Err(StorageError::PreconditionFailed) => {
                    let obj = storage.get(IDENTITY_KEY, MAX_IDENTITY_COMPRESSED).await?;
                    let winner: ServerIdentityV1 =
                        crypto.open(IDENTITY_KEY, &obj.bytes, MAX_IDENTITY_DECODED)?;
                    validate_identity(&winner)?;
                    Ok((winner, obj.etag))
                }
                Err(e) => Err(BundleError::from(e)),
            }
        }
        Err(e) => Err(BundleError::from(e)),
    }
}

fn validate_identity(id: &ServerIdentityV1) -> Result<(), BundleError> {
    if id.format != FORMAT_V1 {
        return Err(BundleError::Invalid(format!(
            "unsupported identity format {}",
            id.format
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::storage::LocalDirStorage;

    fn test_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "riftpipe-bundle-test-{name}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rpb1_round_trip_and_wrong_key_rejected() {
        let crypto = StorageCrypto::new([0x11; 32], None);
        let wrong = StorageCrypto::new([0x22; 32], None);

        let id = ServerIdentityV1::generate();
        let sealed = crypto
            .seal(IDENTITY_KEY, &id, MAX_IDENTITY_DECODED)
            .expect("seal");
        assert_eq!(&sealed[..4], RPB1_MAGIC);

        let opened: ServerIdentityV1 = crypto
            .open(IDENTITY_KEY, &sealed, MAX_IDENTITY_DECODED)
            .expect("open");
        assert_eq!(opened, id);

        let err = wrong
            .open::<ServerIdentityV1>(IDENTITY_KEY, &sealed, MAX_IDENTITY_DECODED)
            .unwrap_err();
        assert!(matches!(err, BundleError::Crypto(_)));
    }

    #[test]
    fn rpb1_key_rotation_opens_prev_and_reseals_with_primary() {
        let old_key = [0x33; 32];
        let new_key = [0x44; 32];
        let old_crypto = StorageCrypto::new(old_key, None);
        let rotated_crypto = StorageCrypto::new(new_key, Some(old_key));
        let new_only_crypto = StorageCrypto::new(new_key, None);

        let id = ServerIdentityV1::generate();
        let sealed_old = old_crypto
            .seal(IDENTITY_KEY, &id, MAX_IDENTITY_DECODED)
            .expect("seal old");

        let opened: ServerIdentityV1 = rotated_crypto
            .open(IDENTITY_KEY, &sealed_old, MAX_IDENTITY_DECODED)
            .expect("open via prev");
        assert_eq!(opened, id);

        let resealed = rotated_crypto
            .seal(IDENTITY_KEY, &opened, MAX_IDENTITY_DECODED)
            .expect("reseal under primary");
        let reopened: ServerIdentityV1 = new_only_crypto
            .open(IDENTITY_KEY, &resealed, MAX_IDENTITY_DECODED)
            .expect("open with new primary only");
        assert_eq!(reopened, id);
    }

    #[test]
    fn rpb1_cross_object_swap_aad_fails() {
        let crypto = StorageCrypto::new([0x55; 32], None);
        let meta = BoardMetaV1 {
            format: FORMAT_V1,
            topic: [0xaa; 32],
            meta_gen: 1,
            min_bundle_gen: 0,
            claimed: true,
            auth_caught_up: true,
            seed_device_id: None,
            last_member_wake_ms: 100,
            last_link_wake_ms: 0,
            trust: Vec::new(),
        };
        let key_a = meta_key(&[0xaa; 32]);
        let key_b = meta_key(&[0xbb; 32]);

        let sealed = crypto
            .seal(&key_a, &meta, MAX_META_DECODED)
            .expect("seal A");
        let err = crypto
            .open::<BoardMetaV1>(&key_b, &sealed, MAX_META_DECODED)
            .unwrap_err();
        assert!(matches!(err, BundleError::Crypto(_)));
    }

    #[test]
    fn rpb1_zstd_bomb_rejected_before_unbounded_alloc() {
        let crypto = StorageCrypto::new([0x66; 32], None);
        // Compress a 256 KiB payload of zeros (compresses to a few dozen bytes),
        // then open with a small max_decoded cap.
        let payload = vec![0u8; 256 * 1024];
        let sealed = crypto
            .seal("meta/test.rpm", &payload, 512 * 1024)
            .expect("seal");
        assert!(sealed.len() < 1024, "zstd should compress zeros tightly");

        let err = crypto
            .open::<Vec<u8>>("meta/test.rpm", &sealed, 4096)
            .unwrap_err();
        assert_eq!(err, BundleError::TooLarge);
    }

    #[test]
    fn env_key_parsing_hex_base64url_and_fail_closed() {
        let hex_key = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let raw = parse_key_32(hex_key, "TEST").expect("hex");
        let b64 = BASE64URL_NOPAD.encode(&raw);
        let raw2 = parse_key_32(&b64, "TEST").expect("base64url");
        assert_eq!(raw, raw2);

        assert!(parse_key_32("", "TEST").is_err());
        assert!(parse_key_32("abcd", "TEST").is_err());
        assert!(parse_key_32(&"zz".repeat(32), "TEST").is_err());
    }

    #[tokio::test]
    async fn load_or_create_identity_is_idempotent() {
        let dir = test_dir("identity");
        let storage = LocalDirStorage::new(&dir).unwrap();
        let crypto = StorageCrypto::new([0x77; 32], None);

        let (id1, etag1) = load_or_create_identity(&storage, &crypto).await.unwrap();
        let (id2, etag2) = load_or_create_identity(&storage, &crypto).await.unwrap();
        assert_eq!(id1, id2);
        assert_eq!(etag1, etag2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
