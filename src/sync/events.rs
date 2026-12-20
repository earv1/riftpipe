//! Native filesystem append-only **event-log** store built on
//! [`riftpipe_core::sync::events`].
//!
//! Byte-for-byte wire/disk compatible with `web/src/storage/events.rs` and
//! `riftboard/cli/cliEvents.ts`:
//! - Per-install random id at `<config_dir>/install-id` (32 lowercase hex chars).
//! - Per-(namespace, author, install) device id via SHA-256 (`"{namespace}\0{author}\0{install_id}"`).
//! - Exclusive dot-lock file (`<events_dir>/.<device>.lock`) with stale takeover
//!   and drop-safe unlock so concurrent writers sharing a device id never lose lines.
//! - Active log `<device>.jsonl` rotates at [`SEGMENT_MAX_BYTES`] into immutable,
//!   exclusively created `<device>.NNNNNN.jsonl` segments; active updates are atomic
//!   dot-temp + rename.

use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use data_encoding::HEXLOWER;
use riftpipe_core::sync::events::{AppendPlan, event_line, next_segment_seq, plan_append};
use sha2::{Digest, Sha256};

pub use riftpipe_core::sync::events::{
    EVENTS_DIR, SEGMENT_MAX_BYTES, events_dir, is_event_log_path, log_path, segment_path,
    valid_log_dir,
};

/// A held lock is taken over once it is this old: an append takes milliseconds, so
/// only a writer that died holding it leaves one this old.
pub const LOCK_STALE_MS: u64 = 10_000;

struct RemoveOnDrop<'a>(&'a Path);

impl Drop for RemoveOnDrop<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0);
    }
}

/// Read or atomically create this install's random id at `<config_dir>/install-id`
/// (32 lowercase hex chars).
///
/// Racing processes write a unique dot-temp file and `hard_link` it into place so
/// only one writer wins and every process converges on the same id.
pub fn install_id(config_dir: &Path) -> io::Result<String> {
    let path = config_dir.join("install-id");
    for _ in 0..50 {
        match fs::read_to_string(&path) {
            Ok(raw) => {
                let id = raw.trim();
                if is_valid_install_id(id) {
                    return Ok(id.to_string());
                }
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{} is not a valid 32-char lowercase hex install id",
                        path.display()
                    ),
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }

        fs::create_dir_all(config_dir)?;
        let bytes: [u8; 16] = rand::random();
        let candidate = HEXLOWER.encode(&bytes);
        let tmp = config_dir.join(format!(
            ".install-id.{}.{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::write(&tmp, format!("{candidate}\n"))?;
        let _cleanup = RemoveOnDrop(&tmp);
        match fs::hard_link(&tmp, &path) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::other(format!(
        "couldn't read or create {}",
        path.display()
    )))
}

fn is_valid_install_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Derive a deterministic 64-char lowercase hex device id:
/// `sha256("{namespace}\0{author}\0{install_id}")`.
pub fn device_id_for(namespace: &str, author: &str, install_id: &str) -> String {
    let input = format!("{namespace}\0{author}\0{install_id}");
    HEXLOWER.encode(&Sha256::digest(input.as_bytes()))
}

/// Run `f` while holding an exclusive lock file at `lock_path`.
///
/// Creates parent directories as needed, takes over a lock whose mtime is older
/// than `stale_ms`, times out after `3 * stale_ms` with [`io::ErrorKind::TimedOut`],
/// and always removes `lock_path` on return or panic.
pub fn with_file_lock<T, F>(lock_path: &Path, stale_ms: u64, f: F) -> io::Result<T>
where
    F: FnOnce() -> io::Result<T>,
{
    if let Some(parent) = lock_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let stale = Duration::from_millis(stale_ms);
    let timeout = Duration::from_millis(stale_ms.saturating_mul(3));
    let start = Instant::now();

    loop {
        match OpenOptions::new().write(true).create_new(true).open(lock_path) {
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }

        if let Ok(meta) = fs::metadata(lock_path) {
            if let Ok(mtime) = meta.modified() {
                if let Ok(age) = SystemTime::now().duration_since(mtime) {
                    if age > stale {
                        let _ = fs::remove_file(lock_path);
                        continue;
                    }
                }
            }
        }

        if start.elapsed() > timeout {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{} stays locked", lock_path.display()),
            ));
        }

        let sleep_ms = 5 + (rand::random::<u64>() % 11);
        std::thread::sleep(Duration::from_millis(sleep_ms));
    }

    let _guard = RemoveOnDrop(lock_path);
    f()
}

