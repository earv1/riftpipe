//! Native filesystem helpers for segmented daily `.wal` files
//! (`docs/telemetry.md` §3.1, §3.4, §4).
//!
//! Builds on the pure, sans-I/O primitives in
//! [`riftpipe_core::file_types::wal::segments`]:
//! - Segment discovery under a root + prefix (`discover_wal_segments`,
//!   `discover_wal_segment_entries`).
//! - Active daily segment selection / rollover (`select_active_wal_segment`).
//! - Rewrite-safe append (`append_wal_line`, `append_wal_bytes`) that detects
//!   atomic temp+rename replacements via `(dev, ino)` on Unix so out-of-band
//!   writers never append to an unlinked inode.
//! - Incremental disk tailing (`WalDiskTailer`) over [`Replica`] + [`WalProgress`].

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use riftpipe_core::file_types::wal::segments::{
    inspect_wal_bytes, parse_wal_segment, wal_segment_path, ParsedWalSegment, WalProgress,
    WalSegmentEntry, WalSegmentInspection,
};
use riftpipe_core::file_types::wal::{parse_lines, Frame, Replica};

/// A `.wal` segment discovered on disk under a board/tree root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredWalSegment {
    /// Clean forward-slash relative path from `root`.
    pub rel_path: String,
    /// Absolute/joined filesystem path.
    pub abs_path: PathBuf,
    /// Parsed UTC date and optional segment index.
    pub meta: ParsedWalSegment,
    /// On-disk size in bytes at discovery time.
    pub size_bytes: u64,
}

fn clean_prefix(prefix: &str) -> &str {
    prefix.trim_matches('/')
}

fn rel_forward_slash(root: &Path, abs: &Path) -> Option<String> {
    let rel = abs.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        let s = comp.as_os_str().to_str()?;
        parts.push(s);
    }
    Some(parts.join("/"))
}

fn collect_segments_rec(
    root: &Path,
    dir: &Path,
    out: &mut Vec<DiscoveredWalSegment>,
) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let fname = entry.file_name();
        let Some(fname_str) = fname.to_str() else {
            continue;
        };
        // Skip dotfiles / dotdirs (`.riftpipe`, temp files, etc.).
        if fname_str.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_segments_rec(root, &path, out)?;
        } else if file_type.is_file() {
            let Some(meta) = parse_wal_segment(fname_str) else {
                continue;
            };
            let Some(rel_path) = rel_forward_slash(root, &path) else {
                continue;
            };
            let size_bytes = entry.metadata()?.len();
            out.push(DiscoveredWalSegment {
                rel_path,
                abs_path: path,
                meta,
                size_bytes,
            });
        }
    }
    Ok(())
}

/// Discover all daily `.wal` segments under `root`/`prefix`, sorted
/// chronologically by `(date_utc, segment_index, rel_path)`.
///
/// Missing directories return `Ok(Vec::new())`.
pub fn discover_wal_segments(root: &Path, prefix: &str) -> io::Result<Vec<DiscoveredWalSegment>> {
    let pfx = clean_prefix(prefix);
    let start_dir = if pfx.is_empty() {
        root.to_path_buf()
    } else {
        root.join(pfx)
    };
    let mut out = Vec::new();
    collect_segments_rec(root, &start_dir, &mut out)?;
    out.sort_by(|a, b| {
        (&a.meta, a.rel_path.as_str()).cmp(&(&b.meta, b.rel_path.as_str()))
    });
    Ok(out)
}

/// Read and inspect a single `.wal` segment file on disk.
pub fn inspect_wal_segment_file(abs_path: &Path) -> io::Result<WalSegmentInspection> {
    let bytes = fs::read(abs_path)?;
    Ok(inspect_wal_bytes(&bytes))
}

