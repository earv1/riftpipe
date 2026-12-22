//! Zero-knowledge offline pickup storage with atomic CAS `max_uses`, TTL expiry,
//! per-claim blob download leases, capability/admin revocation, and background reaping.
//!
//! All server-side metadata (`pickups/<id>/meta.enc` and `pickups/index.enc`) is
//! encrypted at rest via [`StorageCrypto::seal`] / [`StorageCrypto::open`]. Envelope
//! ciphertexts and blob chunks are already end-to-end encrypted by the sender under
//! keys derived from the `inv1.` secret, which the server never sees.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex as StdMutex};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;
use zeroize::Zeroize;

use riftpipe_core::security::pickup::{
    constant_time_eq_32, verify_claim_token, verify_revoke_token, MAX_PICKUP_BLOBS,
    MAX_PICKUP_CHUNKS_PER_BLOB,
};

use crate::server::bundle::{BundleError, StorageCrypto};
use crate::server::storage::{Storage, StorageError};

pub const PICKUP_FORMAT_V1: u32 = 1;
pub const PICKUP_INDEX_KEY: &str = "pickups/index.enc";
pub const DEFAULT_MAX_PICKUPS: usize = 128;
pub const DEFAULT_MAX_PICKUP_ENVELOPE_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_MAX_PICKUP_BLOB_BYTES: u64 = 512 * 1024 * 1024;
pub const DEFAULT_MAX_TOTAL_PICKUP_BYTES: u64 = 4 * 1024 * 1024 * 1024;
pub const DEFAULT_MAX_PICKUP_TTL_SECS: u64 = 7 * 24 * 60 * 60;
pub const PICKUP_BLOB_LEASE_MS: u64 = 15 * 60 * 1000;
pub const MAX_ACTIVE_LEASES: usize = 16;
pub const MAX_PICKUP_CLAIM_RETRIES: usize = 5;
pub const MAX_PICKUP_CHUNK_CIPHERTEXT_BYTES: usize =
    (riftpipe_core::sync::blob::MAX_CHUNK_SIZE as usize) + 4096;
pub const MAX_PICKUP_META_COMPRESSED: usize = 256 * 1024;
pub const MAX_PICKUP_META_DECODED: usize = 1024 * 1024;
pub const MAX_PICKUP_INDEX_COMPRESSED: usize = 4 * 1024 * 1024;
pub const MAX_PICKUP_INDEX_DECODED: usize = 16 * 1024 * 1024;

const CTX_LEASE_HASH: &str = "riftpipe.pickup.v1.lease_hash";
const MAX_INDEX_CAS_RETRIES: usize = 5;

/// Validate a 64-character lowercase hexadecimal 32-byte identifier.
pub fn is_valid_hex_32(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn pickup_meta_key(pickup_id_hex: &str) -> String {
    format!("pickups/{pickup_id_hex}/meta.enc")
}

pub fn pickup_envelope_key(pickup_id_hex: &str) -> String {
    format!("pickups/{pickup_id_hex}/envelope.enc")
}

pub fn pickup_blob_chunk_key(
    pickup_id_hex: &str,
    blinded_blob_id_hex: &str,
    chunk_index: u32,
) -> String {
    format!("pickups/{pickup_id_hex}/blobs/{blinded_blob_id_hex}/{chunk_index}.bin")
}

/// Configurable server-side quotas and TTL ceiling for offline pickups.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickupLimits {
    pub max_pickups: usize,
    pub max_envelope_bytes: usize,
    pub max_blob_bytes: u64,
    pub max_total_bytes: u64,
    pub max_ttl_ms: u64,
}

impl Default for PickupLimits {
    fn default() -> Self {
        Self {
            max_pickups: DEFAULT_MAX_PICKUPS,
            max_envelope_bytes: DEFAULT_MAX_PICKUP_ENVELOPE_BYTES,
            max_blob_bytes: DEFAULT_MAX_PICKUP_BLOB_BYTES,
            max_total_bytes: DEFAULT_MAX_TOTAL_PICKUP_BYTES,
            max_ttl_ms: DEFAULT_MAX_PICKUP_TTL_SECS.saturating_mul(1000),
        }
    }
}

/// Descriptor for a single blinded blob belonging to a committed pickup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PickupBlobDescriptor {
    pub blinded_blob_id_hex: String,
    pub chunk_count: u32,
    pub total_ciphertext_bytes: u64,
}

/// Active time-bounded download lease issued to a successful pickup claimer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveLease {
    pub lease_hash: [u8; 32],
    pub expires_at_ms: u64,
}

/// Encrypted-at-rest metadata for a single committed pickup (`pickups/<id>/meta.enc`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PickupMetaV1 {
    pub format: u32,
    pub pickup_id_hex: String,
    pub claim_token_hash: [u8; 32],
    pub revoke_token_hash: [u8; 32],
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    pub max_uses: Option<u32>,
    pub remaining_uses: Option<u32>,
    pub claim_count: u64,
    pub envelope_bytes: u64,
    pub blobs: Vec<PickupBlobDescriptor>,
    pub active_leases: Vec<ActiveLease>,
}

/// Compact index entry for quota accounting and background expiry reaping.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PickupIndexEntry {
    pub expires_at_ms: u64,
    pub total_bytes: u64,
    pub blobs: Vec<(String, u32)>,
}

/// Encrypted-at-rest pickup index (`pickups/index.enc`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PickupIndexV1 {
    pub format: u32,
    pub entries: BTreeMap<String, PickupIndexEntry>,
}

/// Input for [`PickupStore::commit_pickup`].
pub struct CommitPickupInput {
    pub pickup_id_hex: String,
    pub claim_token_hash: [u8; 32],
    pub revoke_token_hash: [u8; 32],
    pub expires_at_ms: u64,
    pub max_uses: Option<u32>,
    pub envelope_ciphertext: Vec<u8>,
    pub blobs: Vec<PickupBlobDescriptor>,
}

/// Result of a successful [`PickupStore::claim_pickup`].
pub struct ClaimedPickup {
    pub envelope_ciphertext: Vec<u8>,
    pub remaining_uses: Option<u32>,
    pub expires_at_ms: u64,
    pub lease_token: Option<[u8; 32]>,
}

