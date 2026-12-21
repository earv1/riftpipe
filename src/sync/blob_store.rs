//! Streaming local blob hashing, chunk verification, local chunk deduplication,
//! resumable staging under `<state_dir>/blob-staging/`, and atomic commit with
//! cross-mount (`EXDEV`) fallback via [`crate::sync::tree::AtomicTempWriter`].

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use riftpipe_core::sync::blob::{
    missing_chunk_indices, BlobError, BlobHash, BlobManifest, MAX_CHUNK_SIZE, MIN_CHUNK_SIZE,
};
use serde::{Deserialize, Serialize};

use crate::sync::tree::atomic::{atomic_write, AtomicTempWriter};

/// Subdirectory under `state_dir` holding resumable `.part` + `.meta` staging files.
pub const STAGING_SUBDIR: &str = "blob-staging";

/// Errors returned when reading a verified chunk from a local file.
#[derive(Debug)]
pub enum BlobStoreError {
    /// File or chunk is missing, truncated, or mutated since the manifest was built.
    Missing,
    /// Underlying I/O failure.
    Io(io::Error),
}

impl std::fmt::Display for BlobStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Missing => write!(f, "blob chunk missing or mutated on disk"),
            Self::Io(e) => write!(f, "blob store I/O error: {e}"),
        }
    }
}

impl std::error::Error for BlobStoreError {}

/// Return `<state_dir>/blob-staging`.
pub fn staging_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(STAGING_SUBDIR)
}

/// Format a 32-byte [`BlobHash`] as lowercase hex.
pub fn blob_hash_hex(hash: &BlobHash) -> String {
    let mut s = String::with_capacity(64);
    for b in hash {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

/// Stream-hash `path` in fixed `chunk_size` chunks (O(chunk) RAM) and return its
/// [`BlobManifest`]. Never loads the entire file into memory.
pub fn hash_file_streaming(path: &Path, chunk_size: u32) -> io::Result<BlobManifest> {
    if !(MIN_CHUNK_SIZE..=MAX_CHUNK_SIZE).contains(&chunk_size) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid chunk_size {chunk_size}"),
        ));
    }
    let mut file = File::open(path)?;
    let mut full_hasher = blake3::Hasher::new();
    let mut chunk_hashes = Vec::new();
    let mut buf = vec![0u8; chunk_size as usize];
    let mut total_len: u64 = 0;

    loop {
        let mut filled = 0usize;
        while filled < buf.len() {
            match file.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        if filled == 0 {
            break;
        }
        let slice = &buf[..filled];
        full_hasher.update(slice);
        chunk_hashes.push(*blake3::hash(slice).as_bytes());
        total_len = total_len
            .checked_add(filled as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "file length overflow"))?;
    }

    let manifest = BlobManifest {
        file_hash: *full_hasher.finalize().as_bytes(),
        total_len,
        chunk_size,
        chunk_hashes,
    };
    manifest
        .validate()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(manifest)
}

/// Read chunk `index` from `path` and verify its length and BLAKE3 hash against `manifest`.
/// Returns [`BlobStoreError::Missing`] if the file vanished, shrank, or mutated since the
/// manifest was created so callers never transmit stale or corrupt bytes.
pub fn read_verified_chunk(
    path: &Path,
    manifest: &BlobManifest,
    index: u32,
) -> Result<Vec<u8>, BlobStoreError> {
    let expected_len = manifest
        .expected_chunk_len(index)
        .ok_or(BlobStoreError::Missing)?;
    let offset = (index as u64)
        .checked_mul(manifest.chunk_size as u64)
        .ok_or(BlobStoreError::Missing)?;

    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(BlobStoreError::Missing),
        Err(e) => return Err(BlobStoreError::Io(e)),
    };
    file.seek(SeekFrom::Start(offset))
        .map_err(BlobStoreError::Io)?;
    let mut buf = vec![0u8; expected_len];
    match file.read_exact(&mut buf) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
            return Err(BlobStoreError::Missing);
        }
        Err(e) => return Err(BlobStoreError::Io(e)),
    }
    if manifest.verify_chunk(index, &buf).is_err() {
        return Err(BlobStoreError::Missing);
    }
    Ok(buf)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StagingMeta {
    file_hash: BlobHash,
    total_len: u64,
    chunk_size: u32,
    have: Vec<bool>,
}

/// Resumable, chunk-verified staging file pair (`<hash>.part` + `<hash>.meta`) under
/// `<state_dir>/blob-staging/`.
pub struct BlobStaging {
    manifest: BlobManifest,
    part_path: PathBuf,
    meta_path: PathBuf,
    file: File,
    have: Vec<bool>,
}

