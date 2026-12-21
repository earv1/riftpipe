use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// Marker embedded in riftpipe temporary write file names:
/// `.<file_name>.riftpipe-tmp.<pid>.<seq>`.
pub const TEMP_MARKER: &str = "riftpipe-tmp";
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Returns true for both new `.name.riftpipe-tmp.<pid>.<seq>` and legacy `.name.riftpipe-tmp` names.
pub fn is_riftpipe_temp_name(name: &str) -> bool {
    name.starts_with('.')
        && (name.contains(".riftpipe-tmp.") || name.ends_with(".riftpipe-tmp"))
}

/// Returns true if any normal path component is a riftpipe temporary write file.
pub fn is_riftpipe_temp_path(rel: &Path) -> bool {
    rel.components().any(|c| match c {
        Component::Normal(os) => os.to_str().is_some_and(is_riftpipe_temp_name),
        _ => false,
    })
}

/// Compute a collision-free same-directory hidden temp path: `.<file_name>.riftpipe-tmp.<pid>.<seq>`.
fn unique_temp_path(target: &Path) -> io::Result<PathBuf> {
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "target has no valid file name"))?;
    let pid = std::process::id();
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    Ok(target.with_file_name(format!(".{file_name}.{TEMP_MARKER}.{pid}.{seq}")))
}

/// Best-effort fsync of the parent directory after rename on Unix.
#[cfg(unix)]
fn sync_parent_dir(target: &Path) {
    if let Some(parent) = target.parent() {
        let dir_path = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
        if let Ok(dir) = File::open(dir_path) {
            let _ = dir.sync_all();
        }
    }
}

#[cfg(not(unix))]
fn sync_parent_dir(_target: &Path) {}

/// Atomically write `bytes` to `target` using a same-directory hidden temp file + fsync + rename.
/// Creates missing parent directories. Cleans up the temp file on any error.
pub fn atomic_write(target: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut writer = AtomicTempWriter::create(target)?;
    writer.write_all(bytes)?;
    writer.commit()
}

/// Streaming atomic file writer for large blobs or multi-chunk writes.
/// Automatically removes the temp file on Drop unless `commit()` succeeded.
pub struct AtomicTempWriter {
    target: PathBuf,
    temp_path: PathBuf,
    file: Option<File>,
    committed: bool,
}

impl AtomicTempWriter {
    pub fn create(target: &Path) -> io::Result<Self> {
        if let Some(parent) = target.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        for _ in 0..8 {
            let temp_path = unique_temp_path(target)?;
            match OpenOptions::new().write(true).create_new(true).open(&temp_path) {
                Ok(file) => {
                    return Ok(Self {
                        target: target.to_path_buf(),
                        temp_path,
                        file: Some(file),
                        committed: false,
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "failed to allocate unique temp file",
        ))
    }

    pub fn temp_path(&self) -> &Path {
        &self.temp_path
    }

    pub fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("writer already closed"))?;
        file.write_all(bytes)
    }

    /// Write `bytes` at `offset` (supports out-of-order chunk assembly).
    pub fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("writer already closed"))?;
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(bytes)
    }

    /// Pre-size the temp file when total length is known (reduces fragmentation).
    pub fn set_len(&mut self, len: u64) -> io::Result<()> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("writer already closed"))?;
        file.set_len(len)
    }

    /// Flush, fsync, close handle (important on Windows), and atomically rename over `target`.
    pub fn commit(mut self) -> io::Result<()> {
        if let Some(mut file) = self.file.take() {
            file.flush()?;
            file.sync_all()?;
            drop(file);
        }
        std::fs::rename(&self.temp_path, &self.target)?;
        self.committed = true;
        sync_parent_dir(&self.target);
        Ok(())
    }
}

impl Drop for AtomicTempWriter {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.file.take();
            let _ = std::fs::remove_file(&self.temp_path);
        }
    }
}

/// Conservatively remove stale `.riftpipe-tmp` files directly inside `dir` whose `mtime`
/// is older than `older_than`, leaving active writes from sibling tasks or processes untouched.
pub fn sweep_stale_temps(dir: &Path, older_than: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let now = SystemTime::now();
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !is_riftpipe_temp_name(name_str) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let is_stale = meta
            .modified()
            .ok()
            .and_then(|mtime| now.duration_since(mtime).ok())
            .is_some_and(|age| age >= older_than);
        if is_stale && std::fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}
