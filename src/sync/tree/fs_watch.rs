use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc::UnboundedReceiver;

use riftpipe_core::sync::{record_name, DurablePath, PathFilter};

use crate::net::{anyerr, Result};
pub(super) fn escapes(path: &str) -> bool {
    Path::new(path).components().any(|c| matches!(c, Component::ParentDir | Component::RootDir))
}

/// Any path with a `.`-prefixed component is machine-local (top-level `.site`
/// — the per-machine site id — nested `tickets/.hidden`, editor droppings) and
/// must never cross the wire, in EITHER direction.
pub(super) fn hidden(rel: &str) -> bool {
    super::atomic::is_riftpipe_temp_path(Path::new(rel))
        || rel.split('/').any(|c| c.starts_with('.'))
}

/// Never-synced dot-dir holding one durable record per path (`<record_name>.rec`):
/// directly inside it for link sync, under `<hex topic>/` for a mesh board (see
/// [`TreePeer::set_board`]).
pub(crate) const SYNC_DIR: &str = ".riftpipe-sync";
/// How often the drivers check for local deletes ([`TreePeer::periodic`], or
/// [`TreePeer::detect_missing`] without a watcher). A delete needs two checks in a row, so this is
/// also the grace window that protects an editor's atomic save.
pub(crate) const DELETE_CHECK: Duration = Duration::from_secs(1);
/// Default interval of the safety-net full rescan. The watcher is the change source; the rescan
/// only catches what it missed, and costs a read of every file, so it's rare.
pub(super) const SAFETY_SCAN_SECS: u64 = 120;
/// The safety-net interval: `RIFTPIPE_SAFETY_SCAN_SECS` (at least 5), default [`SAFETY_SCAN_SECS`].
pub(super) fn safety_scan_interval() -> Duration {
    let secs = std::env::var("RIFTPIPE_SAFETY_SCAN_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(SAFETY_SCAN_SECS, |n| n.max(5));
    Duration::from_secs(secs)
}
pub(super) fn record_path(records: &Path, rel: &str) -> PathBuf {
    records.join(format!("{}.rec", record_name(rel)))
}
pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
/// Every decodable record directly in `records`, by path.
pub(super) fn load_records(records: &Path) -> HashMap<String, DurablePath> {
    let mut out = HashMap::new();
    let Ok(entries) = std::fs::read_dir(records) else { return out };
    for e in entries.flatten() {
        let p = e.path();
        if p.extension().and_then(|e| e.to_str()) != Some("rec") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&p) else { continue };
        let Ok(rec) = postcard::from_bytes::<DurablePath>(&bytes) else { continue };
        if p == record_path(records, &rec.path) {
            out.insert(rec.path.clone(), rec);
        }
    }
    out
}

#[cfg(test)]
pub(super) fn rel_of(full: &Path, dir: &Path) -> Option<String> {
    let rel = full.strip_prefix(dir).ok()?.to_string_lossy().replace('\\', "/");
    if rel.is_empty() || hidden(&rel) {
        None
    } else {
        Some(rel)
    }
}
pub(super) fn rel_of_filtered(full: &Path, dir: &Path, filter: &PathFilter) -> Option<String> {
    rel_of_entry(full, dir, filter, false)
}

pub(super) fn rel_of_entry(
    full: &Path,
    dir: &Path,
    filter: &PathFilter,
    is_dir: bool,
) -> Option<String> {
    let rel = full.strip_prefix(dir).ok()?.to_string_lossy().replace('\\', "/");
    if rel.is_empty() || super::atomic::is_riftpipe_temp_path(Path::new(&rel)) {
        return None;
    }
    let allowed = if is_dir {
        filter.allows_dir(&rel)
    } else {
        filter.allows_file(&rel)
    };
    allowed.then_some(rel)
}

fn watch_event_allowed(path: &Path, root: &Path, filter: &PathFilter) -> bool {
    if path == root {
        return true;
    }
    let Ok(rel_path) = path.strip_prefix(root) else {
        return false;
    };
    if super::atomic::is_riftpipe_temp_path(rel_path) {
        return false;
    }
    let rel = rel_path.to_string_lossy().replace('\\', "/");
    if rel.is_empty() {
        return false;
    }
    if path.is_dir() {
        filter.allows_dir(&rel)
    } else {
        filter.allows_file(&rel)
    }
}