impl BlobStaging {
    /// Open or create the staging pair for `manifest` under `<state_dir>/blob-staging/`.
    ///
    /// If an existing `.part` + `.meta` match `manifest`, resumes from the recorded verified
    /// chunk bitmap. If `.meta` is missing or corrupt while `.part` already has the exact
    /// expected length, scans `.part` in O(chunk) RAM to recover any already-valid chunks.
    pub fn open(state_dir: &Path, manifest: &BlobManifest) -> io::Result<Self> {
        manifest
            .validate()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;

        let dir = staging_dir(state_dir);
        std::fs::create_dir_all(&dir)?;

        let hex = blob_hash_hex(&manifest.file_hash);
        let part_path = dir.join(format!("{hex}.part"));
        let meta_path = dir.join(format!("{hex}.meta"));
        let chunk_count = manifest.chunk_count();

        let existed_same_len = std::fs::metadata(&part_path)
            .map(|m| m.len() == manifest.total_len)
            .unwrap_or(false);

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&part_path)?;

        let mut have = vec![false; chunk_count];

        if existed_same_len {
            let loaded_meta = std::fs::read(&meta_path)
                .ok()
                .and_then(|bytes| postcard::from_bytes::<StagingMeta>(&bytes).ok())
                .filter(|m| {
                    m.file_hash == manifest.file_hash
                        && m.total_len == manifest.total_len
                        && m.chunk_size == manifest.chunk_size
                        && m.have.len() == chunk_count
                });

            if let Some(meta) = loaded_meta {
                have = meta.have;
            } else {
                // Recover any already-written verified chunks from `.part`.
                let mut buf = vec![0u8; manifest.chunk_size as usize];
                for (idx, slot) in have.iter_mut().enumerate() {
                    let Some(expected_len) = manifest.expected_chunk_len(idx as u32) else {
                        break;
                    };
                    let offset = (idx as u64) * (manifest.chunk_size as u64);
                    if file.seek(SeekFrom::Start(offset)).is_ok()
                        && file.read_exact(&mut buf[..expected_len]).is_ok()
                        && manifest.verify_chunk(idx as u32, &buf[..expected_len]).is_ok()
                    {
                        *slot = true;
                    }
                }
            }
        } else {
            file.set_len(manifest.total_len)?;
        }

