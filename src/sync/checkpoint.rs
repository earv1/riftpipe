//! Native atomic file I/O for Kafka-style [`ConsumerCheckpoint`] files (Layer 2 of R2).
//!
//! A sink/consumer running under `SyncMode::sink_allowing(["checkpoints/"])` writes its
//! monotonic checkpoint file under the allow-listed prefix via [`write_checkpoint`] **only
//! after** its downstream write (e.g. database commit) succeeds. Riftpipe replicates that
//! file back to writers via existing LWW sync with zero wire changes and zero mesh loops;
//! writers read it via [`read_checkpoint`] to decide when old WAL/event segments are safe
//! to garbage-collect.

use std::io;
use std::path::{Component, Path, PathBuf};

pub use riftpipe_core::sync::checkpoint::{
    CommittedOffset, ConsumerCheckpoint, CHECKPOINT_VERSION,
};

fn validate_checkpoint_rel_path(rel_path: &str) -> io::Result<()> {
    if rel_path.is_empty() || rel_path.ends_with('/') || rel_path.contains('\\') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid relative checkpoint file path: {rel_path}"),
        ));
    }
    let p = Path::new(rel_path);
    if p.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("checkpoint path must be relative: {rel_path}"),
        ));
    }
    let mut segments = 0usize;
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s.starts_with('.') {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("checkpoint path must not contain hidden dot-segments (dot-paths never sync): {rel_path}"),
                    ));
                }
                segments += 1;
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("checkpoint path must contain only normal relative segments: {rel_path}"),
                ));
            }
        }
    }
    if segments == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("checkpoint path must name a file: {rel_path}"),
        ));
    }
    Ok(())
}

/// Atomically write `checkpoint` to `dir.join(rel_path)` via a dot-prefixed temp file + rename
/// (dot-files never sync, so peers never observe a half-written checkpoint).
///
/// Returns the written absolute path so callers can optionally pass it straight to a watcher
/// channel (`watch_tx.send(path)`).
pub fn write_checkpoint(
    dir: &Path,
    rel_path: &str,
    checkpoint: &ConsumerCheckpoint,
) -> io::Result<PathBuf> {
    validate_checkpoint_rel_path(rel_path)?;
    let full = dir.join(rel_path);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(checkpoint)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let name = full
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "checkpoint path has no filename"))?;
    let tmp = full.with_file_name(format!(
        ".{name}.riftpipe-ckpt-{}-{:016x}.tmp",
        std::process::id(),
        rand::random::<u64>()
    ));
    if let Err(e) = std::fs::write(&tmp, &bytes).and_then(|_| std::fs::rename(&tmp, &full)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(full)
}

/// Read and decode a synced [`ConsumerCheckpoint`] at `dir.join(rel_path)`.
/// Returns `Ok(None)` when the file does not exist yet.
pub fn read_checkpoint(dir: &Path, rel_path: &str) -> io::Result<Option<ConsumerCheckpoint>> {
    validate_checkpoint_rel_path(rel_path)?;
    let full = dir.join(rel_path);
    match std::fs::read(&full) {
        Ok(bytes) => {
            let ckpt = serde_json::from_slice(&bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(Some(ckpt))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_and_read_checkpoint_round_trips_and_rejects_unsafe_paths() {
        let dir = std::env::temp_dir().join(format!(
            "riftpipe-ckpt-test-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        assert!(read_checkpoint(&dir, "checkpoints/node-a.json").unwrap().is_none());

        let mut ckpt = ConsumerCheckpoint::new("sink-1", 100);
        ckpt.advance(
            "metrics/node-a/2026-12-19.wal",
            CommittedOffset::wal_seq(4, 100).with_byte_offset(256),
            100,
        );
        let written = write_checkpoint(&dir, "checkpoints/node-a.json", &ckpt).unwrap();
        assert_eq!(written, dir.join("checkpoints/node-a.json"));
        let loaded = read_checkpoint(&dir, "checkpoints/node-a.json").unwrap().unwrap();
        assert_eq!(loaded, ckpt);

        // Reject escaping, absolute, dot, trailing-slash, or backslash paths.
        assert!(write_checkpoint(&dir, "../escape.json", &ckpt).is_err());
        assert!(write_checkpoint(&dir, "/abs.json", &ckpt).is_err());
        assert!(write_checkpoint(&dir, "checkpoints/.hidden.json", &ckpt).is_err());
        assert!(write_checkpoint(&dir, ".", &ckpt).is_err());
        assert!(write_checkpoint(&dir, "./", &ckpt).is_err());
        assert!(write_checkpoint(&dir, "./checkpoints/a.json", &ckpt).is_err());
        assert!(write_checkpoint(&dir, "checkpoints/", &ckpt).is_err());
        assert!(write_checkpoint(&dir, "checkpoints\\a.json", &ckpt).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
