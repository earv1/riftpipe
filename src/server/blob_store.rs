//! Encrypted-at-rest large-file blob storage for online board sessions (`riftpipe server`).
//!
//! Layout in [`Storage`]:
//! - `blobs/<topic_hex>/index.enc`: sealed [`BoardBlobIndexV1`] mapping `BlobHash -> StoredBlobEntry`
//! - `blobs/<topic_hex>/<hash_hex>/<chunk_idx>.enc`: chunk plaintext sealed with [`StorageCrypto::seal`]

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use data_encoding::HEXLOWER;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

use riftpipe_core::sync::blob::{BlobHash, BlobManifest, MAX_CHUNK_SIZE};

use crate::server::bundle::StorageCrypto;
use crate::server::storage::{Storage, StorageError};
use crate::sync::blob_store::{blob_hash_hex, read_verified_chunk, BlobStaging};

pub const BOARD_BLOB_INDEX_FORMAT_V1: u32 = 1;
pub const DEFAULT_MAX_BOARD_BLOB_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const MAX_BOARD_BLOB_INDEX_COMPRESSED: usize = 4 * 1024 * 1024;
pub const MAX_BOARD_BLOB_INDEX_DECODED: usize = 16 * 1024 * 1024;
const MAX_SEALED_CHUNK_DECODED: usize = (MAX_CHUNK_SIZE as usize) + 64;
const MAX_SEALED_CHUNK_COMPRESSED: usize = (MAX_CHUNK_SIZE as usize) + 8192;
const MAX_INDEX_CAS_RETRIES: usize = 5;

pub fn board_blob_index_key(topic: &[u8; 32]) -> String {
    format!("blobs/{}/index.enc", HEXLOWER.encode(topic))
}