        Ok(Self {
            manifest: manifest.clone(),
            part_path,
            meta_path,
            file,
            have,
        })
    }

    pub fn manifest(&self) -> &BlobManifest {
        &self.manifest
    }

    pub fn part_path(&self) -> &Path {
        &self.part_path
    }

    pub fn meta_path(&self) -> &Path {
        &self.meta_path
    }

    pub fn have_count(&self) -> usize {
        self.have.iter().filter(|&&b| b).count()
    }

    pub fn is_complete(&self) -> bool {
        self.have.iter().all(|&b| b)
    }

    pub fn missing_indices(&self) -> Vec<u32> {
        missing_chunk_indices(&self.manifest, &self.have)
    }

    /// Persist the verified chunk bitmap atomically to `<hash>.meta`.
    pub fn flush_meta(&self) -> io::Result<()> {
        let meta = StagingMeta {
            file_hash: self.manifest.file_hash,
            total_len: self.manifest.total_len,
            chunk_size: self.manifest.chunk_size,
            have: self.have.clone(),
        };
        let bytes = postcard::to_allocvec(&meta)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        atomic_write(&self.meta_path, &bytes)
    }

    /// Verify `data` against `manifest.chunk_hashes[index]` BEFORE writing it at the chunk's
    /// byte offset in `.part`. Never marks `have[index] = true` on a bad hash or size.
    pub fn write_verified_chunk(&mut self, index: u32, data: &[u8]) -> Result<(), BlobError> {
        self.manifest.verify_chunk(index, data)?;
        let offset = (index as u64) * (self.manifest.chunk_size as u64);
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(|_| BlobError::WireDecode)?;
        self.file
            .write_all(data)
            .map_err(|_| BlobError::WireDecode)?;
        self.have[index as usize] = true;
        Ok(())
    }

    /// Local chunk deduplication against an existing file on disk (e.g., an older version of
    /// the same target path). Streams `existing_path` in `manifest.chunk_size` slices (O(chunk)
    /// RAM), copying any chunk whose BLAKE3 hash matches a still-missing chunk in `self.manifest`.
    pub fn seed_from_existing_file(&mut self, existing_path: &Path) -> usize {
        let missing = self.missing_indices();
        if missing.is_empty() {
            return 0;
        }
        let Ok(mut src) = File::open(existing_path) else {
            return 0;
        };

        // Map needed chunk_hash -> list of missing chunk indices with that hash.
        let mut needed: HashMap<BlobHash, Vec<u32>> = HashMap::new();
        for idx in missing {
            needed
                .entry(self.manifest.chunk_hashes[idx as usize])
                .or_default()
                .push(idx);
        }

        let mut reused = 0usize;
        let mut buf = vec![0u8; self.manifest.chunk_size as usize];
        loop {
            if needed.is_empty() {
                break;
            }
            let mut filled = 0usize;
            while filled < buf.len() {
                match src.read(&mut buf[filled..]) {
                    Ok(0) => break,
                    Ok(n) => filled += n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => return reused,
                }
            }
            if filled == 0 {
                break;
            }
            let slice = &buf[..filled];
            let hash = *blake3::hash(slice).as_bytes();
            if let Some(indices) = needed.remove(&hash) {
                for idx in indices {
                    if self.write_verified_chunk(idx, slice).is_ok() {
                        reused += 1;
                    }
                }
            }
        }
        if reused > 0 {
            let _ = self.flush_meta();
        }
        reused
    }

    /// Local chunk deduplication against other active local blobs whose manifests are known.
    /// Reads only chunks whose `chunk_hashes` intersect our still-missing chunks.
    pub fn seed_from_local_blobs(&mut self, sources: &[(PathBuf, BlobManifest)]) -> usize {
        let missing = self.missing_indices();
        if missing.is_empty() || sources.is_empty() {
            return 0;
        }

        let mut source_index: HashMap<BlobHash, (usize, u32)> = HashMap::new();
        for (src_i, (_, src_manifest)) in sources.iter().enumerate() {
            for (chunk_i, h) in src_manifest.chunk_hashes.iter().enumerate() {
                source_index.entry(*h).or_insert((src_i, chunk_i as u32));
            }
        }

        let mut reused = 0usize;
        for idx in missing {
            let want = self.manifest.chunk_hashes[idx as usize];
            if let Some(&(src_i, src_chunk_idx)) = source_index.get(&want) {
                let (ref src_path, ref src_manifest) = sources[src_i];
                if let Ok(bytes) = read_verified_chunk(src_path, src_manifest, src_chunk_idx) {
                    if self.write_verified_chunk(idx, &bytes).is_ok() {
                        reused += 1;
                    }
                }
            }
        }
        if reused > 0 {
            let _ = self.flush_meta();
        }
        reused
    }

    /// Stream-verify the full-file BLAKE3 hash of `.part` equals `manifest.file_hash`.
    pub fn verify_full_hash(&mut self) -> Result<(), BlobError> {
        if !self.is_complete() {
            return Err(BlobError::FileHashMismatch);
        }
        self.file
            .flush()
            .map_err(|_| BlobError::FileHashMismatch)?;
        self.file
            .seek(SeekFrom::Start(0))
            .map_err(|_| BlobError::FileHashMismatch)?;
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0u8; self.manifest.chunk_size as usize];
        let mut remaining = self.manifest.total_len;
        while remaining > 0 {
            let to_read = (remaining as usize).min(buf.len());
            self.file
                .read_exact(&mut buf[..to_read])
                .map_err(|_| BlobError::FileHashMismatch)?;
            hasher.update(&buf[..to_read]);
            remaining -= to_read as u64;
        }
        if *hasher.finalize().as_bytes() != self.manifest.file_hash {
            return Err(BlobError::FileHashMismatch);
        }
        Ok(())
    }

    /// Flush, fsync, verify full-file BLAKE3, and atomically materialize `.part` to `target`.
    ///
    /// Attempts a fast same-filesystem `std::fs::rename`; if `target` resides on a different
    /// mount (`EXDEV` or other rename failure), falls back to streaming 512 KiB chunks into
    /// [`AtomicTempWriter`] in `target`'s parent directory, committing atomically, and removing
    /// `.part`. Always deletes `.meta` on success.
    pub fn commit_to(mut self, target: &Path) -> io::Result<()> {
        self.verify_full_hash()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        self.file.flush()?;
        self.file.sync_all()?;
        drop(self.file);

        if let Some(parent) = target.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        if std::fs::rename(&self.part_path, target).is_err() {
            // Cross-device link (EXDEV) or platform rename constraint: stream-copy into
            // a sibling temp file in `target`'s directory and commit atomically.
            let mut src = File::open(&self.part_path)?;
            let mut dst = AtomicTempWriter::create(target)?;
            dst.set_len(self.manifest.total_len)?;
            let mut buf = vec![0u8; self.manifest.chunk_size as usize];
            loop {
                let n = src.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                dst.write_all(&buf[..n])?;
            }
            dst.commit()?;
            let _ = std::fs::remove_file(&self.part_path);
        }

        let _ = std::fs::remove_file(&self.meta_path);
        Ok(())
    }

    /// Drop the open staging handle and remove its `.part` and `.meta` files
    /// without touching any target path on disk.
    pub fn discard(self) {
        let part_path = self.part_path;
        let meta_path = self.meta_path;
        drop(self.file);
        let _ = std::fs::remove_file(&part_path);
        let _ = std::fs::remove_file(&meta_path);
    }
}