/// Remove now-empty directories from `removed`'s parent up to (not including) `root`.
pub(super) fn prune_empty_dirs(removed: &Path, root: &Path) {
    let mut cur = removed.parent();
    while let Some(d) = cur {
        if d == root || !d.starts_with(root) || std::fs::remove_dir(d).is_err() {
            break;
        }
        cur = d.parent();
    }
}

/// Create the dir if needed and canonicalize it so it matches the
/// watcher's event paths (on macOS /var is a symlink to /private/var, which
/// would otherwise break `strip_prefix`).
pub fn prepare_dir(dir: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(dir).map_err(anyerr)?;
    std::fs::canonicalize(dir).map_err(anyerr)
}

/// Whether a watcher event reports a content/namespace change. Read-only
/// access events (`Open`, `Read`, `Close(Read|Execute|Any)`, ...) are noise —
/// and feedback: re-reading a file to diff it fires `IN_OPEN` for that same
/// path, which would queue it again forever. `Any`/`Other` stay true (they can
/// mean "rescan"); only `Access(Close(Write))` counts among access kinds.
pub(crate) fn is_change(kind: &notify::EventKind) -> bool {
    use notify::event::{AccessKind, AccessMode};
    match kind {
        notify::EventKind::Access(AccessKind::Close(AccessMode::Write)) => true,
        notify::EventKind::Access(_) => false,
        _ => true,
    }
}

/// Start a recursive watcher on `dir`, feeding event paths into the returned
/// channel. If the watcher can't start, warn and return `(None, rx)` — the
/// caller passes `poll = watcher.is_none()` to [`run`] so the session degrades
/// to the fallback poll instead of aborting (folder mode does the same).
pub fn watch(dir: &Path) -> (Option<RecommendedWatcher>, UnboundedReceiver<PathBuf>) {
    watch_filtered(dir, PathFilter::allow_all())
}

/// Start a recursive watcher on `dir` filtered by `filter`.
pub fn watch_filtered(
    dir: &Path,
    filter: PathFilter,
) -> (Option<RecommendedWatcher>, UnboundedReceiver<PathBuf>) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let root = dir.to_path_buf();
    let mut watcher = match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        match res {
            Ok(ev) => {
                // Lost events (inotify IN_Q_OVERFLOW, FSEvents MustScanSubDirs) ask for a full
                // rescan, sent as the watch root itself (see `TreePeer::watch_event`).
                if ev.need_rescan() {
                    let _ = tx.send(root.clone());
                }
                if !is_change(&ev.kind) {
                    return;
                }
                // Filtered/internal/temp paths must not even wake the loop.
                for p in ev.paths.into_iter().filter(|p| watch_event_allowed(p, &root, &filter)) {
                    let _ = tx.send(p);
                }
            }
            // A watch error (a watch that couldn't be added or was lost): rescan everything.
            Err(_) => {
                let _ = tx.send(root.clone());
            }
        }
    }) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("[tree] watcher unavailable ({e}); falling back to poll");
            return (None, rx);
        }
    };
    if let Err(e) = watcher.watch(dir, RecursiveMode::Recursive) {
        eprintln!("[tree] watch failed ({e}); falling back to poll");
        return (None, rx);
    }
    (Some(watcher), rx)
}

/// Start a watcher scoped to `target`:
/// - `ContentTarget::Dir(dir)`: recursive watch via [`watch`].
/// - `ContentTarget::File(file)`: non-recursive watch on `file`'s parent directory,
///   filtering strictly to events matching `file` (capturing atomic temp+rename saves
///   without waking on unrelated sibling files).
pub fn watch_target(
    target: &crate::sync::layout::ContentTarget,
) -> (Option<RecommendedWatcher>, UnboundedReceiver<PathBuf>) {
    watch_target_filtered(target, PathFilter::allow_all())
}

