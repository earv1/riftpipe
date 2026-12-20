use std::time::{Duration, SystemTime};

use super::*;

#[test]
fn can_skip_checks_metadata_and_min_age() {
    let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let base = SeenFileStat {
        len: 42,
        mtime: t0,
        #[cfg(unix)]
        dev: 1,
        #[cfg(unix)]
        ino: 100,
    };

    // Exact boundary: age == STAT_SKIP_MIN_AGE -> skip.
    assert!(base.can_skip(&base, t0 + STAT_SKIP_MIN_AGE));
    assert!(base.can_skip(&base, t0 + STAT_SKIP_MIN_AGE + Duration::from_secs(60)));

    // Below minimum age -> do not skip.
    assert!(!base.can_skip(&base, t0));
    assert!(!base.can_skip(&base, t0 + STAT_SKIP_MIN_AGE - Duration::from_millis(1)));

    // Future mtime / clock skew (mtime > now) -> do not skip.
    assert!(!base.can_skip(&base, t0 - Duration::from_secs(1)));

    // Changed len -> do not skip.
    let diff_len = SeenFileStat { len: 43, ..base.clone() };
    assert!(!base.can_skip(&diff_len, t0 + Duration::from_secs(10)));

    // Changed mtime -> do not skip.
    let diff_mtime = SeenFileStat { mtime: t0 + Duration::from_secs(1), ..base.clone() };
    assert!(!base.can_skip(&diff_mtime, t0 + Duration::from_secs(10)));

    #[cfg(unix)]
    {
        let diff_ino = SeenFileStat { ino: 101, ..base.clone() };
        assert!(!base.can_skip(&diff_ino, t0 + Duration::from_secs(10)));
        let diff_dev = SeenFileStat { dev: 2, ..base.clone() };
        assert!(!base.can_skip(&diff_dev, t0 + Duration::from_secs(10)));
    }
}