/// Discover and inspect all `.wal` segments under `root`/`prefix` into
/// [`WalSegmentEntry`] records ready for `plan_wal_retention` and
/// `wal_telemetry_stats`.
pub fn discover_wal_segment_entries(root: &Path, prefix: &str) -> io::Result<Vec<WalSegmentEntry>> {
    let discovered = discover_wal_segments(root, prefix)?;
    let mut entries = Vec::with_capacity(discovered.len());
    for seg in discovered {
        let inspection = match inspect_wal_segment_file(&seg.abs_path) {
            Ok(insp) => insp,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        entries.push(WalSegmentEntry::from_inspection(
            seg.rel_path,
            seg.meta,
            inspection,
        ));
    }
    Ok(entries)
}

/// Choose or roll over the active `<YYYY-MM-DD>.<NNNN>.wal` segment path under
/// `root`/`prefix` for `today_utc`.
///
/// - If no segmented file exists for `today_utc`, selects segment `0000`.
/// - If the highest existing segment for `today_utc` is `< max_segment_bytes`,
///   reuses it.
/// - Otherwise rolls over to `highest_index + 1`.
pub fn select_active_wal_segment(
    root: &Path,
    prefix: &str,
    today_utc: &str,
    max_segment_bytes: u64,
) -> io::Result<String> {
    let pfx = clean_prefix(prefix);
    let target_dir = if pfx.is_empty() {
        root.to_path_buf()
    } else {
        root.join(pfx)
    };
    let mut highest: Option<(u32, u64)> = None;
    if let Ok(rd) = fs::read_dir(&target_dir) {
        for entry in rd {
            let entry = entry?;
            let fname = entry.file_name();
            let Some(fname_str) = fname.to_str() else {
                continue;
            };
            let Some(meta) = parse_wal_segment(fname_str) else {
                continue;
            };
            if meta.date_utc != today_utc {
                continue;
            }
            let Some(idx) = meta.segment_index else {
                continue;
            };
            let size = entry.metadata()?.len();
            if highest.is_none_or(|(best_idx, _)| idx > best_idx) {
                highest = Some((idx, size));
            }
        }
    }
    let next_idx = match highest {
        None => 0,
        Some((idx, size)) if size < max_segment_bytes => idx,
        Some((idx, _)) => idx.saturating_add(1),
    };
    Ok(wal_segment_path(pfx, today_utc, Some(next_idx)))
}

/// Maximum reopen attempts when a concurrent atomic temp+rename replaces the
/// target `.wal` file between `open()` and `write()`.
const REWRITE_SAFE_MAX_ATTEMPTS: usize = 5;

#[cfg(unix)]
fn same_inode(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

/// Append raw bytes to a `.wal` file safely across concurrent atomic rewrites.
///
/// On Unix, verifies that the opened file descriptor's `(dev, ino)` still
/// matches the path on disk before writing; if a concurrent `riftpipe` rewrite
/// swapped the file via temp+rename, reopens the new inode so the appended data
/// is never lost into an unlinked file.
///
/// Returns the resulting file length in bytes.
pub fn append_wal_bytes(path: &Path, data: &[u8]) -> io::Result<u64> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    for attempt in 0..REWRITE_SAFE_MAX_ATTEMPTS {
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;

        #[cfg(unix)]
        {
            let fd_meta = file.metadata()?;
            match fs::metadata(path) {
                Ok(path_meta) if same_inode(&fd_meta, &path_meta) => {}
                Ok(_) if attempt + 1 < REWRITE_SAFE_MAX_ATTEMPTS => continue,
                Err(e)
                    if e.kind() == io::ErrorKind::NotFound
                        && attempt + 1 < REWRITE_SAFE_MAX_ATTEMPTS =>
                {
                    continue;
                }
                Err(e) => return Err(e),
                Ok(_) => {}
            }
        }

        #[cfg(not(unix))]
        let _ = attempt;

        file.write_all(data)?;
        file.flush()?;
        return Ok(file.metadata()?.len());
    }

    unreachable!("loop always returns on final attempt");
}

/// Append a single line to a `.wal` file (adding a trailing `\n` if absent)
/// using [`append_wal_bytes`]. Returns the resulting file length in bytes.
pub fn append_wal_line(path: &Path, line: &str) -> io::Result<u64> {
    if line.ends_with('\n') {
        append_wal_bytes(path, line.as_bytes())
    } else {
        let mut buf = Vec::with_capacity(line.len() + 1);
        buf.extend_from_slice(line.as_bytes());
        buf.push(b'\n');
        append_wal_bytes(path, &buf)
    }
}

/// Incremental on-disk WAL tailer backed by [`Replica`] and [`WalProgress`].
///
/// Re-reads `.wal` files on disk, merges any newly observed framed lines into
/// per-path [`Replica`] state, and yields only newly unconsumed linearized
/// frames in deterministic `Replica::linearize()` order.
#[derive(Default)]
pub struct WalDiskTailer {
    progress: WalProgress,
    replicas: BTreeMap<String, Replica>,
}

impl WalDiskTailer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_progress(progress: WalProgress) -> Self {
        Self {
            progress,
            replicas: BTreeMap::new(),
        }
    }

    pub fn progress(&self) -> &WalProgress {
        &self.progress
    }

    pub fn progress_mut(&mut self) -> &mut WalProgress {
        &mut self.progress
    }

    pub fn replica(&self, rel_path: &str) -> Option<&Replica> {
        self.replicas.get(rel_path)
    }

    /// Tail one `.wal` file at `abs_path` under logical key `rel_path`,
    /// returning newly unconsumed linearized frames and advancing [`WalProgress`].
    ///
    /// Missing files (`NotFound`) return `Ok(Vec::new())`.
    pub fn tail_file(&mut self, rel_path: &str, abs_path: &Path) -> io::Result<Vec<Frame>> {
        let bytes = match fs::read(abs_path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let text = String::from_utf8_lossy(&bytes);
        let parsed = parse_lines(&text);
        let replica = self.replicas.entry(rel_path.to_string()).or_default();
        for frame in parsed.frames {
            replica.add(frame);
        }
        let new_frames: Vec<Frame> = self
            .progress
            .drain_new_frames(rel_path, replica)
            .into_iter()
            .cloned()
            .collect();
        Ok(new_frames)
    }

    /// Discover and incrementally tail every `.wal` segment under `root`/`prefix`
    /// in chronological order, returning `(rel_path, new_frames)` for segments
    /// that produced at least one new frame.
    pub fn tail_dir(&mut self, root: &Path, prefix: &str) -> io::Result<Vec<(String, Vec<Frame>)>> {
        let segments = discover_wal_segments(root, prefix)?;
        let mut out = Vec::new();
        for seg in segments {
            let frames = self.tail_file(&seg.rel_path, &seg.abs_path)?;
            if !frames.is_empty() {
                out.push((seg.rel_path, frames));
            }
        }
        Ok(out)
    }

    /// Drop cached [`Replica`] and [`WalProgress`] state for an evicted WAL path.
    pub fn forget_path(&mut self, rel_path: &str) -> bool {
        let had_rep = self.replicas.remove(rel_path).is_some();
        let had_prog = self.progress.forget_path(rel_path);
        had_rep || had_prog
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use riftpipe_core::file_types::wal::encode_line;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "riftpipe-wal-seg-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn discover_sorts_chronologically_and_ignores_hidden_and_invalid_files() {
        let tmp = TempDir::new("discover");
        let root = tmp.path();
        let dir = root.join("metrics/a1b2c3d4/dev01");
        fs::create_dir_all(&dir).unwrap();

        fs::write(dir.join("2026-12-20.0001.wal"), b"b").unwrap();
        fs::write(dir.join("2026-12-19.wal"), b"legacy").unwrap();
        fs::write(dir.join("2026-12-20.0000.wal"), b"a").unwrap();
        fs::write(dir.join("2026-12-19.0000.wal"), b"seg0").unwrap();
        // Ignored files:
        fs::write(dir.join(".2026-12-20.0000.wal"), b"hidden").unwrap();
        fs::write(dir.join("not-a-date.wal"), b"bad").unwrap();
        fs::write(dir.join("notes.md"), b"md").unwrap();

        let segs = discover_wal_segments(root, "metrics").unwrap();
        let rels: Vec<&str> = segs.iter().map(|s| s.rel_path.as_str()).collect();
        assert_eq!(
            rels,
            vec![
                "metrics/a1b2c3d4/dev01/2026-12-19.wal",
                "metrics/a1b2c3d4/dev01/2026-12-19.0000.wal",
                "metrics/a1b2c3d4/dev01/2026-12-20.0000.wal",
                "metrics/a1b2c3d4/dev01/2026-12-20.0001.wal",
            ]
        );
    }

    #[test]
    fn select_active_segment_starts_at_0000_and_rolls_over_at_max_bytes() {
        let tmp = TempDir::new("rollover");
        let root = tmp.path();
        let prefix = "metrics/board1/dev1";

        let s0 = select_active_wal_segment(root, prefix, "2026-12-20", 16).unwrap();
        assert_eq!(s0, "metrics/board1/dev1/2026-12-20.0000.wal");

        // Under cap -> stay on 0000.
        append_wal_bytes(&root.join(&s0), b"12345678").unwrap();
        let still_s0 = select_active_wal_segment(root, prefix, "2026-12-20", 16).unwrap();
        assert_eq!(still_s0, s0);

        // Reach cap -> roll over to 0001.
        append_wal_bytes(&root.join(&s0), b"90123456").unwrap();
        let s1 = select_active_wal_segment(root, prefix, "2026-12-20", 16).unwrap();
        assert_eq!(s1, "metrics/board1/dev1/2026-12-20.0001.wal");
    }

    #[test]
    fn append_wal_line_survives_atomic_rewrite() {
        let tmp = TempDir::new("rewrite");
        let path = tmp.path().join("metrics/2026-12-20.0000.wal");

        let len1 = append_wal_line(&path, "first").unwrap();
        assert_eq!(len1, 6);

        // Simulate atomic temp+rename rewrite by another writer (changes inode on Unix).
        let tmp_file = tmp.path().join("metrics/.tmp.wal");
        fs::write(&tmp_file, b"rewritten\n").unwrap();
        fs::rename(&tmp_file, &path).unwrap();

        let len2 = append_wal_line(&path, "second").unwrap();
        assert_eq!(len2, 17);
        assert_eq!(fs::read_to_string(&path).unwrap(), "rewritten\nsecond\n");
    }

    #[test]
    fn disk_tailer_yields_only_newly_appended_frames_across_polls() {
        let tmp = TempDir::new("tailer");
        let root = tmp.path();
        let rel = "metrics/board1/dev1/2026-12-20.0000.wal";
        let abs = root.join(rel);

        let mut writer = Replica::new();
        let f0 = writer.append("dev1", b"{\"v\":1,\"seq\":0}".to_vec());
        let f1 = writer.append("dev1", b"{\"v\":1,\"seq\":1}".to_vec());
        append_wal_line(&abs, &encode_line(&f0)).unwrap();
        append_wal_line(&abs, &encode_line(&f1)).unwrap();

        let mut tailer = WalDiskTailer::new();
        let batch1 = tailer.tail_dir(root, "metrics").unwrap();
        assert_eq!(batch1.len(), 1);
        assert_eq!(batch1[0].0, rel);
        assert_eq!(batch1[0].1.len(), 2);
        assert_eq!(batch1[0].1[0].seq, 0);
        assert_eq!(batch1[0].1[1].seq, 1);
        assert_eq!(tailer.progress().last_seq(rel, "dev1"), Some(1));

        // Second poll with no new data yields nothing.
        assert!(tailer.tail_dir(root, "metrics").unwrap().is_empty());

        // Append a third frame -> only seq 2 is yielded.
        let f2 = writer.append("dev1", b"{\"v\":1,\"seq\":2}".to_vec());
        append_wal_line(&abs, &encode_line(&f2)).unwrap();

        let batch2 = tailer.tail_dir(root, "metrics").unwrap();
        assert_eq!(batch2.len(), 1);
        assert_eq!(batch2[0].1.len(), 1);
        assert_eq!(batch2[0].1[0].seq, 2);
        assert_eq!(tailer.progress().last_seq(rel, "dev1"), Some(2));

        // Discover entries reflects the 3 frames.
        let entries = discover_wal_segment_entries(root, "metrics").unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].frame_seq, Some(2));
        assert_eq!(entries[0].watermarks.get("dev1"), Some(&2));
    }
}