/// Start a watcher scoped to `target` and filtered by `filter`.
pub fn watch_target_filtered(
    target: &crate::sync::layout::ContentTarget,
    filter: PathFilter,
) -> (Option<RecommendedWatcher>, UnboundedReceiver<PathBuf>) {
    match target {
        crate::sync::layout::ContentTarget::Dir(dir) => watch_filtered(dir, filter),
        crate::sync::layout::ContentTarget::File(file_path) => {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
            let parent = target.content_root().to_path_buf();
            let exact = file_path.clone();
            let exact_allowed = exact
                .strip_prefix(&parent)
                .ok()
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .is_some_and(|rel| filter.allows_file(&rel));
            let mut watcher =
                match notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                    match res {
                        Ok(ev) => {
                            if ev.need_rescan() && exact_allowed {
                                let _ = tx.send(exact.clone());
                            }
                            if !is_change(&ev.kind) {
                                return;
                            }
                            for p in ev.paths {
                                if exact_allowed
                                    && p == exact
                                    && !super::atomic::is_riftpipe_temp_path(&p)
                                {
                                    let _ = tx.send(p);
                                }
                            }
                        }
                        Err(_) => {
                            if exact_allowed {
                                let _ = tx.send(exact.clone());
                            }
                        }
                    }
                }) {
                    Ok(w) => w,
                    Err(e) => {
                        eprintln!("[tree] watcher unavailable ({e}); falling back to poll");
                        return (None, rx);
                    }
                };
            if let Err(e) = watcher.watch(&parent, RecursiveMode::NonRecursive) {
                eprintln!("[tree] watch failed ({e}); falling back to poll");
                return (None, rx);
            }
            (Some(watcher), rx)
        }
    }
}

/// Collect regular files matching `target`:
/// - `ContentTarget::Dir(dir)`: all non-hidden files recursively via [`scan_files`].
/// - `ContentTarget::File(file)`: `vec![file]` if it exists as a regular file, else empty.
#[allow(dead_code)]
pub(super) fn scan_target(target: &crate::sync::layout::ContentTarget) -> Vec<PathBuf> {
    scan_target_filtered(target, &PathFilter::allow_all())
}

/// Collect regular files matching `target` and allowed by `filter`.
pub(super) fn scan_target_filtered(
    target: &crate::sync::layout::ContentTarget,
    filter: &PathFilter,
) -> Vec<PathBuf> {
    match target {
        crate::sync::layout::ContentTarget::Dir(dir) => {
            let mut out = Vec::new();
            scan_files_filtered(dir, filter, &mut out);
            out
        }
        crate::sync::layout::ContentTarget::File(file_path) => {
            let parent = target.content_root();
            if std::fs::symlink_metadata(file_path).is_ok_and(|m| m.is_file())
                && rel_of_filtered(file_path, parent, filter).is_some()
            {
                vec![file_path.clone()]
            } else {
                Vec::new()
            }
        }
    }
}

/// Collect every regular file under `dir`, skipping any dot-component (manual
/// recursion — the tree is small and this avoids a walkdir dependency).
pub(crate) fn scan_files(dir: &Path, out: &mut Vec<PathBuf>) {
    scan_files_filtered(dir, &PathFilter::allow_all(), out);
}

/// Collect every regular file under `dir` permitted by `filter`, pruning disallowed
/// directories before descending into them.
pub(crate) fn scan_files_filtered(dir: &Path, filter: &PathFilter, out: &mut Vec<PathBuf>) {
    scan_files_filtered_under(dir, dir, filter, out);
}

/// Collect every regular file under `cur` (which is inside `root`) permitted by `filter`,
/// computing filter matches relative to `root` and pruning disallowed subdirectories.
pub(super) fn scan_files_filtered_under(
    cur: &Path,
    root: &Path,
    filter: &PathFilter,
    out: &mut Vec<PathBuf>,
) {
    let Ok(entries) = std::fs::read_dir(cur) else { return };
    for e in entries.flatten() {
        let name = e.file_name();
        let name_lossy = name.to_string_lossy();
        if super::atomic::is_riftpipe_temp_name(&name_lossy) {
            continue;
        }
        let p = e.path();
        let Ok(rel_path) = p.strip_prefix(root) else { continue };
        let rel = rel_path.to_string_lossy().replace('\\', "/");
        if rel.is_empty() {
            continue;
        }
        if p.is_dir() {
            if filter.allows_dir(&rel) {
                scan_files_filtered_under(&p, root, filter, out);
            }
        } else if p.is_file() && filter.allows_file(&rel) {
            out.push(p);
        }
    }
}