#[test]
fn aged_unchanged_file_skips_read_and_recent_or_skewed_does_not() {
    let d = dir("stat-skip-basic");
    let path = d.join("data.bin");
    std::fs::write(&path, b"hello").unwrap();

    let mut peer = TreePeer::new();
    let msgs = peer.local_changes(&path, &d);
    assert_eq!(msgs.len(), 1);
    assert!(peer.seen_stat.contains_key("data.bin"));
    assert_eq!(peer.stat_skip_hits, 0);

    let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();

    // Recent (< STAT_SKIP_MIN_AGE): must NOT skip.
    assert!(peer.local_changes_at(&path, &d, mtime + STAT_SKIP_MIN_AGE - Duration::from_millis(1)).is_empty());
    assert_eq!(peer.stat_skip_hits, 0);

    // Clock skew (mtime > now): must NOT skip.
    assert!(peer.local_changes_at(&path, &d, mtime - Duration::from_secs(5)).is_empty());
    assert_eq!(peer.stat_skip_hits, 0);

    // Aged (>= STAT_SKIP_MIN_AGE) and unchanged: MUST skip.
    assert!(peer.local_changes_at(&path, &d, mtime + STAT_SKIP_MIN_AGE).is_empty());
    assert_eq!(peer.stat_skip_hits, 1);

    // Same-size edit within the 2s window must still be detected and pushed.
    std::fs::write(&path, b"world").unwrap();
    let edited = peer.local_changes_at(&path, &d, mtime);
    assert_eq!(edited.len(), 1, "same-size edit within min-age window must be read and pushed");
    assert_eq!(peer.stat_skip_hits, 1);

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn changed_len_and_atomic_rename_bypass_stat_skip() {
    let d = dir("stat-skip-mutations");
    let path = d.join("item.bin");
    std::fs::write(&path, b"aaaa").unwrap();

    let mut peer = TreePeer::new();
    assert_eq!(peer.local_changes(&path, &d).len(), 1);

    let mtime0 = std::fs::metadata(&path).unwrap().modified().unwrap();
    let far_future = mtime0 + Duration::from_secs(300);

    // Aged unchanged -> skip.
    assert!(peer.local_changes_at(&path, &d, far_future).is_empty());
    assert_eq!(peer.stat_skip_hits, 1);

    // Length change -> must not skip.
    std::fs::write(&path, b"aaaa-longer").unwrap();
    assert_eq!(peer.local_changes_at(&path, &d, far_future).len(), 1);
    assert_eq!(peer.stat_skip_hits, 1);

    // Atomic rename replacement with identical length (new inode on unix).
    let tmp = d.join(".item.bin.tmp");
    std::fs::write(&tmp, b"bbbb-longer").unwrap();
    std::fs::rename(&tmp, &path).unwrap();
    let msgs = peer.local_changes_at(&path, &d, far_future);
    assert_eq!(msgs.len(), 1, "atomic rename replacement must not be skipped");
    assert_eq!(peer.stat_skip_hits, 1);

    // Subsequent aged check with no further changes skips again.
    let mtime_after = std::fs::metadata(&path).unwrap().modified().unwrap();
    assert!(peer.local_changes_at(&path, &d, mtime_after + STAT_SKIP_MIN_AGE).is_empty());
    assert_eq!(peer.stat_skip_hits, 2);

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn pending_failed_writes_or_removes_never_stat_skip() {
    let d = dir("stat-skip-failed-flags");
    let path = d.join("note.bin");
    std::fs::write(&path, b"payload").unwrap();

    let mut peer = TreePeer::new();
    assert_eq!(peer.local_changes(&path, &d).len(), 1);

    let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
    let aged = mtime + Duration::from_secs(60);

    peer.failed_writes.insert("note.bin".into());
    assert!(peer.local_changes_at(&path, &d, aged).is_empty());
    assert_eq!(peer.stat_skip_hits, 0, "failed_writes must disable stat-skip");
    peer.failed_writes.remove("note.bin");

    peer.failed_removes.insert("note.bin".into());
    assert!(peer.local_changes_at(&path, &d, aged).is_empty());
    assert_eq!(peer.stat_skip_hits, 0, "failed_removes must disable stat-skip");
    peer.failed_removes.remove("note.bin");

    // Once clear, aged check hits stat-skip.
    assert!(peer.local_changes_at(&path, &d, aged).is_empty());
    assert_eq!(peer.stat_skip_hits, 1);

    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn seen_stat_synced_across_seed_merge_wal_append_and_remove() {
    let d_a = dir("stat-skip-lifecycle-a");
    let d_b = dir("stat-skip-lifecycle-b");

    // 1. seed() populates seen_stat for existing files.
    let f_seed = d_a.join("seeded.bin");
    std::fs::write(&f_seed, b"seeded").unwrap();
    let mut a = TreePeer::new();
    a.seed(&d_a);
    assert!(a.seen_stat.contains_key("seeded.bin"));
    let mtime_seed = std::fs::metadata(&f_seed).unwrap().modified().unwrap();
    assert!(a.local_changes_at(&f_seed, &d_a, mtime_seed + STAT_SKIP_MIN_AGE).is_empty());
    assert_eq!(a.stat_skip_hits, 1);

    // 2. write_merged() (remote LWW apply) populates seen_stat.
    let mut b = TreePeer::new();
    let put = a.syncer.local_lww("remote.bin", b"from-peer".to_vec(), 1000);
    b.apply_and_persist(put, &d_b);
    let f_remote = d_b.join("remote.bin");
    assert!(b.seen_stat.contains_key("remote.bin"));
    let mtime_remote = std::fs::metadata(&f_remote).unwrap().modified().unwrap();
    assert!(b.local_changes_at(&f_remote, &d_b, mtime_remote + STAT_SKIP_MIN_AGE).is_empty());
    assert_eq!(b.stat_skip_hits, 1);

    // 3. write_wal_file() and try_append_wal() keep seen_stat synchronized.
    let wal0 = a.syncer.local_wal("events.wal", &["{\"n\":0}"]).unwrap();
    b.apply_and_persist(wal0, &d_b);
    let f_wal = d_b.join("events.wal");
    assert!(b.seen_stat.contains_key("events.wal"));
    let mtime_wal0 = std::fs::metadata(&f_wal).unwrap().modified().unwrap();
    assert!(b.local_changes_at(&f_wal, &d_b, mtime_wal0 + STAT_SKIP_MIN_AGE).is_empty());
    assert_eq!(b.stat_skip_hits, 2);

    let wal1 = a.syncer.local_wal("events.wal", &["{\"n\":1}"]).unwrap();
    b.apply_and_persist(wal1, &d_b);
    let mtime_wal1 = std::fs::metadata(&f_wal).unwrap().modified().unwrap();
    assert_eq!(b.seen_stat.get("events.wal").map(|s| s.len), Some(std::fs::metadata(&f_wal).unwrap().len()));
    assert!(b.local_changes_at(&f_wal, &d_b, mtime_wal1 + STAT_SKIP_MIN_AGE).is_empty());
    assert_eq!(b.stat_skip_hits, 3);

    // 4. remove_merged() (remote Delete) clears seen_stat.
    let del = a.syncer.local_delete("remote.bin").expect("delete message");
    b.apply_and_persist(del, &d_b);
    assert!(!b.seen.contains_key("remote.bin"));
    assert!(!b.seen_stat.contains_key("remote.bin"));

    // 5. detect_missing() (local delete confirmed after two checks) clears seen_stat.
    std::fs::remove_file(&f_seed).unwrap();
    let _ = a.detect_missing(&d_a);
    let _ = a.detect_missing(&d_a);
    assert!(!a.seen.contains_key("seeded.bin"));
    assert!(!a.seen_stat.contains_key("seeded.bin"));

    let _ = std::fs::remove_dir_all(&d_a);
    let _ = std::fs::remove_dir_all(&d_b);
}