/// Append one JSONL event to `<root_dir>/<events_dir(log_dir)>/<device>.jsonl`.
///
/// Holds `<events_dir>/.<device>.lock` during the read-plan-rotate-write cycle.
/// When the active file would exceed [`SEGMENT_MAX_BYTES`], archives the existing
/// active contents to the next free `<device>.NNNNNN.jsonl` created exclusively,
/// then atomically replaces the active log via dot-temp + rename.
pub fn append_event(
    root_dir: &Path,
    log_dir: &str,
    device: &str,
    kind: &str,
    data: &serde_json::Value,
    now_iso: &str,
) -> io::Result<()> {
    if !valid_log_dir(log_dir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid log_dir: {log_dir:?}"),
        ));
    }

    let line = event_line(now_iso, device, kind, &data.to_string());
    let ev_dir = root_dir.join(events_dir(log_dir));
    let lock_path = ev_dir.join(format!(".{device}.lock"));
    let active_path = root_dir.join(log_path(log_dir, device));

    with_file_lock(&lock_path, LOCK_STALE_MS, || {
        let cur = match fs::read_to_string(&active_path) {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };

        match plan_append(&cur, &line, SEGMENT_MAX_BYTES) {
            AppendPlan::AppendActive { active } => {
                write_atomic(&ev_dir, &active_path, device, active.as_bytes())
            }
            AppendPlan::Rotate { archive, active } => {
                archive_segment(root_dir, &ev_dir, log_dir, device, archive.as_bytes())?;
                write_atomic(&ev_dir, &active_path, device, active.as_bytes())
            }
        }
    })
}

fn archive_segment(
    root_dir: &Path,
    ev_dir: &Path,
    log_dir: &str,
    device: &str,
    archive: &[u8],
) -> io::Result<()> {
    let names = list_entry_names(ev_dir)?;
    let first = next_segment_seq(&names, device);
    for offset in 0..10_000u32 {
        let Some(seq) = first.checked_add(offset) else {
            break;
        };
        let seg_path = root_dir.join(segment_path(log_dir, device, seq));
        match OpenOptions::new().write(true).create_new(true).open(&seg_path) {
            Ok(mut file) => {
                file.write_all(archive)?;
                return Ok(());
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "no free event-log segment number for {device} in {}",
            ev_dir.display()
        ),
    ))
}

fn write_atomic(dir: &Path, dest: &Path, device: &str, bytes: &[u8]) -> io::Result<()> {
    let tmp = dir.join(format!(
        ".{device}.{}.{:016x}.tmp",
        std::process::id(),
        rand::random::<u64>()
    ));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
    let cleanup = RemoveOnDrop(&tmp);
    file.write_all(bytes)?;
    drop(file);
    fs::rename(&tmp, dest)?;
    std::mem::forget(cleanup);
    Ok(())
}

fn list_entry_names(dir: &Path) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        if let Ok(name) = entry.file_name().into_string() {
            names.push(name);
        }
    }
    Ok(names)
}

/// Read and merge JSONL events from `<root_dir>/<events_dir(d)>` for `Some(d)`,
/// or from tree-level `events/` (`scope = ""`) plus every valid top-level
/// `<d>/events/` (`scope = d`) when `log_dir` is `None`.
///
/// Ignores dot-files, malformed JSON lines, and non-object JSON values; sets
/// `scope` on each returned event object; and stably sorts by `ts` ascending.
pub fn read_events(
    root_dir: &Path,
    log_dir: Option<&str>,
) -> io::Result<Vec<serde_json::Value>> {
    let dirs = match log_dir {
        Some(d) => {
            if !valid_log_dir(d) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid log_dir: {d:?}"),
                ));
            }
            vec![d.to_string()]
        }
        None => discover_log_dirs(root_dir)?,
    };

    let mut events = Vec::new();
    for d in dirs {
        let ev_dir = root_dir.join(events_dir(&d));
        let entries = match fs::read_dir(&ev_dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let mut files = Vec::new();
        for entry in entries {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with('.') || !name.ends_with(".jsonl") {
                continue;
            }
            if entry.file_type()?.is_file() {
                files.push(name);
            }
        }
        files.sort();
        for fname in files {
            let text = match fs::read_to_string(ev_dir.join(&fname)) {
                Ok(s) => s,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            for line in text.lines() {
                let Ok(mut val) = serde_json::from_str::<serde_json::Value>(line) else {
                    continue;
                };
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("scope".into(), serde_json::Value::String(d.clone()));
                    events.push(val);
                }
            }
        }
    }

    events.sort_by(|a, b| {
        let ka = a.get("ts").and_then(|v| v.as_str()).unwrap_or("");
        let kb = b.get("ts").and_then(|v| v.as_str()).unwrap_or("");
        ka.cmp(kb)
    });
    Ok(events)
}