impl fmt::Debug for ClaimedPickup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClaimedPickup")
            .field("envelope_len", &self.envelope_ciphertext.len())
            .field("remaining_uses", &self.remaining_uses)
            .field("expires_at_ms", &self.expires_at_ms)
            .field("has_lease_token", &self.lease_token.is_some())
            .finish()
    }
}

impl Drop for ClaimedPickup {
    fn drop(&mut self) {
        if let Some(tok) = &mut self.lease_token {
            tok.zeroize();
        }
    }
}

/// Errors returned by [`PickupStore`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickupStoreError {
    BadRequest(String),
    Unauthorized,
    NotFound,
    Conflict(String),
    Gone(String),
    PayloadTooLarge(String),
    TooManyRequests(String),
    Internal(String),
}

impl fmt::Display for PickupStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadRequest(msg) => write!(f, "bad pickup request: {msg}"),
            Self::Unauthorized => write!(f, "unauthorized"),
            Self::NotFound => write!(f, "pickup not found"),
            Self::Conflict(msg) => write!(f, "pickup conflict: {msg}"),
            Self::Gone(msg) => write!(f, "pickup gone: {msg}"),
            Self::PayloadTooLarge(msg) => write!(f, "pickup payload too large: {msg}"),
            Self::TooManyRequests(msg) => write!(f, "pickup limit reached: {msg}"),
            Self::Internal(msg) => write!(f, "pickup store error: {msg}"),
        }
    }
}

impl std::error::Error for PickupStoreError {}

impl From<BundleError> for PickupStoreError {
    fn from(err: BundleError) -> Self {
        match err {
            BundleError::TooLarge => Self::PayloadTooLarge("object exceeds size limit".to_string()),
            other => Self::Internal(other.to_string()),
        }
    }
}

impl From<StorageError> for PickupStoreError {
    fn from(err: StorageError) -> Self {
        match err {
            StorageError::NotFound => Self::NotFound,
            StorageError::PreconditionFailed => {
                Self::Conflict("concurrent modification conflict".to_string())
            }
            StorageError::TooLarge => {
                Self::PayloadTooLarge("object exceeds size limit".to_string())
            }
            other => Self::Internal(other.to_string()),
        }
    }
}