pub fn board_blob_chunk_key(topic: &[u8; 32], hash: &BlobHash, chunk_idx: u32) -> String {
    format!(
        "blobs/{}/{}/{chunk_idx}.enc",
        HEXLOWER.encode(topic),
        blob_hash_hex(hash)
    )
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredBlobEntry {
    pub manifest: BlobManifest,
    pub stored_bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BoardBlobIndexV1 {
    pub format: u32,
    pub blobs: BTreeMap<BlobHash, StoredBlobEntry>,
}

/// Encrypted-at-rest per-board large-file blob store backed by [`Storage`] and [`StorageCrypto`].
pub struct ServerBoardBlobStore {
    storage: Arc<dyn Storage>,
    crypto: StorageCrypto,
    max_board_blob_bytes: u64,
    topic_locks: StdMutex<HashMap<[u8; 32], Arc<AsyncMutex<()>>>>,
}

impl ServerBoardBlobStore {
    pub fn new(
        storage: Arc<dyn Storage>,
        crypto: StorageCrypto,
        max_board_blob_bytes: u64,
    ) -> Self {
        Self {
            storage,
            crypto,
            max_board_blob_bytes,
            topic_locks: StdMutex::new(HashMap::new()),
        }
    }

    pub fn max_board_blob_bytes(&self) -> u64 {
        self.max_board_blob_bytes
    }

    fn topic_lock(&self, topic: &[u8; 32]) -> Arc<AsyncMutex<()>> {
        let mut guard = self.topic_locks.lock().expect("topic_locks mutex");
        if guard.len() > 1024 {
            guard.retain(|_, v| Arc::strong_count(v) > 1);
        }
        Arc::clone(
            guard
                .entry(*topic)
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    /// Stream verified chunks from `file_path`, encrypt each chunk at rest with [`StorageCrypto`],
    /// enforce `max_board_blob_bytes`, store missing chunks, and commit `blobs/<topic>/index.enc`
    /// via CAS.
    pub async fn put_blob_from_file(
        &self,
        topic: &[u8; 32],
        manifest: &BlobManifest,
        file_path: &Path,
    ) -> Result<(), String> {
        manifest
            .validate()
            .map_err(|e| format!("invalid blob manifest: {e}"))?;

        let lock = self.topic_lock(topic);
        let _guard = lock.lock().await;

        let (index, index_etag) = self.load_index(topic).await?;
        if index.blobs.contains_key(&manifest.file_hash) {
            return Ok(());
        }

        let current_bytes: u64 = index
            .blobs
            .values()
            .fold(0u64, |acc, e| acc.saturating_add(e.stored_bytes));
        if current_bytes.saturating_add(manifest.total_len) > self.max_board_blob_bytes {
            return Err(format!(
                "board blob quota exceeded ({} + {} > {})",
                current_bytes, manifest.total_len, self.max_board_blob_bytes
            ));
        }

        let chunk_count = manifest.chunk_count() as u32;
        let mut blob_stored_bytes: u64 = 0;

        for idx in 0..chunk_count {
            let file_path_owned = file_path.to_path_buf();
            let manifest_owned = manifest.clone();
            let chunk_bytes = tokio::task::spawn_blocking(move || {
                read_verified_chunk(&file_path_owned, &manifest_owned, idx)
            })
            .await
            .map_err(|e| format!("blob chunk read task failed: {e}"))?
            .map_err(|e| format!("failed to read verified chunk {idx}: {e}"))?;

            let chunk_key = board_blob_chunk_key(topic, &manifest.file_hash, idx);
            let sealed = self
                .crypto
                .seal(
                    &chunk_key,
                    &chunk_bytes,
                    MAX_SEALED_CHUNK_DECODED,
                    MAX_SEALED_CHUNK_COMPRESSED,
                )
                .map_err(|e| format!("failed to seal blob chunk {idx}: {e}"))?;
            let sealed_len = sealed.len() as u64;
            blob_stored_bytes = blob_stored_bytes.saturating_add(sealed_len);

            if current_bytes.saturating_add(blob_stored_bytes) > self.max_board_blob_bytes {
                return Err("board blob quota exceeded while sealing chunks".to_string());
            }

            match self.storage.put_if_absent(&chunk_key, sealed).await {
                Ok(_) | Err(StorageError::PreconditionFailed) => {}
                Err(e) => return Err(format!("failed to store blob chunk {idx}: {e}")),
            }
        }

        let entry = StoredBlobEntry {
            manifest: manifest.clone(),
            stored_bytes: blob_stored_bytes,
        };
        self.commit_index_entry(topic, index, index_etag, manifest.file_hash, entry)
            .await
    }

    /// Reconstruct all stored blobs for `topic` into `cache_dir/<hash_hex>.blob`, verifying
    /// every chunk and the full-file BLAKE3 hash via [`BlobStaging`].
    pub async fn hydrate_board_blobs(
        &self,
        topic: &[u8; 32],
        cache_dir: &Path,
    ) -> Result<HashMap<BlobHash, (PathBuf, BlobManifest)>, String> {
        let (index, _) = self.load_index(topic).await?;
        let mut hydrated = HashMap::with_capacity(index.blobs.len());

        for (hash, entry) in index.blobs {
            let manifest = entry.manifest;
            if let Err(e) = manifest.validate() {
                return Err(format!(
                    "stored blob {} has invalid manifest: {e}",
                    blob_hash_hex(&hash)
                ));
            }
            if manifest.file_hash != hash {
                return Err(format!(
                    "stored blob index key mismatch for {}",
                    blob_hash_hex(&hash)
                ));
            }

            let target_path = cache_dir.join(format!("{}.blob", blob_hash_hex(&hash)));
            let mut staging = BlobStaging::open(cache_dir, &manifest)
                .map_err(|e| format!("failed to open blob staging: {e}"))?;

            for idx in staging.missing_indices() {
                let chunk_key = board_blob_chunk_key(topic, &hash, idx);
                let obj = self
                    .storage
                    .get(&chunk_key, MAX_SEALED_CHUNK_COMPRESSED)
                    .await
                    .map_err(|e| {
                        format!(
                            "failed to fetch blob {} chunk {idx}: {e}",
                            blob_hash_hex(&hash)
                        )
                    })?;
                let chunk_bytes: Vec<u8> = self
                    .crypto
                    .open(&chunk_key, &obj.bytes, MAX_SEALED_CHUNK_DECODED)
                    .map_err(|e| {
                        format!(
                            "failed to decrypt blob {} chunk {idx}: {e}",
                            blob_hash_hex(&hash)
                        )
                    })?;
                staging.write_verified_chunk(idx, &chunk_bytes).map_err(|e| {
                    format!(
                        "blob {} chunk {idx} failed verification: {e}",
                        blob_hash_hex(&hash)
                    )
                })?;
            }

            let target_owned = target_path.clone();
            tokio::task::spawn_blocking(move || staging.commit_to(&target_owned))
                .await
                .map_err(|e| format!("blob hydrate commit task failed: {e}"))?
                .map_err(|e| {
                    format!(
                        "failed to verify/commit hydrated blob {}: {e}",
                        blob_hash_hex(&hash)
                    )
                })?;

            hydrated.insert(hash, (target_path, manifest));
        }

        Ok(hydrated)
    }

    /// Delete all stored blob chunks and `index.enc` for `topic` (called on `DELETE /admin/boards/:topic`).
    pub async fn delete_board_blobs(&self, topic: &[u8; 32]) -> Result<(), String> {
        let lock = self.topic_lock(topic);
        let _guard = lock.lock().await;

        let index_key = board_blob_index_key(topic);
        let (index, exists) = match self
            .storage
            .get(&index_key, MAX_BOARD_BLOB_INDEX_COMPRESSED)
            .await
        {
            Ok(obj) => {
                let idx: BoardBlobIndexV1 = self
                    .crypto
                    .open(&index_key, &obj.bytes, MAX_BOARD_BLOB_INDEX_DECODED)
                    .map_err(|e| format!("failed to open board blob index: {e}"))?;
                (idx, true)
            }
            Err(StorageError::NotFound) => return Ok(()),
            Err(e) => return Err(format!("failed to read board blob index: {e}")),
        };

        if exists {
            for (hash, entry) in &index.blobs {
                let chunk_count = entry.manifest.chunk_count() as u32;
                for idx in 0..chunk_count {
                    let key = board_blob_chunk_key(topic, hash, idx);
                    match self.storage.delete(&key).await {
                        Ok(()) | Err(StorageError::NotFound) => {}
                        Err(e) => {
                            return Err(format!("failed to delete blob chunk {key}: {e}"));
                        }
                    }
                }
            }
            match self.storage.delete(&index_key).await {
                Ok(()) | Err(StorageError::NotFound) => {}
                Err(e) => return Err(format!("failed to delete board blob index: {e}")),
            }
        }

        Ok(())
    }

    async fn load_index(
        &self,
        topic: &[u8; 32],
    ) -> Result<(BoardBlobIndexV1, Option<String>), String> {
        let index_key = board_blob_index_key(topic);
        match self
            .storage
            .get(&index_key, MAX_BOARD_BLOB_INDEX_COMPRESSED)
            .await
        {
            Ok(obj) => {
                let idx: BoardBlobIndexV1 = self
                    .crypto
                    .open(&index_key, &obj.bytes, MAX_BOARD_BLOB_INDEX_DECODED)
                    .map_err(|e| format!("failed to open board blob index: {e}"))?;
                if idx.format != BOARD_BLOB_INDEX_FORMAT_V1 {
                    return Err(format!(
                        "unsupported board blob index format {}",
                        idx.format
                    ));
                }
                Ok((idx, Some(obj.etag)))
            }
            Err(StorageError::NotFound) => Ok((
                BoardBlobIndexV1 {
                    format: BOARD_BLOB_INDEX_FORMAT_V1,
                    blobs: BTreeMap::new(),
                },
                None,
            )),
            Err(e) => Err(format!("failed to load board blob index: {e}")),
        }
    }

    async fn commit_index_entry(
        &self,
        topic: &[u8; 32],
        mut index: BoardBlobIndexV1,
        mut etag: Option<String>,
        hash: BlobHash,
        entry: StoredBlobEntry,
    ) -> Result<(), String> {
        let index_key = board_blob_index_key(topic);
        for attempt in 0..MAX_INDEX_CAS_RETRIES {
            index.format = BOARD_BLOB_INDEX_FORMAT_V1;
            index.blobs.insert(hash, entry.clone());
            let sealed = self
                .crypto
                .seal(
                    &index_key,
                    &index,
                    MAX_BOARD_BLOB_INDEX_DECODED,
                    MAX_BOARD_BLOB_INDEX_COMPRESSED,
                )
                .map_err(|e| format!("failed to seal board blob index: {e}"))?;
            let res = match &etag {
                Some(cur_etag) => {
                    self.storage
                        .put_if_match(&index_key, sealed, cur_etag)
                        .await
                }
                None => self.storage.put_if_absent(&index_key, sealed).await,
            };
            match res {
                Ok(_) => return Ok(()),
                Err(StorageError::PreconditionFailed)
                    if attempt + 1 < MAX_INDEX_CAS_RETRIES =>
                {
                    let (refreshed, refreshed_etag) = self.load_index(topic).await?;
                    index = refreshed;
                    etag = refreshed_etag;
                }
                Err(e) => return Err(format!("failed to commit board blob index: {e}")),
            }
        }
        Err("board blob index CAS contention".to_string())
    }
}
