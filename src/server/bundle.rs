//! Encrypted board bundles, metadata, server identity, and public head writer.
//!
//! All private server objects are serialized with `postcard`, compressed with
//! `zstd` (level 3), and sealed under the `RPB1` envelope (`XChaCha20-Poly1305`
//! with per-object BLAKE3 subkeys derived from `SERVER_STORAGE_KEY` and
//! `object_name` bound in both key derivation and AAD).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use data_encoding::{BASE64URL, BASE64URL_NOPAD, HEXLOWER, HEXLOWER_PERMISSIVE};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use riftpipe_core::security::crypto::BoardSecret;
use riftpipe_core::security::epoch::{board_mode, epoch_id, EpochAnnounce, EpochBook};
use riftpipe_core::sync::head;
use riftpipe_core::security::identity::{BoardBinding, DeviceId, DeviceKey, TrustEntry, TrustLog};
use riftpipe_core::security::keywrap::{open_epoch, ClientEncKey};
use riftpipe_core::security::onboard::{is_canonical_name, JoinRequest};
use riftpipe_core::network::reconnect::{PeerBook, PEER_BOOK_CAP};
use riftpipe_core::sync::{is_wal_path, DurableKind, DurablePath, SyncMsg, Syncer};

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
impl Zeroize for StorageCrypto {
    fn zeroize(&mut self) {
        self.primary.zeroize();
        if let Some(prev) = &mut self.prev {
            prev.zeroize();
        }
    }
}

impl Drop for StorageCrypto {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl ZeroizeOnDrop for StorageCrypto {}

impl StorageCrypto {
    pub fn new(primary: [u8; 32], prev: Option<[u8; 32]>) -> Self {
        Self { primary, prev }
    }

    /// Load mandatory `SERVER_STORAGE_KEY` and optional `SERVER_STORAGE_KEY_PREV`
    /// from process environment variables. Fails closed if missing or malformed.
    pub fn from_env() -> Result<Self, String> {
        let raw_primary = Zeroizing::new(
            std::env::var("SERVER_STORAGE_KEY")
                .map_err(|_| "SERVER_STORAGE_KEY is required".to_string())?,
        );
        let primary = parse_key_32(&raw_primary, "SERVER_STORAGE_KEY")?;

        let prev = match std::env::var("SERVER_STORAGE_KEY_PREV") {
            Ok(raw) if !raw.trim().is_empty() => {
                let raw = Zeroizing::new(raw);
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

    fn object_key(root: &[u8; 32], object_name: &str) -> Zeroizing<[u8; 32]> {
        let input = postcard::to_allocvec(&(SUBKEY_CONTEXT, object_name))
            .expect("postcard encode object key input");
        Zeroizing::new(*blake3::keyed_hash(root, &input).as_bytes())
    }

    fn aad(object_name: &str) -> Vec<u8> {
        let mut out = Vec::with_capacity(RPB1_MAGIC.len() + object_name.len());
        out.extend_from_slice(RPB1_MAGIC);
        out.extend_from_slice(object_name.as_bytes());
        out
    }

    /// Encode with `postcard`, compress with `zstd` level 3, and AEAD-seal under `RPB1`,
    /// enforcing both `max_decoded` (uncompressed postcard) and `max_compressed` (sealed `RPB1`).
    pub fn seal<T: Serialize>(
        &self,
        object_name: &str,
        body: &T,
        max_decoded: usize,
        max_compressed: usize,
    ) -> Result<Vec<u8>, BundleError> {
        let raw = Zeroizing::new(
            postcard::to_allocvec(body).map_err(|e| BundleError::Codec(e.to_string()))?,
        );
        if raw.len() > max_decoded {
            return Err(BundleError::TooLarge);
        }
        let compressed = Zeroizing::new(
            zstd::bulk::compress(&raw, 3).map_err(|e| BundleError::Codec(e.to_string()))?,
        );
        let expected_len = RPB1_MAGIC
            .len()
            .saturating_add(NONCE_LEN)
            .saturating_add(compressed.len())
            .saturating_add(TAG_LEN);
        if expected_len > max_compressed {
            return Err(BundleError::TooLarge);
        }

        let subkey = Self::object_key(&self.primary, object_name);
        let nonce: [u8; NONCE_LEN] = rand::random();
        let aad = Self::aad(object_name);
        let cipher = XChaCha20Poly1305::new_from_slice(subkey.as_ref())
            .map_err(|_| BundleError::Crypto("invalid AEAD subkey".to_string()))?;
        let ct = cipher
            .encrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: compressed.as_slice(),
                    aad: &aad,
                },
            )
            .map_err(|_| BundleError::Crypto("AEAD seal failed".to_string()))?;

        let mut out = Vec::with_capacity(RPB1_MAGIC.len() + NONCE_LEN + ct.len());
        out.extend_from_slice(RPB1_MAGIC);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);
        if out.len() > max_compressed {
            return Err(BundleError::TooLarge);
        }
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

        let compressed = Zeroizing::new(
            self.decrypt_with_root(&self.primary, object_name, &nonce, ct, &aad)
                .or_else(|primary_err| {
                    if let Some(prev) = &self.prev {
                        self.decrypt_with_root(prev, object_name, &nonce, ct, &aad)
                    } else {
                        Err(primary_err)
                    }
                })?,
        );

        let decoder = zstd::stream::read::Decoder::new(compressed.as_slice())
            .map_err(|e| BundleError::Codec(e.to_string()))?;
        let mut limited = decoder.take((max_decoded as u64).saturating_add(1));
        let mut decoded = Zeroizing::new(Vec::new());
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
        let cipher = XChaCha20Poly1305::new_from_slice(subkey.as_ref())
            .map_err(|_| BundleError::Crypto("invalid AEAD subkey".to_string()))?;
        cipher
            .decrypt(nonce, Payload { msg: ct, aad })
            .map_err(|_| BundleError::Crypto("AEAD authentication failed".to_string()))
    }
}

fn parse_key_32(raw: &str, name: &str) -> Result<[u8; 32], String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{name} must not be empty"));
    }
    let decoded = Zeroizing::new(
        if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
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
        },
    );
    <[u8; 32]>::try_from(decoded.as_slice())
        .map_err(|_| format!("{name} must decode to exactly 32 bytes"))
}

/// Persistent cryptographic identity of the server (`server/identity.enc`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerIdentityV1 {
    pub format: u32,
    pub device_seed: [u8; 32],
    pub endpoint_seed: [u8; 32],
    pub enc_seed: [u8; 32],
}

impl fmt::Debug for ServerIdentityV1 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerIdentityV1")
            .field("format", &self.format)
            .field("device_seed", &"[REDACTED]")
            .field("endpoint_seed", &"[REDACTED]")
            .field("enc_seed", &"[REDACTED]")
            .finish()
    }
}

impl Zeroize for ServerIdentityV1 {
    fn zeroize(&mut self) {
        self.device_seed.zeroize();
        self.endpoint_seed.zeroize();
        self.enc_seed.zeroize();
    }
}

impl Drop for ServerIdentityV1 {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl ZeroizeOnDrop for ServerIdentityV1 {}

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

fn zeroize_board_secret(board: &mut BoardSecret) {
    match board {
        BoardSecret::Legacy(secret) => secret.zeroize(),
        BoardSecret::CreatorBound { nonce, creator } => {
            nonce.zeroize();
            creator.zeroize();
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrolledBoard {
    pub board: BoardSecret,
    pub host_addr: Vec<u8>,
    pub enrolled_ms: u64,
}

impl fmt::Debug for EnrolledBoard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EnrolledBoard")
            .field("topic", &HEXLOWER.encode(&self.board.topic()))
            .field("board", &"[REDACTED]")
            .field("host_addr_len", &self.host_addr.len())
            .field("enrolled_ms", &self.enrolled_ms)
            .finish()
    }
}

impl Zeroize for EnrolledBoard {
    fn zeroize(&mut self) {
        zeroize_board_secret(&mut self.board);
    }
}

impl Drop for EnrolledBoard {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl ZeroizeOnDrop for EnrolledBoard {}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardRegistryV1 {
    pub format: u32,
    pub boards: BTreeMap<[u8; 32], EnrolledBoard>,
}

impl fmt::Debug for BoardRegistryV1 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoardRegistryV1")
            .field("format", &self.format)
            .field("board_count", &self.boards.len())
            .field("boards", &"[REDACTED]")
            .finish()
    }
}

impl ZeroizeOnDrop for BoardRegistryV1 {}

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

#[derive(Clone, Serialize, Deserialize)]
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

impl fmt::Debug for BoardBundleV1 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoardBundleV1")
            .field("format", &self.format)
            .field("topic", &HEXLOWER.encode(&self.topic))
            .field("bundle_gen", &self.bundle_gen)
            .field("board", &"[REDACTED]")
            .field("claimed", &self.claimed)
            .field("auth_caught_up", &self.auth_caught_up)
            .field("inbox_overflow", &self.inbox_overflow)
            .field("durable_paths_len", &self.durable_paths.len())
            .field("files_len", &self.files.len())
            .field("trust_len", &self.trust.len())
            .field("epochs_len", &self.epochs.len())
            .field("pending_requests_len", &self.pending_requests.len())
            .field("peers_len", &self.peers.len())
            .finish()
    }
}