/// Server-side zero-knowledge pickup store backed by [`Storage`] and [`StorageCrypto`].
///
/// # Lock-ordering invariant
/// Whenever both a per-pickup lock and `index_lock` are needed, `pickup_lock(id)` MUST be
/// acquired BEFORE `index_lock` (never `index_lock` -> `pickup_lock`). `reap_expired`
/// snapshots the index under `index_lock`, drops `index_lock`, and then acquires each
/// `pickup_lock(id)` before taking `index_lock` again to prune the entry.
pub struct PickupStore {
    storage: Arc<dyn Storage>,
    crypto: StorageCrypto,
    limits: PickupLimits,
    index_lock: AsyncMutex<()>,
    pickup_locks: StdMutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl PickupStore {
    pub fn new(storage: Arc<dyn Storage>, crypto: StorageCrypto, limits: PickupLimits) -> Self {
        Self {
            storage,
            crypto,
            limits,
            index_lock: AsyncMutex::new(()),
            pickup_locks: StdMutex::new(HashMap::new()),
        }
    }

    pub fn limits(&self) -> &PickupLimits {
        &self.limits
    }

    fn pickup_lock(&self, pickup_id_hex: &str) -> Arc<AsyncMutex<()>> {
        let mut guard = self.pickup_locks.lock().expect("pickup_locks mutex");
        if guard.len() > 2048 {
            guard.retain(|_, v| Arc::strong_count(v) > 1);
        }
        Arc::clone(
            guard
                .entry(pickup_id_hex.to_string())
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    /// Stage a single encrypted blob chunk before [`Self::commit_pickup`].
    pub async fn stage_blob_chunk(
        &self,
        pickup_id_hex: &str,
        blinded_blob_id_hex: &str,
        chunk_index: u32,
        ciphertext: Vec<u8>,
    ) -> Result<(), PickupStoreError> {
        if !is_valid_hex_32(pickup_id_hex) {
            return Err(PickupStoreError::BadRequest("invalid pickup_id".to_string()));
        }
        if !is_valid_hex_32(blinded_blob_id_hex) {
            return Err(PickupStoreError::BadRequest(
                "invalid blinded_blob_id".to_string(),
            ));
        }
        if chunk_index >= MAX_PICKUP_CHUNKS_PER_BLOB {
            return Err(PickupStoreError::BadRequest(
                "chunk_index exceeds maximum".to_string(),
            ));
        }
        if ciphertext.is_empty() {
            return Err(PickupStoreError::BadRequest(
                "blob chunk ciphertext cannot be empty".to_string(),
            ));
        }
        if ciphertext.len() > MAX_PICKUP_CHUNK_CIPHERTEXT_BYTES {
            return Err(PickupStoreError::PayloadTooLarge(
                "blob chunk exceeds maximum size".to_string(),
            ));
        }

        let lock = self.pickup_lock(pickup_id_hex);
        let _guard = lock.lock().await;

        // Reject staging once the pickup has already been committed.
        match self
            .storage
            .get(&pickup_meta_key(pickup_id_hex), MAX_PICKUP_META_COMPRESSED)
            .await
        {
            Ok(_) => {
                return Err(PickupStoreError::Conflict(
                    "pickup already committed".to_string(),
                ));
            }
            Err(StorageError::NotFound) => {}
            Err(e) => return Err(PickupStoreError::from(e)),
        }

        let key = pickup_blob_chunk_key(pickup_id_hex, blinded_blob_id_hex, chunk_index);
        match self.storage.put_if_absent(&key, ciphertext).await {
            Ok(_) => Ok(()),
            Err(StorageError::PreconditionFailed) => Err(PickupStoreError::Conflict(
                "blob chunk already staged".to_string(),
            )),
            Err(e) => Err(PickupStoreError::from(e)),
        }
    }

    /// Atomically validate and commit a pickup envelope and its staged blob descriptors.
    pub async fn commit_pickup(
        &self,
        req: CommitPickupInput,
        now_ms: u64,
    ) -> Result<(), PickupStoreError> {
        if !is_valid_hex_32(&req.pickup_id_hex) {
            return Err(PickupStoreError::BadRequest("invalid pickup_id".to_string()));
        }
        if req.expires_at_ms <= now_ms {
            return Err(PickupStoreError::BadRequest(
                "expires_at_ms must be in the future".to_string(),
            ));
        }
        if req.expires_at_ms.saturating_sub(now_ms) > self.limits.max_ttl_ms {
            return Err(PickupStoreError::BadRequest(
                "pickup TTL exceeds server maximum".to_string(),
            ));
        }
        if req.max_uses == Some(0) {
            return Err(PickupStoreError::BadRequest(
                "max_uses must be at least 1".to_string(),
            ));
        }
        if req.envelope_ciphertext.is_empty() {
            return Err(PickupStoreError::BadRequest(
                "envelope ciphertext cannot be empty".to_string(),
            ));
        }
        if req.envelope_ciphertext.len() > self.limits.max_envelope_bytes {
            return Err(PickupStoreError::PayloadTooLarge(
                "envelope exceeds server maximum".to_string(),
            ));
        }
        if req.blobs.len() > MAX_PICKUP_BLOBS {
            return Err(PickupStoreError::BadRequest(
                "too many blobs in pickup".to_string(),
            ));
        }

        let mut seen_blobs = HashSet::with_capacity(req.blobs.len());
        let mut declared_blob_bytes: u64 = 0;
        for desc in &req.blobs {
            if !is_valid_hex_32(&desc.blinded_blob_id_hex) {
                return Err(PickupStoreError::BadRequest(
                    "invalid blinded_blob_id in blob descriptor".to_string(),
                ));
            }
            if !seen_blobs.insert(desc.blinded_blob_id_hex.as_str()) {
                return Err(PickupStoreError::BadRequest(
                    "duplicate blinded_blob_id in blob descriptors".to_string(),
                ));
            }
            if desc.chunk_count == 0 || desc.chunk_count > MAX_PICKUP_CHUNKS_PER_BLOB {
                return Err(PickupStoreError::BadRequest(
                    "invalid chunk_count in blob descriptor".to_string(),
                ));
            }
            declared_blob_bytes = declared_blob_bytes
                .checked_add(desc.total_ciphertext_bytes)
                .ok_or_else(|| {
                    PickupStoreError::PayloadTooLarge("blob size overflow".to_string())
                })?;
            if declared_blob_bytes > self.limits.max_blob_bytes {
                return Err(PickupStoreError::PayloadTooLarge(
                    "pickup blobs exceed server maximum".to_string(),
                ));
            }
        }

        // Verify every declared blob chunk exists in storage and matches declared byte count
        // before publishing `meta.enc`.
        let mut verified_blob_bytes: u64 = 0;
        for desc in &req.blobs {
            let mut blob_actual_bytes: u64 = 0;
            for idx in 0..desc.chunk_count {
                let key =
                    pickup_blob_chunk_key(&req.pickup_id_hex, &desc.blinded_blob_id_hex, idx);
                let obj = match self
                    .storage
                    .get(&key, MAX_PICKUP_CHUNK_CIPHERTEXT_BYTES)
                    .await
                {
                    Ok(obj) => obj,
                    Err(StorageError::NotFound) => {
                        return Err(PickupStoreError::BadRequest(
                            "missing staged blob chunk".to_string(),
                        ));
                    }
                    Err(e) => return Err(PickupStoreError::from(e)),
                };
                blob_actual_bytes = blob_actual_bytes
                    .checked_add(obj.bytes.len() as u64)
                    .ok_or_else(|| {
                        PickupStoreError::PayloadTooLarge("blob size overflow".to_string())
                    })?;
            }
            if blob_actual_bytes != desc.total_ciphertext_bytes {
                return Err(PickupStoreError::BadRequest(
                    "staged blob size mismatch".to_string(),
                ));
            }
            verified_blob_bytes = verified_blob_bytes
                .checked_add(blob_actual_bytes)
                .ok_or_else(|| {
                    PickupStoreError::PayloadTooLarge("blob size overflow".to_string())
                })?;
            if verified_blob_bytes > self.limits.max_blob_bytes {
                return Err(PickupStoreError::PayloadTooLarge(
                    "pickup blobs exceed server maximum".to_string(),
                ));
            }
        }

        let envelope_bytes = req.envelope_ciphertext.len() as u64;
        let new_total_bytes = envelope_bytes
            .checked_add(verified_blob_bytes)
            .ok_or_else(|| PickupStoreError::PayloadTooLarge("pickup size overflow".to_string()))?;

        let pickup_lock = self.pickup_lock(&req.pickup_id_hex);
        let _pickup_guard = pickup_lock.lock().await;
        let _index_guard = self.index_lock.lock().await;

        let (mut index, index_etag) = self.load_index().await?;
        let expired_ids: Vec<(String, PickupIndexEntry)> = index
            .entries
            .iter()
            .filter(|(_, e)| e.expires_at_ms <= now_ms)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (expired_id, entry) in expired_ids {
            if expired_id != req.pickup_id_hex {
                self.delete_pickup_objects_from_index(&expired_id, &entry)
                    .await;
                index.entries.remove(&expired_id);
            }
        }

        if index.entries.contains_key(&req.pickup_id_hex) {
            return Err(PickupStoreError::Conflict(
                "pickup already exists".to_string(),
            ));
        }

        if index.entries.len() >= self.limits.max_pickups {
            return Err(PickupStoreError::TooManyRequests(
                "maximum active pickups reached".to_string(),
            ));
        }

        let active_total_bytes: u64 = index
            .entries
            .values()
            .fold(0u64, |acc, e| acc.saturating_add(e.total_bytes));
        if active_total_bytes.saturating_add(new_total_bytes) > self.limits.max_total_bytes {
            return Err(PickupStoreError::TooManyRequests(
                "pickup storage quota exceeded".to_string(),
            ));
        }

        let env_key = pickup_envelope_key(&req.pickup_id_hex);
        match self
            .storage
            .put_if_absent(&env_key, req.envelope_ciphertext)
            .await
        {
            Ok(_) => {}
            Err(StorageError::PreconditionFailed) => {
                return Err(PickupStoreError::Conflict(
                    "pickup envelope already exists".to_string(),
                ));
            }
            Err(e) => return Err(PickupStoreError::from(e)),
        }

        let meta_key = pickup_meta_key(&req.pickup_id_hex);
        let meta = PickupMetaV1 {
            format: PICKUP_FORMAT_V1,
            pickup_id_hex: req.pickup_id_hex.clone(),
            claim_token_hash: req.claim_token_hash,
            revoke_token_hash: req.revoke_token_hash,
            created_at_ms: now_ms,
            expires_at_ms: req.expires_at_ms,
            max_uses: req.max_uses,
            remaining_uses: req.max_uses,
            claim_count: 0,
            envelope_bytes,
            blobs: req.blobs.clone(),
            active_leases: Vec::new(),
        };
        let sealed_meta = match self.crypto.seal(
            &meta_key,
            &meta,
            MAX_PICKUP_META_DECODED,
            MAX_PICKUP_META_COMPRESSED,
        ) {
            Ok(b) => b,
            Err(e) => {
                let _ = self.storage.delete(&env_key).await;
                return Err(PickupStoreError::from(e));
            }
        };

        if let Err(e) = self.storage.put_if_absent(&meta_key, sealed_meta).await {
            let _ = self.storage.delete(&env_key).await;
            return match e {
                StorageError::PreconditionFailed => Err(PickupStoreError::Conflict(
                    "pickup already committed".to_string(),
                )),
                other => Err(PickupStoreError::from(other)),
            };
        }

        let index_entry = PickupIndexEntry {
            expires_at_ms: req.expires_at_ms,
            total_bytes: new_total_bytes,
            blobs: req
                .blobs
                .iter()
                .map(|b| (b.blinded_blob_id_hex.clone(), b.chunk_count))
                .collect(),
        };
        self.save_index_with_entry(
            index,
            index_etag,
            req.pickup_id_hex,
            Some(index_entry),
        )
        .await?;

        Ok(())
    }

    /// Atomically claim a pickup using `claim_token`, enforcing TTL, `max_uses`, and
    /// issuing a time-bounded blob download lease when blobs are present.
    ///
    /// Security invariant: any invalid `claim_token` returns [`PickupStoreError::NotFound`]
    /// identically whether the pickup is nonexistent, live, expired, or exhausted.
    pub async fn claim_pickup(
        &self,
        pickup_id_hex: &str,
        claim_token: &[u8; 32],
        now_ms: u64,
    ) -> Result<ClaimedPickup, PickupStoreError> {
        if !is_valid_hex_32(pickup_id_hex) {
            return Err(PickupStoreError::NotFound);
        }

        let lock = self.pickup_lock(pickup_id_hex);
        let _guard = lock.lock().await;

        let meta_key = pickup_meta_key(pickup_id_hex);

        for attempt in 0..MAX_PICKUP_CLAIM_RETRIES {
            let obj = match self
                .storage
                .get(&meta_key, MAX_PICKUP_META_COMPRESSED)
                .await
            {
                Ok(obj) => obj,
                Err(StorageError::NotFound) => return Err(PickupStoreError::NotFound),
                Err(e) => return Err(PickupStoreError::from(e)),
            };
            let etag = obj.etag;
            let mut meta: PickupMetaV1 =
                self.crypto
                    .open(&meta_key, &obj.bytes, MAX_PICKUP_META_DECODED)?;
            if meta.format != PICKUP_FORMAT_V1 {
                return Err(PickupStoreError::Internal(format!(
                    "unsupported pickup meta format {}",
                    meta.format
                )));
            }

            // Constant-time claim token check BEFORE any expiry/exhaustion check so wrong
            // claim tokens never distinguish nonexistent, live, expired, or exhausted pickups.
            if !verify_claim_token(claim_token, &meta.claim_token_hash) {
                return Err(PickupStoreError::NotFound);
            }

            meta.active_leases
                .retain(|lease| lease.expires_at_ms > now_ms);

            if now_ms >= meta.expires_at_ms {
                self.delete_pickup_internal(&meta).await;
                return Err(PickupStoreError::Gone("pickup expired".to_string()));
            }
            if meta.remaining_uses == Some(0) {
                return Err(PickupStoreError::Gone("pickup exhausted".to_string()));
            }

            meta.remaining_uses = meta.remaining_uses.map(|n| n.saturating_sub(1));
            meta.claim_count = meta.claim_count.saturating_add(1);

            let lease_token = if !meta.blobs.is_empty() {
                if meta.active_leases.len() >= MAX_ACTIVE_LEASES {
                    return Err(PickupStoreError::TooManyRequests(
                        "too many concurrent blob leases".to_string(),
                    ));
                }
                let token: [u8; 32] = rand::random();
                let lease_hash = blake3::derive_key(CTX_LEASE_HASH, &token);
                let lease_expires = meta
                    .expires_at_ms
                    .min(now_ms.saturating_add(PICKUP_BLOB_LEASE_MS));
                meta.active_leases.push(ActiveLease {
                    lease_hash,
                    expires_at_ms: lease_expires,
                });
                Some(token)
            } else {
                None
            };

            let sealed_meta = self.crypto.seal(
                &meta_key,
                &meta,
                MAX_PICKUP_META_DECODED,
                MAX_PICKUP_META_COMPRESSED,
            )?;

            match self.storage.put_if_match(&meta_key, sealed_meta, &etag).await {
                Ok(_) => {
                    let env_obj = self
                        .storage
                        .get(
                            &pickup_envelope_key(pickup_id_hex),
                            self.limits.max_envelope_bytes,
                        )
                        .await?;

                    if meta.remaining_uses == Some(0) && meta.blobs.is_empty() {
                        // Erase envelope payload immediately; leave exhausted meta.enc
                        // (remaining_uses = 0) so concurrent/late valid-token claimants
                        // receive 410 Gone until `reap_expired` sweeps the tombstone.
                        let _ = self
                            .storage
                            .delete(&pickup_envelope_key(pickup_id_hex))
                            .await;
                    }

                    return Ok(ClaimedPickup {
                        envelope_ciphertext: env_obj.bytes,
                        remaining_uses: meta.remaining_uses,
                        expires_at_ms: meta.expires_at_ms,
                        lease_token,
                    });
                }
                Err(StorageError::PreconditionFailed)
                    if attempt + 1 < MAX_PICKUP_CLAIM_RETRIES =>
                {
                    continue;
                }
                Err(e) => return Err(PickupStoreError::from(e)),
            }
        }

        Err(PickupStoreError::Conflict(
            "pickup claim contention".to_string(),
        ))
    }

    /// Fetch an encrypted blob chunk authorized by a valid, non-expired download lease.
    pub async fn get_blob_chunk(
        &self,
        pickup_id_hex: &str,
        blinded_blob_id_hex: &str,
        chunk_index: u32,
        lease_token: &[u8; 32],
        now_ms: u64,
    ) -> Result<Vec<u8>, PickupStoreError> {
        if !is_valid_hex_32(pickup_id_hex) || !is_valid_hex_32(blinded_blob_id_hex) {
            return Err(PickupStoreError::NotFound);
        }

        let meta_key = pickup_meta_key(pickup_id_hex);
        let obj = match self
            .storage
            .get(&meta_key, MAX_PICKUP_META_COMPRESSED)
            .await
        {
            Ok(obj) => obj,
            Err(StorageError::NotFound) => return Err(PickupStoreError::NotFound),
            Err(e) => return Err(PickupStoreError::from(e)),
        };
        let meta: PickupMetaV1 =
            self.crypto
                .open(&meta_key, &obj.bytes, MAX_PICKUP_META_DECODED)?;

        let presented_hash = blake3::derive_key(CTX_LEASE_HASH, lease_token);
        let mut lease_valid = false;
        for lease in &meta.active_leases {
            let eq = constant_time_eq_32(&presented_hash, &lease.lease_hash);
            if eq && lease.expires_at_ms > now_ms {
                lease_valid = true;
            }
        }
        if !lease_valid {
            return Err(PickupStoreError::Unauthorized);
        }

        if now_ms >= meta.expires_at_ms {
            return Err(PickupStoreError::Gone("pickup expired".to_string()));
        }

        let in_manifest = meta.blobs.iter().any(|b| {
            b.blinded_blob_id_hex == blinded_blob_id_hex && chunk_index < b.chunk_count
        });
        if !in_manifest {
            return Err(PickupStoreError::NotFound);
        }

        let chunk_key = pickup_blob_chunk_key(pickup_id_hex, blinded_blob_id_hex, chunk_index);
        let chunk_obj = self
            .storage
            .get(&chunk_key, MAX_PICKUP_CHUNK_CIPHERTEXT_BYTES)
            .await?;
        Ok(chunk_obj.bytes)
    }

    /// Release a download lease after the claimer has finished fetching all blob chunks.
    /// If `remaining_uses == Some(0)` and no other leases remain, immediately deletes the pickup.
    pub async fn complete_lease(
        &self,
        pickup_id_hex: &str,
        lease_token: &[u8; 32],
        now_ms: u64,
    ) -> Result<(), PickupStoreError> {
        if !is_valid_hex_32(pickup_id_hex) {
            return Err(PickupStoreError::NotFound);
        }

        let lock = self.pickup_lock(pickup_id_hex);
        let _guard = lock.lock().await;

        let meta_key = pickup_meta_key(pickup_id_hex);
        let presented_hash = blake3::derive_key(CTX_LEASE_HASH, lease_token);

        for attempt in 0..MAX_PICKUP_CLAIM_RETRIES {
            let obj = match self
                .storage
                .get(&meta_key, MAX_PICKUP_META_COMPRESSED)
                .await
            {
                Ok(obj) => obj,
                Err(StorageError::NotFound) => return Err(PickupStoreError::NotFound),
                Err(e) => return Err(PickupStoreError::from(e)),
            };
            let etag = obj.etag;
            let mut meta: PickupMetaV1 =
                self.crypto
                    .open(&meta_key, &obj.bytes, MAX_PICKUP_META_DECODED)?;

            let mut matched = false;
            let mut remaining_leases = Vec::with_capacity(meta.active_leases.len());
            for lease in meta.active_leases.drain(..) {
                let eq = constant_time_eq_32(&presented_hash, &lease.lease_hash);
                if eq {
                    matched = true;
                } else if lease.expires_at_ms > now_ms {
                    remaining_leases.push(lease);
                }
            }
            if !matched {
                return Err(PickupStoreError::Unauthorized);
            }
            meta.active_leases = remaining_leases;

            if meta.remaining_uses == Some(0) && meta.active_leases.is_empty() {
                self.delete_pickup_internal(&meta).await;
                return Ok(());
            }

            let sealed_meta = self.crypto.seal(
                &meta_key,
                &meta,
                MAX_PICKUP_META_DECODED,
                MAX_PICKUP_META_COMPRESSED,
            )?;
            match self.storage.put_if_match(&meta_key, sealed_meta, &etag).await {
                Ok(_) => return Ok(()),
                Err(StorageError::PreconditionFailed)
                    if attempt + 1 < MAX_PICKUP_CLAIM_RETRIES =>
                {
                    continue;
                }
                Err(e) => return Err(PickupStoreError::from(e)),
            }
        }

        Err(PickupStoreError::Conflict(
            "pickup lease completion contention".to_string(),
        ))
    }

    /// Revoke and delete a pickup using either its per-pickup `revoke_secret` capability
    /// or server admin authority.
    pub async fn revoke_pickup(
        &self,
        pickup_id_hex: &str,
        revoke_secret: Option<&[u8; 32]>,
        is_admin: bool,
    ) -> Result<(), PickupStoreError> {
        if !is_valid_hex_32(pickup_id_hex) {
            return Err(PickupStoreError::NotFound);
        }

        let lock = self.pickup_lock(pickup_id_hex);
        let _guard = lock.lock().await;

        let meta_key = pickup_meta_key(pickup_id_hex);
        let obj = match self
            .storage
            .get(&meta_key, MAX_PICKUP_META_COMPRESSED)
            .await
        {
            Ok(obj) => obj,
            Err(StorageError::NotFound) => return Err(PickupStoreError::NotFound),
            Err(e) => return Err(PickupStoreError::from(e)),
        };
        let meta: PickupMetaV1 =
            self.crypto
                .open(&meta_key, &obj.bytes, MAX_PICKUP_META_DECODED)?;

        if !is_admin {
            let Some(secret) = revoke_secret else {
                return Err(PickupStoreError::Unauthorized);
            };
            if !verify_revoke_token(secret, &meta.revoke_token_hash) {
                return Err(PickupStoreError::Unauthorized);
            }
        }

        self.delete_pickup_internal(&meta).await;
        Ok(())
    }

    /// Reap all expired or exhausted-with-expired-leases pickups from storage and the index.
    ///
    /// Preserves the canonical `pickup_lock(id) -> index_lock` lock hierarchy by snapshotting
    /// the index, releasing `index_lock`, and then re-verifying and deleting each candidate
    /// under its own `pickup_lock(id)` before updating the index.
    pub async fn reap_expired(&self, now_ms: u64) -> usize {
        let snapshot: Vec<(String, PickupIndexEntry)> = {
            let _index_guard = self.index_lock.lock().await;
            let Ok((index, _)) = self.load_index().await else {
                return 0;
            };
            index
                .entries
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        };

        let mut reaped = 0usize;
        for (pickup_id_hex, entry) in snapshot {
            let lock = self.pickup_lock(&pickup_id_hex);
            let _guard = lock.lock().await;

            let meta_key = pickup_meta_key(&pickup_id_hex);
            match self
                .storage
                .get(&meta_key, MAX_PICKUP_META_COMPRESSED)
                .await
            {
                Ok(obj) => {
                    if let Ok(meta) = self.crypto.open::<PickupMetaV1>(
                        &meta_key,
                        &obj.bytes,
                        MAX_PICKUP_META_DECODED,
                    ) {
                        let all_leases_expired = meta
                            .active_leases
                            .iter()
                            .all(|l| l.expires_at_ms <= now_ms);
                        if meta.expires_at_ms <= now_ms
                            || (meta.remaining_uses == Some(0) && all_leases_expired)
                        {
                            self.delete_pickup_internal(&meta).await;
                            reaped += 1;
                        }
                    }
                }
                Err(StorageError::NotFound) => {
                    self.delete_pickup_objects_from_index(&pickup_id_hex, &entry)
                        .await;
                    if self.remove_index_entry(&pickup_id_hex).await {
                        reaped += 1;
                    }
                }
                Err(_) => {}
            }
        }

        reaped
    }

    /// Delete all objects for `meta` and remove its index entry.
    /// Caller MUST hold `pickup_lock(&meta.pickup_id_hex)` and MUST NOT hold `index_lock`.
    async fn delete_pickup_internal(&self, meta: &PickupMetaV1) {
        self.delete_pickup_objects(meta).await;
        let _ = self.remove_index_entry(&meta.pickup_id_hex).await;
    }

    /// Remove a single entry from `PickupIndexV1` if present.
    /// Caller MUST hold `pickup_lock(pickup_id_hex)` and MUST NOT hold `index_lock`.
    async fn remove_index_entry(&self, pickup_id_hex: &str) -> bool {
        let _index_guard = self.index_lock.lock().await;
        if let Ok((index, etag)) = self.load_index().await {
            if !index.entries.contains_key(pickup_id_hex) {
                return false;
            }
            let _ = self
                .save_index_with_entry(index, etag, pickup_id_hex.to_string(), None)
                .await;
            return true;
        }
        false
    }

    async fn delete_pickup_objects(&self, meta: &PickupMetaV1) {
        for desc in &meta.blobs {
            for idx in 0..desc.chunk_count {
                let key = pickup_blob_chunk_key(
                    &meta.pickup_id_hex,
                    &desc.blinded_blob_id_hex,
                    idx,
                );
                let _ = self.storage.delete(&key).await;
            }
        }
        let _ = self
            .storage
            .delete(&pickup_envelope_key(&meta.pickup_id_hex))
            .await;
        let _ = self
            .storage
            .delete(&pickup_meta_key(&meta.pickup_id_hex))
            .await;
    }

    async fn delete_pickup_objects_from_index(
        &self,
        pickup_id_hex: &str,
        entry: &PickupIndexEntry,
    ) {
        for (blinded_blob_id_hex, chunk_count) in &entry.blobs {
            for idx in 0..*chunk_count {
                let key = pickup_blob_chunk_key(pickup_id_hex, blinded_blob_id_hex, idx);
                let _ = self.storage.delete(&key).await;
            }
        }
        let _ = self
            .storage
            .delete(&pickup_envelope_key(pickup_id_hex))
            .await;
        let _ = self
            .storage
            .delete(&pickup_meta_key(pickup_id_hex))
            .await;
    }

    async fn load_index(&self) -> Result<(PickupIndexV1, Option<String>), PickupStoreError> {
        match self
            .storage
            .get(PICKUP_INDEX_KEY, MAX_PICKUP_INDEX_COMPRESSED)
            .await
        {
            Ok(obj) => {
                let idx: PickupIndexV1 = self.crypto.open(
                    PICKUP_INDEX_KEY,
                    &obj.bytes,
                    MAX_PICKUP_INDEX_DECODED,
                )?;
                if idx.format != PICKUP_FORMAT_V1 {
                    return Err(PickupStoreError::Internal(format!(
                        "unsupported pickup index format {}",
                        idx.format
                    )));
                }
                Ok((idx, Some(obj.etag)))
            }
            Err(StorageError::NotFound) => Ok((
                PickupIndexV1 {
                    format: PICKUP_FORMAT_V1,
                    entries: BTreeMap::new(),
                },
                None,
            )),
            Err(e) => Err(PickupStoreError::from(e)),
        }
    }

    async fn save_index_with_entry(
        &self,
        mut index: PickupIndexV1,
        mut etag: Option<String>,
        pickup_id_hex: String,
        entry: Option<PickupIndexEntry>,
    ) -> Result<(), PickupStoreError> {
        for attempt in 0..MAX_INDEX_CAS_RETRIES {
            index.format = PICKUP_FORMAT_V1;
            match &entry {
                Some(e) => {
                    index.entries.insert(pickup_id_hex.clone(), e.clone());
                }
                None => {
                    index.entries.remove(&pickup_id_hex);
                }
            }
            let sealed = self.crypto.seal(
                PICKUP_INDEX_KEY,
                &index,
                MAX_PICKUP_INDEX_DECODED,
                MAX_PICKUP_INDEX_COMPRESSED,
            )?;
            let put_res = match &etag {
                Some(cur_etag) => {
                    self.storage
                        .put_if_match(PICKUP_INDEX_KEY, sealed, cur_etag)
                        .await
                }
                None => self.storage.put_if_absent(PICKUP_INDEX_KEY, sealed).await,
            };
            match put_res {
                Ok(_) => return Ok(()),
                Err(StorageError::PreconditionFailed)
                    if attempt + 1 < MAX_INDEX_CAS_RETRIES =>
                {
                    let (refreshed, refreshed_etag) = self.load_index().await?;
                    index = refreshed;
                    etag = refreshed_etag;
                }
                Err(e) => return Err(PickupStoreError::from(e)),
            }
        }
        Err(PickupStoreError::Conflict(
            "pickup index CAS contention".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::storage::LocalDirStorage;
    use riftpipe_core::security::pickup::{claim_token_hash, revoke_token_hash};
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let n: u64 = rand::random();
        let p = std::env::temp_dir().join(format!("riftpipe-pickup-{tag}-{n:x}"));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn make_store(dir: &std::path::Path, limits: PickupLimits) -> PickupStore {
        let storage: Arc<dyn Storage> = Arc::new(LocalDirStorage::new(dir).unwrap());
        let crypto = StorageCrypto::new([0x42; 32], None);
        PickupStore::new(storage, crypto, limits)
    }

    fn hex32(byte: u8) -> String {
        data_encoding::HEXLOWER.encode(&[byte; 32])
    }

    #[tokio::test]
    async fn pickup_ttl_expiry_and_reaper() {
        let dir = temp_dir("ttl-reaper");
        let store = make_store(&dir, PickupLimits::default());

        let pickup_id = hex32(0x11);
        let blob_id = hex32(0x22);
        let claim_token = [0x33; 32];
        let revoke_token = [0x44; 32];
        let now_ms = 1_700_000_000_000u64;
        let expires_at_ms = now_ms + 5_000;

        // Stage 2 blob chunks and commit.
        store
            .stage_blob_chunk(&pickup_id, &blob_id, 0, b"chunk-zero-cipher".to_vec())
            .await
            .unwrap();
        store
            .stage_blob_chunk(&pickup_id, &blob_id, 1, b"chunk-one-cipher".to_vec())
            .await
            .unwrap();
        store
            .commit_pickup(
                CommitPickupInput {
                    pickup_id_hex: pickup_id.clone(),
                    claim_token_hash: claim_token_hash(&claim_token),
                    revoke_token_hash: revoke_token_hash(&revoke_token),
                    expires_at_ms,
                    max_uses: Some(2),
                    envelope_ciphertext: b"envelope-ciphertext".to_vec(),
                    blobs: vec![PickupBlobDescriptor {
                        blinded_blob_id_hex: blob_id.clone(),
                        chunk_count: 2,
                        total_ciphertext_bytes: 33,
                    }],
                },
                now_ms,
            )
            .await
            .unwrap();

        let pickup_dir = dir.join("pickups").join(&pickup_id);
        assert!(pickup_dir.join("meta.enc").exists());
        assert!(pickup_dir.join("envelope.enc").exists());
        assert!(pickup_dir.join("blobs").join(&blob_id).join("0.bin").exists());
        assert!(pickup_dir.join("blobs").join(&blob_id).join("1.bin").exists());

        // Advance past expires_at_ms: claim returns Gone and deletes pickup.
        let err = store
            .claim_pickup(&pickup_id, &claim_token, expires_at_ms + 1)
            .await
            .unwrap_err();
        assert!(matches!(err, PickupStoreError::Gone(_)));

        // Deposit a second pickup and let reap_expired clean it up without a claim.
        let pickup_id2 = hex32(0x55);
        let blob_id2 = hex32(0x66);
        store
            .stage_blob_chunk(&pickup_id2, &blob_id2, 0, b"chunk-a".to_vec())
            .await
            .unwrap();
        store
            .commit_pickup(
                CommitPickupInput {
                    pickup_id_hex: pickup_id2.clone(),
                    claim_token_hash: claim_token_hash(&claim_token),
                    revoke_token_hash: revoke_token_hash(&revoke_token),
                    expires_at_ms,
                    max_uses: Some(1),
                    envelope_ciphertext: b"envelope-2".to_vec(),
                    blobs: vec![PickupBlobDescriptor {
                        blinded_blob_id_hex: blob_id2.clone(),
                        chunk_count: 1,
                        total_ciphertext_bytes: 7,
                    }],
                },
                now_ms,
            )
            .await
            .unwrap();

        let pickup_dir2 = dir.join("pickups").join(&pickup_id2);
        assert!(pickup_dir2.join("meta.enc").exists());
        assert!(pickup_dir2.join("envelope.enc").exists());
        assert!(pickup_dir2.join("blobs").join(&blob_id2).join("0.bin").exists());

        let reaped = store.reap_expired(expires_at_ms + 1).await;
        assert_eq!(reaped, 1);
        assert!(!pickup_dir2.join("meta.enc").exists());
        assert!(!pickup_dir2.join("envelope.enc").exists());
        assert!(!pickup_dir2.join("blobs").join(&blob_id2).join("0.bin").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pickup_quota_and_validation_fail_closed() {
        let dir = temp_dir("quota-val");
        let limits = PickupLimits {
            max_pickups: 1,
            max_envelope_bytes: 64,
            max_blob_bytes: 128,
            max_total_bytes: 256,
            max_ttl_ms: 60_000,
        };
        let store = make_store(&dir, limits);
        let now_ms = 1_700_000_000_000u64;
        let claim_hash = claim_token_hash(&[0x11; 32]);
        let revoke_hash = revoke_token_hash(&[0x22; 32]);

        // 1. max_uses == Some(0) rejected.
        let err = store
            .commit_pickup(
                CommitPickupInput {
                    pickup_id_hex: hex32(0x01),
                    claim_token_hash: claim_hash,
                    revoke_token_hash: revoke_hash,
                    expires_at_ms: now_ms + 10_000,
                    max_uses: Some(0),
                    envelope_ciphertext: b"env".to_vec(),
                    blobs: vec![],
                },
                now_ms,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, PickupStoreError::BadRequest(_)));

        // 2. TTL > max_ttl_ms rejected.
        let err = store
            .commit_pickup(
                CommitPickupInput {
                    pickup_id_hex: hex32(0x02),
                    claim_token_hash: claim_hash,
                    revoke_token_hash: revoke_hash,
                    expires_at_ms: now_ms + 60_001,
                    max_uses: Some(1),
                    envelope_ciphertext: b"env".to_vec(),
                    blobs: vec![],
                },
                now_ms,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, PickupStoreError::BadRequest(_)));

        // 3. Envelope > max_envelope_bytes rejected with PayloadTooLarge.
        let err = store
            .commit_pickup(
                CommitPickupInput {
                    pickup_id_hex: hex32(0x03),
                    claim_token_hash: claim_hash,
                    revoke_token_hash: revoke_hash,
                    expires_at_ms: now_ms + 10_000,
                    max_uses: Some(1),
                    envelope_ciphertext: vec![0xaa; 65],
                    blobs: vec![],
                },
                now_ms,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, PickupStoreError::PayloadTooLarge(_)));

        // 4. Chunk > MAX_PICKUP_CHUNK_CIPHERTEXT_BYTES rejected.
        let err = store
            .stage_blob_chunk(
                &hex32(0x04),
                &hex32(0xa0),
                0,
                vec![0u8; MAX_PICKUP_CHUNK_CIPHERTEXT_BYTES + 1],
            )
            .await
            .unwrap_err();
        assert!(matches!(err, PickupStoreError::PayloadTooLarge(_)));

        // 5. Missing staged blob chunk on commit rejected with BadRequest.
        let err = store
            .commit_pickup(
                CommitPickupInput {
                    pickup_id_hex: hex32(0x04),
                    claim_token_hash: claim_hash,
                    revoke_token_hash: revoke_hash,
                    expires_at_ms: now_ms + 10_000,
                    max_uses: Some(1),
                    envelope_ciphertext: b"env".to_vec(),
                    blobs: vec![PickupBlobDescriptor {
                        blinded_blob_id_hex: hex32(0xa0),
                        chunk_count: 1,
                        total_ciphertext_bytes: 10,
                    }],
                },
                now_ms,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, PickupStoreError::BadRequest(_)));

        // 6. Valid commit succeeds.
        let pid_ok = hex32(0x05);
        store
            .commit_pickup(
                CommitPickupInput {
                    pickup_id_hex: pid_ok.clone(),
                    claim_token_hash: claim_hash,
                    revoke_token_hash: revoke_hash,
                    expires_at_ms: now_ms + 10_000,
                    max_uses: Some(1),
                    envelope_ciphertext: b"env-ok".to_vec(),
                    blobs: vec![],
                },
                now_ms,
            )
            .await
            .unwrap();

        // 7. Duplicate commit returns Conflict.
        let err = store
            .commit_pickup(
                CommitPickupInput {
                    pickup_id_hex: pid_ok.clone(),
                    claim_token_hash: claim_hash,
                    revoke_token_hash: revoke_hash,
                    expires_at_ms: now_ms + 10_000,
                    max_uses: Some(1),
                    envelope_ciphertext: b"env-dup".to_vec(),
                    blobs: vec![],
                },
                now_ms,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, PickupStoreError::Conflict(_)));

        // 8. Exceeding max_pickups returns TooManyRequests.
        let err = store
            .commit_pickup(
                CommitPickupInput {
                    pickup_id_hex: hex32(0x06),
                    claim_token_hash: claim_hash,
                    revoke_token_hash: revoke_hash,
                    expires_at_ms: now_ms + 10_000,
                    max_uses: Some(1),
                    envelope_ciphertext: b"env-2".to_vec(),
                    blobs: vec![],
                },
                now_ms,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, PickupStoreError::TooManyRequests(_)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pickup_reap_concurrent_with_mutations_no_deadlock() {
        let dir = temp_dir("reap-deadlock");
        let store = Arc::new(make_store(
            &dir,
            PickupLimits {
                max_pickups: 64,
                ..PickupLimits::default()
            },
        ));
        let now_ms = 1_700_000_000_000u64;
        let claim_token = [0x33; 32];
        let revoke_token = [0x44; 32];
        let claim_hash = claim_token_hash(&claim_token);
        let revoke_hash = revoke_token_hash(&revoke_token);

        // Pre-populate a mix of expired and live pickups.
        for i in 0..16u8 {
            let pid = hex32(0x80 + i);
            let expires_at_ms = if i % 2 == 0 {
                now_ms + 1_000
            } else {
                now_ms + 60_000
            };
            store
                .commit_pickup(
                    CommitPickupInput {
                        pickup_id_hex: pid,
                        claim_token_hash: claim_hash,
                        revoke_token_hash: revoke_hash,
                        expires_at_ms,
                        max_uses: Some(1),
                        envelope_ciphertext: b"env".to_vec(),
                        blobs: vec![],
                    },
                    now_ms,
                )
                .await
                .unwrap();
        }

        // Hammer reap_expired concurrently with commit, claim, and revoke under a strict timeout.
        let run = async {
            let mut tasks = Vec::new();
            for _ in 0..4 {
                let s = Arc::clone(&store);
                tasks.push(tokio::spawn(async move {
                    for step in 0..10u64 {
                        let _ = s.reap_expired(now_ms + 2_000 + step * 100).await;
                    }
                }));
            }
            for worker in 0..4u8 {
                let s = Arc::clone(&store);
                tasks.push(tokio::spawn(async move {
                    for j in 0..8u8 {
                        let pid = hex32(0xa0 + worker * 16 + j);
                        let _ = s
                            .commit_pickup(
                                CommitPickupInput {
                                    pickup_id_hex: pid.clone(),
                                    claim_token_hash: claim_hash,
                                    revoke_token_hash: revoke_hash,
                                    expires_at_ms: now_ms + 10_000,
                                    max_uses: Some(1),
                                    envelope_ciphertext: b"env-live".to_vec(),
                                    blobs: vec![],
                                },
                                now_ms + 2_000,
                            )
                            .await;
                        let _ = s.claim_pickup(&pid, &claim_token, now_ms + 2_100).await;
                        let _ = s.revoke_pickup(&pid, Some(&revoke_token), false).await;
                    }
                }));
            }
            for i in 0..16u8 {
                let s = Arc::clone(&store);
                let pid = hex32(0x80 + i);
                tasks.push(tokio::spawn(async move {
                    let _ = s.claim_pickup(&pid, &claim_token, now_ms + 2_500).await;
                    let _ = s.revoke_pickup(&pid, None, true).await;
                }));
            }
            for t in tasks {
                t.await.unwrap();
            }
        };

        tokio::time::timeout(std::time::Duration::from_secs(10), run)
            .await
            .expect("concurrent reap_expired and pickup mutations must not deadlock");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