fn discover_log_dirs(root_dir: &Path) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(root_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut subdirs = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.is_empty() && valid_log_dir(&name) && entry.file_type()?.is_dir() {
            subdirs.push(name);
        }
    }
    subdirs.sort();
    let mut dirs = Vec::with_capacity(subdirs.len() + 1);
    dirs.push(String::new());
    dirs.extend(subdirs);
    Ok(dirs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::sync::{Arc, Barrier};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "riftpipe-events-{label}-{}-{:016x}",
                std::process::id(),
                rand::random::<u64>()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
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
    fn install_id_creates_idempotent_hex_and_cleans_temp_files() {
        let tmp = TempDir::new("install-id");
        let cfg = tmp.path().join("nested/config");

        let id1 = install_id(&cfg).unwrap();
        assert_eq!(id1.len(), 32);
        assert!(id1.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));

        let id2 = install_id(&cfg).unwrap();
        assert_eq!(id1, id2);

        let entries = list_entry_names(&cfg).unwrap();
        assert_eq!(entries, vec!["install-id"]);
    }

    #[test]
    fn install_id_rejects_corrupt_file() {
        let tmp = TempDir::new("install-id-corrupt");
        let file = tmp.path().join("install-id");
        for bad in [
            "not-hex\n",
            "0123456789ABCDEF0123456789ABCDEF\n", // uppercase
            "0123456789abcdef\n",                 // too short
        ] {
            fs::write(&file, bad).unwrap();
            let err = install_id(tmp.path()).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "input: {bad:?}");
        }
    }

    #[test]
    fn install_id_multi_thread_race_converges() {
        let tmp = TempDir::new("install-id-race");
        let cfg = Arc::new(tmp.path().join("cfg"));
        let threads = 12;
        let barrier = Arc::new(Barrier::new(threads));

        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let cfg = Arc::clone(&cfg);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    install_id(&cfg).unwrap()
                })
            })
            .collect();

        let ids: HashSet<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(ids.len(), 1, "all threads must converge on one id: {ids:?}");
        assert_eq!(list_entry_names(&cfg).unwrap(), vec!["install-id"]);
    }

    #[test]
    fn device_id_for_matches_cli_events_sha256_vector() {
        // Matches sha256("riftboard\0alice\00123456789abcdef0123456789abcdef")
        // from riftboard/cli/cliEvents.ts::deviceIdFor.
        let id = device_id_for("riftboard", "alice", "0123456789abcdef0123456789abcdef");
        assert_eq!(
            id,
            "6b5ff6b51357b7cc177e4560b322d43ce75b50443eac5640db2c7c47177494cb"
        );
        assert_eq!(id.len(), 64);
        assert_ne!(
            id,
            device_id_for("riftboard", "bob", "0123456789abcdef0123456789abcdef")
        );
        assert_ne!(
            id,
            device_id_for("other", "alice", "0123456789abcdef0123456789abcdef")
        );
    }

    #[test]
    fn with_file_lock_serializes_contention() {
        let tmp = TempDir::new("lock-contention");
        let lock = Arc::new(tmp.path().join("sub/.dev.lock"));
        let counter = Arc::new(tmp.path().join("counter"));
        fs::write(&*counter, "0").unwrap();

        let threads = 8;
        let barrier = Arc::new(Barrier::new(threads));
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let lock = Arc::clone(&lock);
                let counter = Arc::clone(&counter);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    for _ in 0..5 {
                        with_file_lock(&lock, LOCK_STALE_MS, || {
                            let n: usize = fs::read_to_string(&*counter)?.trim().parse().unwrap();
                            std::thread::sleep(Duration::from_millis(1));
                            fs::write(&*counter, (n + 1).to_string())?;
                            Ok(())
                        })
                        .unwrap();
                    }
                })
            })
            .collect();

        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(fs::read_to_string(&*counter).unwrap(), "40");
        assert!(!lock.exists(), "lock file must be removed after unlock");
    }

    #[test]
    fn with_file_lock_takes_over_stale_lock_and_times_out_when_fresh() {
        let tmp = TempDir::new("lock-stale");
        let lock = tmp.path().join(".dev.lock");

        // Fresh lock held past 3 * stale_ms times out (we keep refreshing mtime? No:
        // with stale_ms = 200, a fresh lock with mtime in the future is never stale,
        // so it must time out after ~600ms — use stale_ms = 30 for a fast test).
        let f = fs::File::create(&lock).unwrap();
        f.set_modified(SystemTime::now() + Duration::from_secs(60)).unwrap();
        drop(f);
        let err = with_file_lock(&lock, 30, || Ok(())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);

        // Stale lock (mtime well in the past) is taken over immediately.
        let f = fs::OpenOptions::new().write(true).open(&lock).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(60)).unwrap();
        drop(f);
        let ran = with_file_lock(&lock, 50, || Ok(42)).unwrap();
        assert_eq!(ran, 42);
        assert!(!lock.exists());
    }

    #[test]
    fn with_file_lock_cleans_up_on_err_and_panic() {
        let tmp = TempDir::new("lock-cleanup");
        let lock = tmp.path().join(".dev.lock");

        let err = with_file_lock::<(), _>(&lock, LOCK_STALE_MS, || {
            assert!(lock.exists());
            Err(io::Error::other("boom"))
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert!(!lock.exists());

        let lock_clone = lock.clone();
        let res = std::panic::catch_unwind(move || {
            let _ = with_file_lock::<(), _>(&lock_clone, LOCK_STALE_MS, || {
                panic!("kaboom");
            });
        });
        assert!(res.is_err());
        assert!(!lock.exists());
    }

    #[test]
    fn append_event_validates_log_dir_and_strips_reserved_fields() {
        let tmp = TempDir::new("append-basic");

        for bad in [".hidden", "events", "a/b", "a\\b", ".."] {
            let err = append_event(
                tmp.path(),
                bad,
                "dev1",
                "card.edit",
                &serde_json::json!({}),
                "2026-12-20T00:00:00Z",
            )
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "bad dir: {bad}");
        }

        append_event(
            tmp.path(),
            "",
            "dev1",
            "card.create",
            &serde_json::json!({
                "id": "tk_1",
                "ts": "spoofed",
                "device": "spoofed",
                "kind": "spoofed",
                "scope": "spoofed"
            }),
            "2026-12-20T00:00:01Z",
        )
        .unwrap();

        let events = read_events(tmp.path(), Some("")).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["ts"], "2026-12-20T00:00:01Z");
        assert_eq!(events[0]["device"], "dev1");
        assert_eq!(events[0]["kind"], "card.create");
        assert_eq!(events[0]["scope"], "");
        assert_eq!(events[0]["id"], "tk_1");
    }

    #[test]
    fn append_event_rotates_at_16kib_and_skips_existing_segments() {
        let tmp = TempDir::new("append-rotate");
        let payload = "x".repeat(4_000);

        // Pre-populate segment 000001 to verify next_segment_seq skips to 000002.
        let ev_dir = tmp.path().join(events_dir("proj"));
        fs::create_dir_all(&ev_dir).unwrap();
        fs::write(tmp.path().join(segment_path("proj", "dev1", 1)), "{\"ts\":\"2026-01-01T00:00:00Z\",\"device\":\"dev1\",\"kind\":\"old\"}\n").unwrap();

        // 5 events * ~4 KiB > 16 KiB -> triggers rotation into dev1.000002.jsonl.
        for i in 0..5 {
            append_event(
                tmp.path(),
                "proj",
                "dev1",
                "bulk",
                &serde_json::json!({ "seq": i, "pad": payload }),
                &format!("2026-12-20T00:00:0{i}Z"),
            )
            .unwrap();
        }

        let seg1 = tmp.path().join(segment_path("proj", "dev1", 1));
        let seg2 = tmp.path().join(segment_path("proj", "dev1", 2));
        let active = tmp.path().join(log_path("proj", "dev1"));
        assert!(seg1.exists());
        assert!(seg2.exists(), "rotation must create segment 000002");
        assert!(active.exists());
        // Original seg1 must remain untouched.
        assert!(fs::read_to_string(&seg1).unwrap().contains("\"old\""));
        assert!(fs::read_to_string(&seg2).unwrap().len() <= SEGMENT_MAX_BYTES);

        let all = read_events(tmp.path(), Some("proj")).unwrap();
        assert_eq!(all.len(), 6);
        assert_eq!(all[0]["kind"], "old");
        for i in 0..5 {
            assert_eq!(all[i + 1]["seq"], i);
        }
    }

    #[test]
    fn append_event_concurrent_threads_lose_zero_lines() {
        let tmp = TempDir::new("append-concurrent");
        let root = Arc::new(tmp.path().to_path_buf());
        let threads = 6;
        let per_thread = 15;
        let barrier = Arc::new(Barrier::new(threads));

        let handles: Vec<_> = (0..threads)
            .map(|t| {
                let root = Arc::clone(&root);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    for i in 0..per_thread {
                        let id = t * per_thread + i;
                        append_event(
                            &root,
                            "alpha",
                            "shared-dev",
                            "ping",
                            &serde_json::json!({ "id": id, "pad": "p".repeat(500) }),
                            &format!("2026-12-20T00:{:02}:{:02}Z", t, i),
                        )
                        .unwrap();
                    }
                })
            })
            .collect();

        for h in handles {
            h.join().unwrap();
        }

        let events = read_events(&root, Some("alpha")).unwrap();
        assert_eq!(events.len(), threads * per_thread);
        let ids: HashSet<u64> = events.iter().map(|e| e["id"].as_u64().unwrap()).collect();
        assert_eq!(ids.len(), threads * per_thread);
    }

    #[test]
    fn read_events_merges_segments_devices_and_dirs_and_skips_noise() {
        let tmp = TempDir::new("read-merge");

        // Missing root or empty dirs return empty.
        assert!(read_events(&tmp.path().join("nope"), None).unwrap().is_empty());
        assert!(read_events(tmp.path(), Some("")).unwrap().is_empty());

        // Invalid log_dir returns InvalidInput.
        assert_eq!(
            read_events(tmp.path(), Some("../escape")).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        // Tree-level events from two devices.
        append_event(
            tmp.path(),
            "",
            "devA",
            "auth.grant",
            &serde_json::json!({ "n": 3 }),
            "2026-12-20T00:00:03Z",
        )
        .unwrap();
        append_event(
            tmp.path(),
            "",
            "devB",
            "auth.claim",
            &serde_json::json!({ "n": 1 }),
            "2026-12-20T00:00:01Z",
        )
        .unwrap();

        // Project-level events (active + rotated segment + malformed lines + dot-file).
        append_event(
            tmp.path(),
            "alpha",
            "devA",
            "card.move",
            &serde_json::json!({ "n": 2 }),
            "2026-12-20T00:00:02Z",
        )
        .unwrap();
        let alpha_ev = tmp.path().join(events_dir("alpha"));
        fs::write(
            alpha_ev.join("devA.000001.jsonl"),
            concat!(
                "not-json\n",
                "null\n",
                "42\n",
                "[1,2]\n",
                "\"str\"\n",
                "{\"ts\":\"2026-12-20T00:00:00Z\",\"device\":\"devA\",\"kind\":\"card.create\",\"n\":0}\n",
            ),
        )
        .unwrap();
        // Dot-file must be ignored.
        fs::write(
            alpha_ev.join(".temp.jsonl"),
            "{\"ts\":\"2026-12-20T00:00:00Z\",\"device\":\"devA\",\"kind\":\"ignored\"}\n",
        )
        .unwrap();
        // Hidden top-level dir must be ignored.
        let hidden_ev = tmp.path().join(".git/events");
        fs::create_dir_all(&hidden_ev).unwrap();
        fs::write(
            hidden_ev.join("devA.jsonl"),
            "{\"ts\":\"2026-12-20T00:00:00Z\",\"device\":\"devA\",\"kind\":\"ignored-dir\"}\n",
        )
        .unwrap();

        let all = read_events(tmp.path(), None).unwrap();
        assert_eq!(all.len(), 4);
        assert_eq!(all[0]["n"], 0);
        assert_eq!(all[0]["scope"], "alpha");
        assert_eq!(all[1]["n"], 1);
        assert_eq!(all[1]["scope"], "");
        assert_eq!(all[2]["n"], 2);
        assert_eq!(all[2]["scope"], "alpha");
        assert_eq!(all[3]["n"], 3);
        assert_eq!(all[3]["scope"], "");

        let only_alpha = read_events(tmp.path(), Some("alpha")).unwrap();
        assert_eq!(only_alpha.len(), 2);
        assert!(only_alpha.iter().all(|e| e["scope"] == "alpha"));
    }
}