impl Zeroize for BoardBundleV1 {
    fn zeroize(&mut self) {
        zeroize_board_secret(&mut self.board);
    }
}

impl Drop for BoardBundleV1 {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl ZeroizeOnDrop for BoardBundleV1 {}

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
            let sealed = crypto.seal(
                IDENTITY_KEY,
                &id,
                MAX_IDENTITY_DECODED,
                MAX_IDENTITY_COMPRESSED,
            )?;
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

pub const MAX_COMMIT_RETRIES: usize = 3;
pub const HEAD_CONTENT_TYPE: &str = "application/octet-stream";
pub const HEAD_CACHE_CONTROL: &str = "no-store";

fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn trust_entry_id(entry: &TrustEntry) -> [u8; 32] {
    *blake3::hash(&postcard::to_allocvec(entry).unwrap_or_default()).as_bytes()
}

fn announce_id(a: &EpochAnnounce) -> [u8; 32] {
    *blake3::hash(&a.sig).as_bytes()
}

fn union_trust(base: &[TrustEntry], extra: &[TrustEntry]) -> Vec<TrustEntry> {
    let mut out = Vec::with_capacity(base.len() + extra.len());
    let mut seen = HashSet::with_capacity(base.len() + extra.len());
    for entry in base.iter().chain(extra.iter()) {
        if seen.insert(trust_entry_id(entry)) {
            out.push(entry.clone());
        }
    }
    out
}

fn union_announces(base: &[EpochAnnounce], extra: &[EpochAnnounce]) -> Vec<EpochAnnounce> {
    let mut out = Vec::with_capacity(base.len() + extra.len());
    let mut seen = HashSet::with_capacity(base.len() + extra.len());
    for a in base.iter().chain(extra.iter()) {
        if seen.insert(announce_id(a)) {
            out.push(a.clone());
        }
    }
    out
}

pub(crate) fn verify_trust_log(
    board: &BoardSecret,
    entries: &[TrustEntry],
    allow_dev_urls: bool,
) -> Result<TrustLog, BundleError> {
    let mut trust = TrustLog::new();
    trust.set_board(BoardBinding::from_secret(board));
    trust.set_allow_dev_urls(allow_dev_urls);
    for entry in entries {
        trust.apply(entry.clone());
    }
    if entries.iter().any(|entry| !trust.holds(entry)) {
        return Err(BundleError::Invalid(
            "unverified or unapplied trust entry".to_string(),
        ));
    }
    Ok(trust)
}

fn verify_epochs_with_enc(
    epochs: &[EpochAnnounce],
    enc_key: &ClientEncKey,
) -> Result<(), BundleError> {
    let my_pub = enc_key.public();
    for announce in epochs {
        if !announce.verify_sig() {
            return Err(BundleError::Invalid(
                "invalid epoch announce signature".to_string(),
            ));
        }
        let mine: Vec<_> = announce
            .wraps
            .iter()
            .filter(|w| w.wrapped.recipient == my_pub)
            .map(|w| w.wrapped.clone())
            .collect();
        if !mine.is_empty() {
            match open_epoch(&mine, enc_key) {
                Some(k) if epoch_id(&k) == announce.id => {}
                _ => {
                    return Err(BundleError::Invalid(
                        "epoch wrap addressed to server failed to open or mismatched epoch id"
                            .to_string(),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn sanitize_pending_requests(
    requests: &[(JoinRequest, u64)],
    trust: &TrustLog,
    now_ms: u64,
) -> (Vec<(JoinRequest, u64)>, bool) {
    let mut by_device: HashMap<DeviceId, (JoinRequest, u64)> = HashMap::new();
    for (req, ts) in requests {
        if now_ms.saturating_sub(*ts) > REQUEST_TTL_MS {
            continue;
        }
        if !is_canonical_name(&req.name) || !req.verify() {
            continue;
        }
        if trust.is_authorized(&req.device_id) {
            continue;
        }
        match by_device.get_mut(&req.device_id) {
            Some(existing) if existing.1 >= *ts => {}
            Some(existing) => *existing = (req.clone(), *ts),
            None => {
                by_device.insert(req.device_id, (req.clone(), *ts));
            }
        }
    }
    let mut list: Vec<(JoinRequest, u64)> = by_device.into_values().collect();
    list.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.device_id.cmp(&b.0.device_id)));
    let overflowed = list.len() > MAX_PENDING_REQUESTS;
    if overflowed {
        // Keep the earliest 64 pending requests, matching TreePeer's bounded inbox.
        list.truncate(MAX_PENDING_REQUESTS);
    }
    (list, overflowed)
}

fn restore_syncer(durable_paths: &[DurablePath], files: &[(String, Vec<u8>)], now_ms: u64) -> Syncer {
    let mut syncer = Syncer::new("server");
    let file_map: HashMap<&str, &[u8]> = files.iter().map(|(p, b)| (p.as_str(), b.as_slice())).collect();
    for rec in durable_paths {
        if matches!(
            rec.kind,
            DurableKind::Text { .. } | DurableKind::TextReborn { .. }
        ) {
            let _ = syncer.import_committed_text(rec);
        } else {
            let file = file_map.get(rec.path.as_str()).copied();
            syncer.restore(rec.clone(), file, now_ms);
        }
    }
    for (path, bytes) in files {
        if is_wal_path(path) {
            syncer.wal_observe(path, &String::from_utf8_lossy(bytes));
        }
    }
    syncer
}

fn merge_syncers(local: &BoardBundleV1, remote: &BoardBundleV1, now_ms: u64) -> (Vec<DurablePath>, Vec<(String, Vec<u8>)>) {
    let mut s_local = restore_syncer(&local.durable_paths, &local.files, now_ms);
    let mut s_remote = restore_syncer(&remote.durable_paths, &remote.files, now_ms);

    let mut all_paths: BTreeSet<&str> = BTreeSet::new();
    for rec in local.durable_paths.iter().chain(remote.durable_paths.iter()) {
        if !is_wal_path(&rec.path) {
            all_paths.insert(rec.path.as_str());
        }
    }

    let mut to_local: Vec<SyncMsg> = Vec::new();
    let mut to_remote: Vec<SyncMsg> = Vec::new();
    for path in all_paths {
        to_local.extend(s_remote.current_path_reply(path));
        to_remote.extend(s_local.current_path_reply(path));
    }

    for _ in 0..4 {
        if to_local.is_empty() && to_remote.is_empty() {
            break;
        }
        let mut next_to_remote = Vec::new();
        for msg in std::mem::take(&mut to_local) {
            next_to_remote.extend(s_local.receive(msg).replies);
        }
        let mut next_to_local = Vec::new();
        for msg in std::mem::take(&mut to_remote) {
            next_to_local.extend(s_remote.receive(msg).replies);
        }
        to_remote = next_to_remote;
        to_local = next_to_local;
    }

    for (path, bytes) in &remote.files {
        if is_wal_path(path) {
            s_local.wal_observe(path, &String::from_utf8_lossy(bytes));
        }
    }

    (s_local.all_durable(), s_local.materialize_files())
}

fn merge_peer_books(topic: [u8; 32], local_bytes: &[u8], remote_bytes: &[u8]) -> Vec<u8> {
    let local_book = PeerBook::decode(topic, local_bytes);
    let remote_book = PeerBook::decode(topic, remote_bytes);

    let mut entries: HashMap<[u8; 32], (u64, Vec<u8>, usize)> = HashMap::new();
    let mut seq = 0usize;
    for (book, is_remote) in [(&remote_book, true), (&local_book, false)] {
        let seen = book.seen();
        for (idx, &id) in book.ids().iter().enumerate() {
            let s = seen.get(idx).copied().unwrap_or(0);
            let addr = book.addr(id).map(ToOwned::to_owned).unwrap_or_default();
            let order = seq;
            seq += 1;
            match entries.get_mut(&id) {
                Some((best_seen, best_addr, best_ord)) => {
                    if s > *best_seen || (s == *best_seen && best_addr.is_empty() && !addr.is_empty()) {
                        *best_seen = s;
                        if !addr.is_empty() {
                            *best_addr = addr;
                        }
                        if is_remote {
                            *best_ord = order;
                        }
                    } else if best_addr.is_empty() && !addr.is_empty() {
                        *best_addr = addr;
                    }
                }
                None => {
                    entries.insert(id, (s, addr, order));
                }
            }
        }
    }

    // Choose a sentinel id not present in either book so `note_at` accepts every peer.
    let mut sentinel = [0xffu8; 32];
    while entries.contains_key(&sentinel) {
        sentinel[0] = sentinel[0].wrapping_sub(1);
    }

    let mut sorted: Vec<([u8; 32], u64, Vec<u8>, usize)> = entries
        .into_iter()
        .map(|(id, (s, addr, ord))| (id, s, addr, ord))
        .collect();
    // Sort oldest-first so `note_at` (which prepends at index 0) leaves the newest peers first.
    sorted.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| b.3.cmp(&a.3)));
    if sorted.len() > PEER_BOOK_CAP {
        let keep_from = sorted.len() - PEER_BOOK_CAP;
        sorted.drain(..keep_from);
    }

    let mut merged = PeerBook::new(topic);
    for (id, s, addr, _) in sorted {
        merged.note_at(id, sentinel, s);
        if !addr.is_empty() {
            merged.set_addr(id, addr);
        }
    }
    merged.encode()
}

/// CRDT-merge two [`BoardMetaV1`] states for the same board.
pub fn merge_metas(local: &BoardMetaV1, remote: &BoardMetaV1) -> BoardMetaV1 {
    BoardMetaV1 {
        format: FORMAT_V1,
        topic: remote.topic,
        meta_gen: local.meta_gen.max(remote.meta_gen),
        min_bundle_gen: local.min_bundle_gen.max(remote.min_bundle_gen),
        claimed: local.claimed || remote.claimed,
        auth_caught_up: local.auth_caught_up || remote.auth_caught_up,
        seed_device_id: remote.seed_device_id.or(local.seed_device_id),
        last_member_wake_ms: local.last_member_wake_ms.max(remote.last_member_wake_ms),
        last_link_wake_ms: local.last_link_wake_ms.max(remote.last_link_wake_ms),
        trust: union_trust(&remote.trust, &local.trust),
    }
}

/// CRDT-merge two [`BoardBundleV1`] states (`Syncer`, `TrustLog`, `EpochBook`,
/// `pending_requests`, and `PeerBook`).
pub fn merge_bundles(local: &BoardBundleV1, remote: &BoardBundleV1, now_ms: u64) -> BoardBundleV1 {
    let trust_entries = union_trust(&remote.trust, &local.trust);
    let mut trust = TrustLog::new();
    trust.set_board(BoardBinding::from_secret(&remote.board));
    for entry in &trust_entries {
        trust.apply(entry.clone());
    }

    let epochs = union_announces(&remote.epochs, &local.epochs);
    let mut combined_requests = Vec::with_capacity(
        remote.pending_requests.len() + local.pending_requests.len(),
    );
    combined_requests.extend(remote.pending_requests.iter().cloned());
    combined_requests.extend(local.pending_requests.iter().cloned());
    let (pending_requests, overflowed) =
        sanitize_pending_requests(&combined_requests, &trust, now_ms);
    let inbox_overflow = if pending_requests.is_empty() {
        false
    } else {
        local.inbox_overflow || remote.inbox_overflow || overflowed
    };

    let (durable_paths, files) = merge_syncers(local, remote, now_ms);
    let peers = merge_peer_books(remote.topic, &local.peers, &remote.peers);

    BoardBundleV1 {
        format: FORMAT_V1,
        topic: remote.topic,
        bundle_gen: local.bundle_gen.max(remote.bundle_gen),
        board: remote.board,
        claimed: local.claimed || remote.claimed,
        auth_caught_up: local.auth_caught_up || remote.auth_caught_up,
        inbox_overflow,
        durable_paths,
        files,
        trust: trust_entries,
        epochs,
        pending_requests,
        peers,
    }
}

#[derive(Clone, Debug)]
pub struct CommitResult {
    pub meta: BoardMetaV1,
    pub meta_etag: String,
    pub bundle: Option<BoardBundleV1>,
    pub bundle_etag: Option<String>,
    pub head_id_hex: Option<String>,
}

/// Encrypted board persistence layer with monotonic rollback guards, optimistic
/// `If-Match` CRDT-merge retries, and 161-byte public head generation.
pub struct BoardStore {
    storage: Arc<dyn Storage>,
    crypto: StorageCrypto,
    watermarks: Mutex<HashMap<[u8; 32], (u64, u64)>>,
    allow_dev_urls: bool,
}

impl BoardStore {
    pub fn new(storage: Arc<dyn Storage>, crypto: StorageCrypto) -> Self {
        Self {
            storage,
            crypto,
            watermarks: Mutex::new(HashMap::new()),
            allow_dev_urls: false,
        }
    }

    pub fn with_allow_dev_urls(mut self, allow: bool) -> Self {
        self.allow_dev_urls = allow;
        self
    }

    pub fn storage(&self) -> &dyn Storage {
        self.storage.as_ref()
    }
    pub fn storage_arc(&self) -> Arc<dyn Storage> {
        Arc::clone(&self.storage)
    }

    pub fn crypto(&self) -> &StorageCrypto {
        &self.crypto
    }

    fn watermark(&self, topic: &[u8; 32]) -> (u64, u64) {
        self.watermarks
            .lock()
            .expect("watermark mutex")
            .get(topic)
            .copied()
            .unwrap_or((0, 0))
    }

    fn raise_watermark(&self, topic: &[u8; 32], meta_gen: u64, bundle_gen: u64) {
        let mut guard = self.watermarks.lock().expect("watermark mutex");
        let entry = guard.entry(*topic).or_insert((0, 0));
        entry.0 = entry.0.max(meta_gen);
        entry.1 = entry.1.max(bundle_gen);
    }

    /// Remove a board's in-process monotonic watermark after administrative unenrollment.
    pub fn clear_watermark(&self, topic: &[u8; 32]) {
        let mut guard = self.watermarks.lock().expect("watermark mutex");
        guard.remove(topic);
    }

    /// Load and validate `meta/<topic_hex>.rpm`, checking monotonic watermarks and
    /// re-verifying every `TrustEntry` against `BoardBinding::from_secret(board)`.
    pub async fn load_meta(&self, board: &BoardSecret) -> Result<(BoardMetaV1, String), BundleError> {
        let topic = board.topic();
        let mkey = meta_key(&topic);
        let obj = self.storage.get(&mkey, MAX_META_COMPRESSED).await?;
        let meta: BoardMetaV1 = self.crypto.open(&mkey, &obj.bytes, MAX_META_DECODED)?;
        self.validate_meta(board, &meta)?;
        self.raise_watermark(&topic, meta.meta_gen, meta.min_bundle_gen);
        Ok((meta, obj.etag))
    }

    fn validate_meta(&self, board: &BoardSecret, meta: &BoardMetaV1) -> Result<TrustLog, BundleError> {
        let topic = board.topic();
        if meta.format != FORMAT_V1 {
            return Err(BundleError::Invalid(format!(
                "unsupported meta format {}",
                meta.format
            )));
        }
        if meta.topic != topic {
            return Err(BundleError::Invalid(
                "board meta topic mismatch".to_string(),
            ));
        }
        let (high_meta, high_bundle) = self.watermark(&topic);
        if meta.meta_gen < high_meta {
            return Err(BundleError::Rollback(format!(
                "meta_gen {} < high-water mark {}",
                meta.meta_gen, high_meta
            )));
        }
        if meta.min_bundle_gen < high_bundle {
            return Err(BundleError::Rollback(format!(
                "min_bundle_gen {} < high-water mark {}",
                meta.min_bundle_gen, high_bundle
            )));
        }
        verify_trust_log(board, &meta.trust, self.allow_dev_urls)
    }

    /// Load and validate `bundles/<topic_hex>.rpb`, enforcing `bundle_gen >= meta.min_bundle_gen`,
    /// warm high-water marks, `TrustEntry` re-verification, epoch unwrap with `enc_key`, and
    /// 7-day TTL pruning of `pending_requests`.
    pub async fn load_bundle(
        &self,
        board: &BoardSecret,
        meta: &BoardMetaV1,
        enc_key: &ClientEncKey,
    ) -> Result<(BoardBundleV1, String), BundleError> {
        self.load_bundle_at(board, meta, enc_key, current_time_ms())
            .await
    }

    pub async fn load_bundle_at(
        &self,
        board: &BoardSecret,
        meta: &BoardMetaV1,
        enc_key: &ClientEncKey,
        now_ms: u64,
    ) -> Result<(BoardBundleV1, String), BundleError> {
        let topic = board.topic();
        let _ = self.validate_meta(board, meta)?;

        let bkey = bundle_key(&topic);
        let obj = self.storage.get(&bkey, MAX_BUNDLE_COMPRESSED).await?;
        let mut bundle: BoardBundleV1 = self.crypto.open(&bkey, &obj.bytes, MAX_BUNDLE_DECODED)?;

        if bundle.format != FORMAT_V1 {
            return Err(BundleError::Invalid(format!(
                "unsupported bundle format {}",
                bundle.format
            )));
        }
        if bundle.topic != topic || bundle.board != *board {
            return Err(BundleError::Invalid(
                "board bundle topic/secret mismatch".to_string(),
            ));
        }
        if bundle.bundle_gen < meta.min_bundle_gen {
            return Err(BundleError::Rollback(format!(
                "bundle_gen {} < meta.min_bundle_gen {}",
                bundle.bundle_gen, meta.min_bundle_gen
            )));
        }
        let (_, high_bundle) = self.watermark(&topic);
        if bundle.bundle_gen < high_bundle {
            return Err(BundleError::Rollback(format!(
                "bundle_gen {} < high-water mark {}",
                bundle.bundle_gen, high_bundle
            )));
        }

        let trust = verify_trust_log(board, &bundle.trust, self.allow_dev_urls)?;
        verify_epochs_with_enc(&bundle.epochs, enc_key)?;

        let (sanitized_reqs, _) = sanitize_pending_requests(&bundle.pending_requests, &trust, now_ms);
        bundle.pending_requests = sanitized_reqs;
        if bundle.pending_requests.is_empty() {
            bundle.inbox_overflow = false;
        }

        self.raise_watermark(&topic, meta.meta_gen, bundle.bundle_gen);
        Ok((bundle, obj.etag))
    }

    /// Commit board state in strict `bundle -> meta -> public head` order with up to
    /// `MAX_COMMIT_RETRIES` (3) `If-Match` CRDT-merge retries on `PreconditionFailed`.
    ///
    /// When `state_changed == false` (e.g. `no_peer` cooldown-only wake exit), skips
    /// writing `bundles/` and `heads/` and updates `meta/<topic_hex>.rpm` alone.
    #[allow(clippy::too_many_arguments)]
    pub async fn commit_state(
        &self,
        board: &BoardSecret,
        device_key: &DeviceKey,
        meta: BoardMetaV1,
        meta_etag: Option<String>,
        bundle: Option<(BoardBundleV1, Option<String>)>,
        state_changed: bool,
        now_ms: u64,
    ) -> Result<CommitResult, BundleError> {
        let topic = board.topic();
        let mkey = meta_key(&topic);
        let bkey = bundle_key(&topic);
        let enc_key = ClientEncKey::from_seed(&device_key.seed());

        let (high_meta, high_bundle) = self.watermark(&topic);
        if meta.topic != topic {
            return Err(BundleError::Invalid(
                "board meta topic mismatch".to_string(),
            ));
        }
        if meta.meta_gen < high_meta {
            return Err(BundleError::Rollback(format!(
                "meta_gen {} < high-water mark {}",
                meta.meta_gen, high_meta
            )));
        }
        if meta.min_bundle_gen < high_bundle {
            return Err(BundleError::Rollback(format!(
                "min_bundle_gen {} < high-water mark {}",
                meta.min_bundle_gen, high_bundle
            )));
        }

        let mut current_meta = meta;
        let mut current_meta_etag = meta_etag;

        if !state_changed {
            for attempt in 0..=MAX_COMMIT_RETRIES {
                let mut next_meta = current_meta.clone();
                next_meta.format = FORMAT_V1;
                next_meta.meta_gen = next_meta
                    .meta_gen
                    .checked_add(1)
                    .ok_or_else(|| BundleError::Invalid("meta_gen overflow".to_string()))?;
                let _ = verify_trust_log(board, &next_meta.trust, self.allow_dev_urls)?;
                let sealed_meta = self.crypto.seal(
                    &mkey,
                    &next_meta,
                    MAX_META_DECODED,
                    MAX_META_COMPRESSED,
                )?;

                let put_res = match &current_meta_etag {
                    Some(etag) => self.storage.put_if_match(&mkey, sealed_meta, etag).await,
                    None => self.storage.put_if_absent(&mkey, sealed_meta).await,
                };
                match put_res {
                    Ok(new_meta_etag) => {
                        self.raise_watermark(&topic, next_meta.meta_gen, next_meta.min_bundle_gen);
                        return Ok(CommitResult {
                            meta: next_meta,
                            meta_etag: new_meta_etag,
                            bundle: None,
                            bundle_etag: None,
                            head_id_hex: None,
                        });
                    }
                    Err(StorageError::PreconditionFailed) => {
                        if attempt == MAX_COMMIT_RETRIES {
                            return Err(BundleError::Conflict(
                                "meta commit exhausted If-Match retries".to_string(),
                            ));
                        }
                        let (remote_meta, remote_etag) = self.load_meta(board).await?;
                        current_meta = merge_metas(&current_meta, &remote_meta);
                        current_meta_etag = Some(remote_etag);
                    }
                    Err(e) => return Err(BundleError::from(e)),
                }
            }
            return Err(BundleError::Conflict(
                "meta commit exhausted If-Match retries".to_string(),
            ));
        }

        let (mut current_bundle, mut current_bundle_etag) = bundle.ok_or_else(|| {
            BundleError::Invalid("state_changed=true requires a bundle".to_string())
        })?;
        if current_bundle.topic != topic || current_bundle.board != *board {
            return Err(BundleError::Invalid(
                "board bundle topic/secret mismatch".to_string(),
            ));
        }
        if current_bundle.bundle_gen < current_meta.min_bundle_gen {
            return Err(BundleError::Rollback(format!(
                "bundle_gen {} < meta.min_bundle_gen {}",
                current_bundle.bundle_gen, current_meta.min_bundle_gen
            )));
        }
        if current_bundle.bundle_gen < high_bundle {
            return Err(BundleError::Rollback(format!(
                "bundle_gen {} < high-water mark {}",
                current_bundle.bundle_gen, high_bundle
            )));
        }

        for attempt in 0..=MAX_COMMIT_RETRIES {
            let mut next_bundle = current_bundle.clone();
            next_bundle.format = FORMAT_V1;
            next_bundle.bundle_gen = next_bundle
                .bundle_gen
                .checked_add(1)
                .ok_or_else(|| BundleError::Invalid("bundle_gen overflow".to_string()))?;
            next_bundle.claimed |= current_meta.claimed;
            next_bundle.auth_caught_up |= current_meta.auth_caught_up;
            next_bundle.trust = union_trust(&current_meta.trust, &next_bundle.trust);

            let unified_trust =
                verify_trust_log(board, &next_bundle.trust, self.allow_dev_urls)?;
            verify_epochs_with_enc(&next_bundle.epochs, &enc_key)?;
            let (sanitized_reqs, _) =
                sanitize_pending_requests(&next_bundle.pending_requests, &unified_trust, now_ms);
            next_bundle.pending_requests = sanitized_reqs;
            if next_bundle.pending_requests.is_empty() {
                next_bundle.inbox_overflow = false;
            }

            let sealed_bundle = self.crypto.seal(
                &bkey,
                &next_bundle,
                MAX_BUNDLE_DECODED,
                MAX_BUNDLE_COMPRESSED,
            )?;
            let bundle_put = match &current_bundle_etag {
                Some(etag) => self.storage.put_if_match(&bkey, sealed_bundle, etag).await,
                None => self.storage.put_if_absent(&bkey, sealed_bundle).await,
            };
            let new_bundle_etag = match bundle_put {
                Ok(etag) => etag,
                Err(StorageError::PreconditionFailed) => {
                    if attempt == MAX_COMMIT_RETRIES {
                        return Err(BundleError::Conflict(
                            "bundle commit exhausted If-Match retries".to_string(),
                        ));
                    }
                    match self.load_meta(board).await {
                        Ok((remote_meta, remote_meta_etag)) => {
                            current_meta = merge_metas(&current_meta, &remote_meta);
                            current_meta_etag = Some(remote_meta_etag);
                        }
                        Err(BundleError::Storage(StorageError::NotFound)) => {}
                        Err(e) => return Err(e),
                    }
                    let (remote_bundle, remote_bundle_etag) = self
                        .load_bundle_at(board, &current_meta, &enc_key, now_ms)
                        .await?;
                    current_bundle = merge_bundles(&current_bundle, &remote_bundle, now_ms);
                    current_bundle_etag = Some(remote_bundle_etag);
                    continue;
                }
                Err(e) => return Err(BundleError::from(e)),
            };

            let mut next_meta = current_meta.clone();
            next_meta.format = FORMAT_V1;
            next_meta.meta_gen = next_meta
                .meta_gen
                .checked_add(1)
                .ok_or_else(|| BundleError::Invalid("meta_gen overflow".to_string()))?;
            next_meta.min_bundle_gen = next_meta.min_bundle_gen.max(next_bundle.bundle_gen);
            next_meta.claimed = next_bundle.claimed;
            next_meta.auth_caught_up = next_bundle.auth_caught_up;
            next_meta.trust = next_bundle.trust.clone();

            let sealed_meta = self.crypto.seal(
                &mkey,
                &next_meta,
                MAX_META_DECODED,
                MAX_META_COMPRESSED,
            )?;
            let meta_put = match &current_meta_etag {
                Some(etag) => self.storage.put_if_match(&mkey, sealed_meta, etag).await,
                None => self.storage.put_if_absent(&mkey, sealed_meta).await,
            };
            let new_meta_etag = match meta_put {
                Ok(etag) => etag,
                Err(StorageError::PreconditionFailed) => {
                    if attempt == MAX_COMMIT_RETRIES {
                        self.raise_watermark(&topic, 0, next_bundle.bundle_gen);
                        return Err(BundleError::Conflict(
                            "meta commit exhausted If-Match retries".to_string(),
                        ));
                    }
                    let (remote_meta, remote_meta_etag) = match self.load_meta(board).await {
                        Ok(v) => v,
                        Err(e) => {
                            self.raise_watermark(&topic, 0, next_bundle.bundle_gen);
                            return Err(e);
                        }
                    };
                    // Step 1 already wrote `next_bundle` to storage; record its generation floor
                    // after validating `remote_meta` (which may predate our Step 2) and preserve
                    // its edits while merging any concurrent remote updates.
                    self.raise_watermark(&topic, 0, next_bundle.bundle_gen);
                    current_meta = merge_metas(&current_meta, &remote_meta);
                    current_meta.min_bundle_gen =
                        current_meta.min_bundle_gen.max(next_bundle.bundle_gen);
                    current_meta_etag = Some(remote_meta_etag);
                    match self
                        .load_bundle_at(board, &current_meta, &enc_key, now_ms)
                        .await
                    {
                        Ok((remote_bundle, remote_bundle_etag)) => {
                            current_bundle = merge_bundles(&next_bundle, &remote_bundle, now_ms);
                            current_bundle_etag = Some(remote_bundle_etag);
                        }
                        Err(BundleError::Storage(StorageError::NotFound)) => {
                            current_bundle = next_bundle;
                            current_bundle_etag = Some(new_bundle_etag);
                        }
                        Err(e) => return Err(e),
                    }
                    continue;
                }
                Err(e) => {
                    self.raise_watermark(&topic, 0, next_bundle.bundle_gen);
                    return Err(BundleError::from(e));
                }
            };

            // Steps (1) and (2) succeeded; update warm watermarks before Step (3)
            // so a transient head-write failure never permits a lower generation.
            self.raise_watermark(&topic, next_meta.meta_gen, next_bundle.bundle_gen);

            let mut epoch_book = EpochBook::new(device_key);
            for announce in &next_bundle.epochs {
                let _ = epoch_book.ingest(announce.clone(), &unified_trust);
            }
            let _ = epoch_book.retry_pending(&unified_trust);
            let syncer = restore_syncer(&next_bundle.durable_paths, &next_bundle.files, now_ms);

            let mode = board_mode(&unified_trust, next_meta.claimed);
            let ad = head::auth_digest(board, &unified_trust, &epoch_book);
            let epoch = if mode.seals_content() && epoch_book.can_seal(&unified_trust) {
                epoch_book
                    .latest_held()
                    .and_then(|(_, eid)| epoch_book.epoch_key(eid).map(|ek| (eid, ek)))
            } else {
                None
            };
            let sd = head::state_digest(
                board,
                mode,
                epoch.map(|(_, ek)| ek),
                &ad,
                &syncer.head_state_input(),
            );
            let head_blob = head::seal_head(board, mode, epoch, ad, sd, now_ms);
            let hid_hex = head::head_id_hex(board);
            let hkey = head_key(board);
            self.storage
                .put_public(&hkey, head_blob.to_vec(), HEAD_CONTENT_TYPE, HEAD_CACHE_CONTROL)
                .await?;

            return Ok(CommitResult {
                meta: next_meta,
                meta_etag: new_meta_etag,
                bundle: Some(next_bundle),
                bundle_etag: Some(new_bundle_etag),
                head_id_hex: Some(hid_hex),
            });
        }

        Err(BundleError::Conflict(
            "state commit exhausted If-Match retries".to_string(),
        ))
    }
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
            .seal(
                IDENTITY_KEY,
                &id,
                MAX_IDENTITY_DECODED,
                MAX_IDENTITY_COMPRESSED,
            )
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
            .seal(
                IDENTITY_KEY,
                &id,
                MAX_IDENTITY_DECODED,
                MAX_IDENTITY_COMPRESSED,
            )
            .expect("seal old");

        let opened: ServerIdentityV1 = rotated_crypto
            .open(IDENTITY_KEY, &sealed_old, MAX_IDENTITY_DECODED)
            .expect("open via prev");
        assert_eq!(opened, id);

        let resealed = rotated_crypto
            .seal(
                IDENTITY_KEY,
                &opened,
                MAX_IDENTITY_DECODED,
                MAX_IDENTITY_COMPRESSED,
            )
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
            .seal(&key_a, &meta, MAX_META_DECODED, MAX_META_COMPRESSED)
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
            .seal("meta/test.rpm", &payload, 512 * 1024, MAX_META_COMPRESSED)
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

    fn empty_meta(board: &BoardSecret, meta_gen: u64, trust: Vec<TrustEntry>, claimed: bool) -> BoardMetaV1 {
        BoardMetaV1 {
            format: FORMAT_V1,
            topic: board.topic(),
            meta_gen,
            min_bundle_gen: 0,
            claimed,
            auth_caught_up: claimed,
            seed_device_id: None,
            last_member_wake_ms: 0,
            last_link_wake_ms: 0,
            trust,
        }
    }

    fn empty_bundle(board: &BoardSecret, bundle_gen: u64, trust: Vec<TrustEntry>, claimed: bool) -> BoardBundleV1 {
        BoardBundleV1 {
            format: FORMAT_V1,
            topic: board.topic(),
            bundle_gen,
            board: *board,
            claimed,
            auth_caught_up: claimed,
            inbox_overflow: false,
            durable_paths: Vec::new(),
            files: Vec::new(),
            trust,
            epochs: Vec::new(),
            pending_requests: Vec::new(),
            peers: Vec::new(),
        }
    }

    #[tokio::test]
    async fn commit_state_if_match_concurrent_merge_retry() {
        let dir = test_dir("if-match-merge");
        let storage = Arc::new(LocalDirStorage::new(&dir).unwrap());
        let crypto = StorageCrypto::new([0x88; 32], None);
        let store_a = BoardStore::new(storage.clone(), crypto.clone());
        let store_b = BoardStore::new(storage.clone(), crypto);

        let board = BoardSecret::Legacy([0x12; 32]);
        let server_key = DeviceKey::from_seed(&[9; 32]);
        let base_meta = empty_meta(&board, 0, Vec::new(), false);
        let mut base_syncer = Syncer::new("seed");
        base_syncer.local_text("board.md", "base\n").unwrap();
        let mut base_bundle = empty_bundle(&board, 0, Vec::new(), false);
        base_bundle.durable_paths = base_syncer.all_durable();
        base_bundle.files = base_syncer.materialize_files();

        let seeded = store_a
            .commit_state(&board, &server_key, base_meta, None, Some((base_bundle, None)), true, 1_000)
            .await
            .unwrap();
        let seeded_meta_etag = seeded.meta_etag.clone();
        let seeded_bundle = seeded.bundle.clone().unwrap();
        let seeded_bundle_etag = seeded.bundle_etag.clone();

        // Both writers start from the same snapshot. Writer A adds `a.md`; Writer B adds `b.md`.
        let mut sync_a = restore_syncer(&seeded_bundle.durable_paths, &seeded_bundle.files, 1_100);
        sync_a.local_text("a.md", "from-a\n").unwrap();
        let mut bundle_a = seeded_bundle.clone();
        bundle_a.durable_paths = sync_a.all_durable();
        bundle_a.files = sync_a.materialize_files();

        let mut sync_b = restore_syncer(&seeded_bundle.durable_paths, &seeded_bundle.files, 1_200);
        sync_b.local_text("b.md", "from-b\n").unwrap();
        let mut bundle_b = seeded_bundle;
        bundle_b.durable_paths = sync_b.all_durable();
        bundle_b.files = sync_b.materialize_files();

        // Writer A commits first.
        let res_a = store_a
            .commit_state(
                &board,
                &server_key,
                seeded.meta.clone(),
                Some(seeded_meta_etag.clone()),
                Some((bundle_a, seeded_bundle_etag.clone())),
                true,
                1_100,
            )
            .await
            .unwrap();
        assert_eq!(res_a.meta.meta_gen, 2);
        assert_eq!(res_a.bundle.as_ref().unwrap().bundle_gen, 2);

        // Writer B hits PreconditionFailed on stale ETag, re-GETs A's state, CRDT-merges, and succeeds.
        let res_b = store_b
            .commit_state(
                &board,
                &server_key,
                seeded.meta,
                Some(seeded_meta_etag),
                Some((bundle_b, seeded_bundle_etag)),
                true,
                1_200,
            )
            .await
            .unwrap();
        assert_eq!(res_b.meta.meta_gen, 3);
        assert_eq!(res_b.bundle.as_ref().unwrap().bundle_gen, 3);

        let merged = res_b.bundle.unwrap();
        let merged_sync = restore_syncer(&merged.durable_paths, &merged.files, 1_300);
        let paths: BTreeSet<String> = merged_sync.all_durable().into_iter().map(|d| d.path).collect();
        assert!(paths.contains("board.md"));
        assert!(paths.contains("a.md"));
        assert!(paths.contains("b.md"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn commit_state_cooldown_only_skips_bundle_and_head_rewrite() {
        let dir = test_dir("cooldown-only");
        let storage = Arc::new(LocalDirStorage::new(&dir).unwrap());
        let crypto = StorageCrypto::new([0x99; 32], None);
        let store = BoardStore::new(storage.clone(), crypto);

        let board = BoardSecret::Legacy([0x23; 32]);
        let server_key = DeviceKey::from_seed(&[8; 32]);
        let init = store
            .commit_state(
                &board,
                &server_key,
                empty_meta(&board, 0, Vec::new(), false),
                None,
                Some((empty_bundle(&board, 0, Vec::new(), false), None)),
                true,
                1_000,
            )
            .await
            .unwrap();
        let bkey = bundle_key(&board.topic());
        let hkey = head_key(&board);
        let before_bundle = storage.get(&bkey, MAX_BUNDLE_COMPRESSED).await.unwrap();
        let before_head = storage.get(&hkey, 1024).await.unwrap();

        let mut next_meta = init.meta.clone();
        next_meta.last_link_wake_ms = 5_000;
        let res = store
            .commit_state(
                &board,
                &server_key,
                next_meta,
                Some(init.meta_etag),
                None,
                false,
                5_000,
            )
            .await
            .unwrap();
        assert_eq!(res.meta.meta_gen, 2);
        assert_eq!(res.meta.last_link_wake_ms, 5_000);
        assert_eq!(res.meta.min_bundle_gen, 1);
        assert!(res.bundle.is_none());
        assert!(res.head_id_hex.is_none());

        let after_bundle = storage.get(&bkey, MAX_BUNDLE_COMPRESSED).await.unwrap();
        let after_head = storage.get(&hkey, 1024).await.unwrap();
        assert_eq!(before_bundle.etag, after_bundle.etag);
        assert_eq!(before_head.etag, after_head.etag);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn rollback_guard_rejects_stale_bundle_and_lower_warm_watermark() {
        let dir = test_dir("rollback-guard");
        let storage = Arc::new(LocalDirStorage::new(&dir).unwrap());
        let crypto = StorageCrypto::new([0xaa; 32], None);
        let store = BoardStore::new(storage.clone(), crypto.clone());

        let board = BoardSecret::Legacy([0x34; 32]);
        let server_key = DeviceKey::from_seed(&[7; 32]);
        let enc_key = ClientEncKey::from_seed(&server_key.seed());

        let first = store
            .commit_state(
                &board,
                &server_key,
                empty_meta(&board, 0, Vec::new(), false),
                None,
                Some((empty_bundle(&board, 0, Vec::new(), false), None)),
                true,
                1_000,
            )
            .await
            .unwrap();
        let second = store
            .commit_state(
                &board,
                &server_key,
                first.meta,
                Some(first.meta_etag),
                Some((first.bundle.unwrap(), first.bundle_etag)),
                true,
                2_000,
            )
            .await
            .unwrap();
        assert_eq!(second.meta.min_bundle_gen, 2);

        // Cold pod detects rollback when bundle_gen < meta.min_bundle_gen.
        let bkey = bundle_key(&board.topic());
        let stale_bundle = empty_bundle(&board, 1, Vec::new(), false);
        let stale_bytes = crypto
            .seal(
                &bkey,
                &stale_bundle,
                MAX_BUNDLE_DECODED,
                MAX_BUNDLE_COMPRESSED,
            )
            .unwrap();
        let cur_bundle_obj = storage.get(&bkey, MAX_BUNDLE_COMPRESSED).await.unwrap();
        storage
            .put_if_match(&bkey, stale_bytes, &cur_bundle_obj.etag)
            .await
            .unwrap();

        let cold_store = BoardStore::new(storage.clone(), crypto.clone());
        let (loaded_meta, _) = cold_store.load_meta(&board).await.unwrap();
        let err = cold_store
            .load_bundle(&board, &loaded_meta, &enc_key)
            .await
            .unwrap_err();
        assert!(matches!(err, BundleError::Rollback(_)));

        // Warm pod detects rollback when meta_gen drops below its high-water mark.
        let mkey = meta_key(&board.topic());
        let stale_meta = empty_meta(&board, 1, Vec::new(), false);
        let stale_meta_bytes = crypto
            .seal(&mkey, &stale_meta, MAX_META_DECODED, MAX_META_COMPRESSED)
            .unwrap();
        let cur_meta_obj = storage.get(&mkey, MAX_META_COMPRESSED).await.unwrap();
        storage
            .put_if_match(&mkey, stale_meta_bytes, &cur_meta_obj.etag)
            .await
            .unwrap();
        let err = store.load_meta(&board).await.unwrap_err();
        assert!(matches!(err, BundleError::Rollback(_)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn restricted_head_write_uses_epoch_key_and_rejects_revoked_peer() {
        let dir = test_dir("restricted-head");
        let storage = Arc::new(LocalDirStorage::new(&dir).unwrap());
        let crypto = StorageCrypto::new([0xbb; 32], None);
        let store = BoardStore::new(storage.clone(), crypto);

        let board = BoardSecret::Legacy([0x45; 32]);
        let admin = DeviceKey::from_seed(&[1; 32]);
        let member = DeviceKey::from_seed(&[2; 32]);
        let server_key = DeviceKey::from_seed(&[3; 32]);

        let mut trust_log = TrustLog::new();
        trust_log.set_board(BoardBinding::from_secret(&board));
        let mut trust_entries = vec![
            admin.genesis(),
            admin.set_access(
                riftpipe_core::security::epoch::AccessMode::Restricted,
                1,
                [0x01; 16],
            ),
            admin.grant(member.id(), riftpipe_core::security::identity::Role::Member, [0x02; 16]),
            admin.grant(server_key.id(), riftpipe_core::security::identity::Role::Member, [0x03; 16]),
        ];
        for e in &trust_entries {
            assert!(trust_log.apply(e.clone()));
        }

        let mut admin_epochs = EpochBook::new(&admin);
        let member_req = JoinRequest::create(&member, "member");
        let server_req = JoinRequest::create(&server_key, "server");
        assert!(admin_epochs.learn_request(&member_req));
        assert!(admin_epochs.learn_request(&server_req));
        let m1 = admin_epochs.maintain(&admin, &trust_log);
        assert!(m1.rotated.is_some());
        let mut announces = m1.announces;

        let mut syncer = Syncer::new("admin");
        syncer.local_text("secret.md", "top secret\n").unwrap();

        let bundle1 = BoardBundleV1 {
            format: FORMAT_V1,
            topic: board.topic(),
            bundle_gen: 0,
            board,
            claimed: true,
            auth_caught_up: true,
            inbox_overflow: false,
            durable_paths: syncer.all_durable(),
            files: syncer.materialize_files(),
            trust: trust_entries.clone(),
            epochs: announces.clone(),
            pending_requests: Vec::new(),
            peers: Vec::new(),
        };

        let commit1 = store
            .commit_state(
                &board,
                &server_key,
                empty_meta(&board, 0, trust_entries.clone(), true),
                None,
                Some((bundle1, None)),
                true,
                10_000,
            )
            .await
            .unwrap();

        let hkey = head_key(&board);
        let head_obj1 = storage.get(&hkey, 1024).await.unwrap();
        assert_eq!(head_obj1.bytes.len(), head::HEAD_BLOB_LEN);
        let outer1 = head::open_head_outer(&board, &head_obj1.bytes).unwrap();

        let mut member_epochs = EpochBook::new(&member);
        for a in &announces {
            member_epochs.ingest(a.clone(), &trust_log);
        }
        let opened1 = head::open_head_state(
            &board,
            riftpipe_core::security::epoch::AccessMode::Restricted,
            &outer1,
            &member_epochs,
        )
        .expect("member opens epoch 1 head");
        assert_eq!(opened1.updated_ms, 10_000);

        // Revoke member and rotate epoch (wrapping only admin + server).
        let revoke = admin.revoke(member.id(), [0x04; 16]);
        assert!(trust_log.apply(revoke.clone()));
        trust_entries.push(revoke);
        let m2 = admin_epochs.maintain(&admin, &trust_log);
        assert!(m2.rotated.is_some());
        announces.extend(m2.announces);

        let mut bundle2 = commit1.bundle.unwrap();
        bundle2.trust = trust_entries;
        bundle2.epochs = announces.clone();

        store
            .commit_state(
                &board,
                &server_key,
                commit1.meta,
                Some(commit1.meta_etag),
                Some((bundle2, commit1.bundle_etag)),
                true,
                20_000,
            )
            .await
            .unwrap();

        let head_obj2 = storage.get(&hkey, 1024).await.unwrap();
        let outer2 = head::open_head_outer(&board, &head_obj2.bytes).unwrap();
        assert_ne!(outer2.epoch_id, outer1.epoch_id);
        for a in &announces {
            member_epochs.ingest(a.clone(), &trust_log);
        }
        assert!(
            head::open_head_state(
                &board,
                riftpipe_core::security::epoch::AccessMode::Restricted,
                &outer2,
                &member_epochs,
            )
            .is_none(),
            "revoked member must not open rotated Restricted head state_box"
        );
        assert!(
            head::open_head_state(
                &board,
                riftpipe_core::security::epoch::AccessMode::Restricted,
                &outer2,
                &admin_epochs,
            )
            .is_some(),
            "admin opens rotated Restricted head state_box"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn secret_bearing_bundle_types_redact_debug_and_zeroize_on_drop() {
        fn assert_zeroize_on_drop<T: ZeroizeOnDrop>() {}
        assert_zeroize_on_drop::<StorageCrypto>();
        assert_zeroize_on_drop::<ServerIdentityV1>();
        assert_zeroize_on_drop::<EnrolledBoard>();
        assert_zeroize_on_drop::<BoardRegistryV1>();
        assert_zeroize_on_drop::<BoardBundleV1>();

        let mut crypto = StorageCrypto::new([0x5a; 32], Some([0xa5; 32]));
        let crypto_dbg = format!("{crypto:?}");
        assert!(crypto_dbg.contains("[REDACTED]"));
        assert!(!crypto_dbg.contains("90, 90") && !crypto_dbg.contains("165, 165"));
        crypto.zeroize();
        assert_eq!(crypto.primary, [0u8; 32]);
        assert_eq!(crypto.prev, Some([0u8; 32]));

        let mut id = ServerIdentityV1 {
            format: FORMAT_V1,
            device_seed: [0x12; 32],
            endpoint_seed: [0x34; 32],
            enc_seed: [0x56; 32],
        };
        let id_dbg = format!("{id:?}");
        assert!(id_dbg.contains("[REDACTED]"));
        assert!(
            !id_dbg.contains("18, 18") && !id_dbg.contains("52, 52") && !id_dbg.contains("86, 86"),
            "ServerIdentityV1 Debug leaked seed bytes: {id_dbg}"
        );
        id.zeroize();
        assert_eq!(id.device_seed, [0u8; 32]);
        assert_eq!(id.endpoint_seed, [0u8; 32]);
        assert_eq!(id.enc_seed, [0u8; 32]);

        let board = BoardSecret::Legacy([0x7b; 32]);
        let mut enrolled = EnrolledBoard {
            board,
            host_addr: vec![1, 2, 3],
            enrolled_ms: 42,
        };
        let enrolled_dbg = format!("{enrolled:?}");
        assert!(enrolled_dbg.contains("[REDACTED]"));
        assert!(
            !enrolled_dbg.contains("123, 123"),
            "EnrolledBoard Debug leaked BoardSecret: {enrolled_dbg}"
        );

        let mut registry = BoardRegistryV1::default();
        registry.boards.insert(board.topic(), enrolled.clone());
        let reg_dbg = format!("{registry:?}");
        assert!(reg_dbg.contains("[REDACTED]"));
        assert!(
            !reg_dbg.contains("123, 123"),
            "BoardRegistryV1 Debug leaked BoardSecret: {reg_dbg}"
        );

        enrolled.zeroize();
        assert_eq!(enrolled.board, BoardSecret::Legacy([0u8; 32]));

        let mut bundle = empty_bundle(&board, 1, Vec::new(), false);
        let bundle_dbg = format!("{bundle:?}");
        assert!(bundle_dbg.contains("[REDACTED]"));
        assert!(
            !bundle_dbg.contains("123, 123"),
            "BoardBundleV1 Debug leaked BoardSecret: {bundle_dbg}"
        );
        bundle.zeroize();
        assert_eq!(bundle.board, BoardSecret::Legacy([0u8; 32]));
    }

    #[test]
    fn rpb1_seal_enforces_max_compressed_limit() {
        let crypto = StorageCrypto::new([0x77; 32], None);
        // Generate incompressible pseudo-random bytes so compressed size stays large.
        let mut payload = vec![0u8; 2048];
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for b in &mut payload {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
            *b = (x >> 32) as u8;
        }

        // Fits in max_decoded (4096) but exceeds max_compressed (512).
        let err = crypto
            .seal("meta/oversized.rpm", &payload, 4096, 512)
            .unwrap_err();
        assert!(
            matches!(err, BundleError::TooLarge),
            "expected TooLarge when sealed RPB1 exceeds max_compressed, got {err:?}"
        );

        // Succeeds once max_compressed accommodates the framed ciphertext.
        let sealed = crypto
            .seal("meta/oversized.rpm", &payload, 4096, 4096)
            .expect("seal succeeds within max_compressed");
        assert!(sealed.len() <= 4096);
    }

    #[tokio::test]
    async fn warm_pod_tracks_and_enforces_min_bundle_gen_watermark_on_meta() {
        let dir = test_dir("min-bundle-gen-watermark");
        let storage = Arc::new(LocalDirStorage::new(&dir).unwrap());
        let crypto = StorageCrypto::new([0xcd; 32], None);
        let writer = BoardStore::new(storage.clone(), crypto.clone());
        let warm_pod = BoardStore::new(storage.clone(), crypto.clone());

        let board = BoardSecret::Legacy([0x66; 32]);
        let server_key = DeviceKey::from_seed(&[9; 32]);

        let c1 = writer
            .commit_state(
                &board,
                &server_key,
                empty_meta(&board, 0, Vec::new(), false),
                None,
                Some((empty_bundle(&board, 0, Vec::new(), false), None)),
                true,
                1_000,
            )
            .await
            .unwrap();
        let c2 = writer
            .commit_state(
                &board,
                &server_key,
                c1.meta,
                Some(c1.meta_etag),
                Some((c1.bundle.unwrap(), c1.bundle_etag)),
                true,
                2_000,
            )
            .await
            .unwrap();
        assert_eq!(c2.meta.meta_gen, 2);
        assert_eq!(c2.meta.min_bundle_gen, 2);

        // Warm pod loads ONLY meta (not bundle) — must still record high_bundle = 2.
        let (loaded_meta, loaded_etag) = warm_pod.load_meta(&board).await.unwrap();
        assert_eq!(loaded_meta.min_bundle_gen, 2);

        // Plant a meta object with higher meta_gen (3) but rolled-back min_bundle_gen (1).
        let mkey = meta_key(&board.topic());
        let mut rolled_back_meta = empty_meta(&board, 3, Vec::new(), false);
        rolled_back_meta.min_bundle_gen = 1;
        let rolled_back_bytes = crypto
            .seal(
                &mkey,
                &rolled_back_meta,
                MAX_META_DECODED,
                MAX_META_COMPRESSED,
            )
            .unwrap();
        storage
            .put_if_match(&mkey, rolled_back_bytes, &loaded_etag)
            .await
            .unwrap();

        let err = warm_pod.load_meta(&board).await.unwrap_err();
        assert!(
            matches!(err, BundleError::Rollback(_)),
            "load_meta must reject min_bundle_gen < high_bundle, got {err:?}"
        );

        let err = warm_pod
            .commit_state(
                &board,
                &server_key,
                rolled_back_meta,
                Some(loaded_etag),
                None,
                false,
                3_000,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, BundleError::Rollback(_)),
            "commit_state must reject min_bundle_gen < high_bundle, got {err:?}"
        );

        // Also verify !state_changed commit_state raises high_bundle to next_meta.min_bundle_gen.
        let meta_only_pod = BoardStore::new(storage.clone(), crypto.clone());
        let mut restored_meta = empty_meta(&board, 4, Vec::new(), false);
        restored_meta.min_bundle_gen = 2;
        let cur_obj = storage.get(&mkey, MAX_META_COMPRESSED).await.unwrap();
        let meta_only_res = meta_only_pod
            .commit_state(
                &board,
                &server_key,
                restored_meta,
                Some(cur_obj.etag),
                None,
                false,
                4_000,
            )
            .await
            .unwrap();
        assert_eq!(meta_only_res.meta.min_bundle_gen, 2);
        let mut lower_min = empty_meta(&board, 6, Vec::new(), false);
        lower_min.min_bundle_gen = 1;
        let err = meta_only_pod
            .commit_state(
                &board,
                &server_key,
                lower_min,
                Some(meta_only_res.meta_etag),
                None,
                false,
                5_000,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, BundleError::Rollback(_)),
            "!state_changed commit_state must raise high_bundle watermark, got {err:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn commit_state_rejects_invalid_epoch_announce_before_step_1() {
        let dir = test_dir("invalid-epoch-pre-step1");
        let storage = Arc::new(LocalDirStorage::new(&dir).unwrap());
        let crypto = StorageCrypto::new([0xde; 32], None);
        let store = BoardStore::new(storage.clone(), crypto);

        let board = BoardSecret::Legacy([0x77; 32]);
        let admin = DeviceKey::from_seed(&[1; 32]);
        let server_key = DeviceKey::from_seed(&[2; 32]);

        let mut trust_log = TrustLog::new();
        trust_log.set_board(BoardBinding::from_secret(&board));
        let trust_entries = vec![
            admin.genesis(),
            admin.set_access(
                riftpipe_core::security::epoch::AccessMode::Restricted,
                1,
                [0x01; 16],
            ),
            admin.grant(server_key.id(), riftpipe_core::security::identity::Role::Member, [0x02; 16]),
        ];
        for e in &trust_entries {
            assert!(trust_log.apply(e.clone()));
        }

        let mut admin_epochs = EpochBook::new(&admin);
        assert!(admin_epochs.learn_request(&JoinRequest::create(&server_key, "server")));
        let m1 = admin_epochs.maintain(&admin, &trust_log);
        let mut bad_announces = m1.announces;
        assert!(!bad_announces.is_empty());
        // Corrupt the announce signature so verify_epochs_with_enc rejects it.
        bad_announces[0].sig[0] ^= 0xff;

        let mut bad_bundle = empty_bundle(&board, 0, trust_entries.clone(), true);
        bad_bundle.epochs = bad_announces;

        let err = store
            .commit_state(
                &board,
                &server_key,
                empty_meta(&board, 0, trust_entries, true),
                None,
                Some((bad_bundle, None)),
                true,
                1_000,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, BundleError::Invalid(_)),
            "expected Invalid for tampered EpochAnnounce, got {err:?}"
        );

        // Nothing should have been written to storage (Step 1 never ran).
        assert!(matches!(
            storage.get(&bundle_key(&board.topic()), MAX_BUNDLE_COMPRESSED).await,
            Err(StorageError::NotFound)
        ));
        assert!(matches!(
            storage.get(&meta_key(&board.topic()), MAX_META_COMPRESSED).await,
            Err(StorageError::NotFound)
        ));
        assert!(matches!(
            storage.get(&head_key(&board), 1024).await,
            Err(StorageError::NotFound)
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn commit_state_preserves_meta_claimed_and_trust_across_concurrent_commits() {
        let dir = test_dir("concurrent-claimed-trust");
        let storage = Arc::new(LocalDirStorage::new(&dir).unwrap());
        let crypto = StorageCrypto::new([0xef; 32], None);
        let store_a = BoardStore::new(storage.clone(), crypto.clone());
        let store_b = BoardStore::new(storage.clone(), crypto.clone());

        let board = BoardSecret::Legacy([0x88; 32]);
        let admin = DeviceKey::from_seed(&[1; 32]);
        let server_key = DeviceKey::from_seed(&[2; 32]);
        let enc_key = ClientEncKey::from_seed(&server_key.seed());

        // Seed unclaimed board (meta_gen=1, bundle_gen=1, claimed=false, trust=[]).
        let mut seed_sync = Syncer::new("seed");
        seed_sync.local_text("board.md", "v0\n").unwrap();
        let mut seed_bundle = empty_bundle(&board, 0, Vec::new(), false);
        seed_bundle.durable_paths = seed_sync.all_durable();
        seed_bundle.files = seed_sync.materialize_files();

        let seed = store_a
            .commit_state(
                &board,
                &server_key,
                empty_meta(&board, 0, Vec::new(), false),
                None,
                Some((seed_bundle, None)),
                true,
                1_000,
            )
            .await
            .unwrap();
        assert!(!seed.meta.claimed);

        // Writer A concurrently claims the board and restricts access via a meta-only commit.
        let mut trust_log = TrustLog::new();
        trust_log.set_board(BoardBinding::from_secret(&board));
        let trust_entries = vec![
            admin.genesis(),
            admin.set_access(
                riftpipe_core::security::epoch::AccessMode::Restricted,
                1,
                [0x01; 16],
            ),
            admin.grant(server_key.id(), riftpipe_core::security::identity::Role::Member, [0x02; 16]),
        ];
        for e in &trust_entries {
            assert!(trust_log.apply(e.clone()));
        }
        let mut claim_meta = seed.meta.clone();
        claim_meta.claimed = true;
        claim_meta.auth_caught_up = true;
        claim_meta.trust = trust_entries.clone();

        let claimed_res = store_a
            .commit_state(
                &board,
                &server_key,
                claim_meta,
                Some(seed.meta_etag.clone()),
                None,
                false,
                2_000,
            )
            .await
            .unwrap();
        assert!(claimed_res.meta.claimed);
        assert_eq!(claimed_res.meta.trust.len(), trust_entries.len());

        // Writer B starts from the stale unclaimed seed snapshot and writes a file edit.
        // Step 1 succeeds against stale bundle_etag; Step 2 hits PreconditionFailed,
        // reloads claimed_res.meta, and retries — it must propagate claimed/trust into
        // next_bundle before Step 1 and seal Step 3 head under Restricted mode.
        let mut edit_bundle = seed.bundle.unwrap();
        let mut edit_sync = restore_syncer(&edit_bundle.durable_paths, &edit_bundle.files, 2_500);
        edit_sync.local_text("note.md", "concurrent\n").unwrap();
        edit_bundle.durable_paths = edit_sync.all_durable();
        edit_bundle.files = edit_sync.materialize_files();
        assert!(!edit_bundle.claimed);
        assert!(edit_bundle.trust.is_empty());

        let merged_res = store_b
            .commit_state(
                &board,
                &server_key,
                seed.meta,
                Some(seed.meta_etag),
                Some((edit_bundle, seed.bundle_etag)),
                true,
                3_000,
            )
            .await
            .unwrap();

        assert!(merged_res.meta.claimed, "meta must retain claimed=true");
        assert!(
            merged_res.meta.auth_caught_up,
            "meta must retain auth_caught_up=true"
        );
        assert_eq!(merged_res.meta.trust.len(), trust_entries.len());

        let final_bundle = merged_res.bundle.expect("merged bundle present");
        assert!(final_bundle.claimed, "bundle must retain claimed=true");
        assert!(
            final_bundle.auth_caught_up,
            "bundle must retain auth_caught_up=true"
        );
        assert_eq!(final_bundle.trust.len(), trust_entries.len());

        // Cold pod reloads both meta and bundle and sees claimed=true and full trust.
        let cold = BoardStore::new(storage.clone(), crypto);
        let (reloaded_meta, _) = cold.load_meta(&board).await.unwrap();
        let (reloaded_bundle, _) = cold.load_bundle(&board, &reloaded_meta, &enc_key).await.unwrap();
        assert!(reloaded_meta.claimed && reloaded_bundle.claimed);
        assert_eq!(reloaded_bundle.trust.len(), trust_entries.len());

        // Step 3 head MUST NOT leak state_box under BoardSecret (mode is Restricted,
        // no epoch key held yet so state_box is sealed with random noise / non-BoardSecret).
        let head_obj = storage.get(&head_key(&board), 1024).await.unwrap();
        let outer = head::open_head_outer(&board, &head_obj.bytes).unwrap();
        let outsider_epochs = EpochBook::new(&DeviceKey::from_seed(&[99; 32]));
        assert!(
            head::open_head_state(
                &board,
                riftpipe_core::security::epoch::AccessMode::LinkEditor,
                &outer,
                &outsider_epochs,
            )
            .is_none(),
            "Restricted head must not be decryptable as LinkEditor under BoardSecret"
        );
        assert!(
            head::open_head_state(
                &board,
                riftpipe_core::security::epoch::AccessMode::Restricted,
                &outer,
                &outsider_epochs,
            )
            .is_none(),
            "outsider must not decrypt Restricted head state_box"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