/// Remove any leftover `.part` and `.meta` staging files for `file_hash`.
pub fn cleanup_staging(state_dir: &Path, file_hash: &BlobHash) {
    let dir = staging_dir(state_dir);
    let hex = blob_hash_hex(file_hash);
    let _ = std::fs::remove_file(dir.join(format!("{hex}.part")));
    let _ = std::fs::remove_file(dir.join(format!("{hex}.meta")));
}

#[cfg(test)]
mod tests {
    use super::*;
    use riftpipe_core::sync::blob::DEFAULT_CHUNK_SIZE;

    fn make_pattern_bytes(len: usize, seed: u8) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15 ^ (seed as u64);
        for b in &mut out {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *b = (state & 0xff) as u8;
        }
        out
    }

    fn make_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "riftpipe-blob-store-{tag}-{}",
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn streaming_hash_and_verified_chunk_read_roundtrip() {
        let tmp = make_temp_dir("roundtrip");
        let path = tmp.join("big.bin");
        let data = make_pattern_bytes((DEFAULT_CHUNK_SIZE as usize) * 2 + 137, 1);
        std::fs::write(&path, &data).unwrap();

        let manifest = hash_file_streaming(&path, DEFAULT_CHUNK_SIZE).unwrap();
        assert_eq!(manifest.total_len, data.len() as u64);
        assert_eq!(manifest.chunk_count(), 3);
        assert_eq!(manifest.file_hash, *blake3::hash(&data).as_bytes());

        for idx in 0..3 {
            let chunk = read_verified_chunk(&path, &manifest, idx).unwrap();
            let start = (idx as usize) * (DEFAULT_CHUNK_SIZE as usize);
            let end = (start + DEFAULT_CHUNK_SIZE as usize).min(data.len());
            assert_eq!(chunk, &data[start..end]);
        }

        // Mutate chunk 1 on disk -> read_verified_chunk returns Missing, never corrupt data.
        let mut mutated = data.clone();
        mutated[DEFAULT_CHUNK_SIZE as usize] ^= 0xff;
        std::fs::write(&path, &mutated).unwrap();
        assert!(matches!(
            read_verified_chunk(&path, &manifest, 1),
            Err(BlobStoreError::Missing)
        ));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn staging_resume_dedup_and_atomic_commit() {
        let tmp = make_temp_dir("resume");
        let state_dir = tmp.join("state");
        let src_path = tmp.join("src.bin");
        let target_path = tmp.join("dst.bin");

        let chunk_sz = 64 * 1024u32;
        let mut data = make_pattern_bytes((chunk_sz as usize) * 4 + 99, 7);
        std::fs::write(&src_path, &data).unwrap();
        let manifest = hash_file_streaming(&src_path, chunk_sz).unwrap();

        // Write an older version at target_path sharing the first 3 chunks (chunks 3 & 4 differ).
        let mut old_data = data.clone();
        old_data[(chunk_sz as usize) * 3] ^= 0xAA;
        old_data[(chunk_sz as usize) * 4] ^= 0x55;
        std::fs::write(&target_path, &old_data).unwrap();

        // Open staging, dedup from existing target -> 3 chunks reused!
        {
            let mut st = BlobStaging::open(&state_dir, &manifest).unwrap();
            let reused = st.seed_from_existing_file(&target_path);
            assert_eq!(reused, 3);
            assert_eq!(st.missing_indices(), vec![3, 4]);

            // Tampered chunk 3 must be rejected and NOT marked have.
            let mut bad = read_verified_chunk(&src_path, &manifest, 3).unwrap();
            bad[0] ^= 0x01;
            assert_eq!(
                st.write_verified_chunk(3, &bad),
                Err(BlobError::ChunkHashMismatch { index: 3 })
            );
            assert_eq!(st.missing_indices(), vec![3, 4]);

            // Write valid chunk 3 and flush meta (simulate crash before chunk 4).
            let c3 = read_verified_chunk(&src_path, &manifest, 3).unwrap();
            st.write_verified_chunk(3, &c3).unwrap();
            st.flush_meta().unwrap();
        }

        // Re-open staging -> resumes with only chunk 4 missing!
        let mut st = BlobStaging::open(&state_dir, &manifest).unwrap();
        assert_eq!(st.missing_indices(), vec![4]);
        let c4 = read_verified_chunk(&src_path, &manifest, 4).unwrap();
        st.write_verified_chunk(4, &c4).unwrap();
        assert!(st.is_complete());

        st.commit_to(&target_path).unwrap();
        assert_eq!(std::fs::read(&target_path).unwrap(), data);
        // Zero leftover staging files.
        let leftover: Vec<_> = std::fs::read_dir(staging_dir(&state_dir))
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(leftover.is_empty(), "expected empty staging dir, got {leftover:?}");
        let _ = &mut data;
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
