use std::fs::OpenOptions;
use std::io::Write;

use super::*;

fn dup_msg(msg: &SyncMsg) -> SyncMsg {
    let bytes = postcard::to_allocvec(msg).unwrap();
    postcard::from_bytes(&bytes).unwrap()
}

#[test]
fn wal_append_in_place_preserves_inode_and_matches_blake3() {
    let dir_a = dir("wal-append-a");
    let dir_b = dir("wal-append-b");
    let dir_sink = dir("wal-append-sink");
    let mut a = TreePeer::new();
    let mut b = TreePeer::new();
    let mut sink = TreePeer::new();
    sink.set_sync_mode(SyncMode::sink());

    // Initial write (seq 0) -> Change::Write (atomic tmp+rename creates file).
    let f0 = a.syncer.local_wal("log.wal", &["{\"n\":0}"]).unwrap();
    b.apply_and_persist(dup_msg(&f0), &dir_b);
    sink.apply_and_persist(f0, &dir_sink);

    let path_b = dir_b.join("log.wal");
    let path_sink = dir_sink.join("log.wal");
    #[cfg(unix)]
    let ino_b0 = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&path_b).unwrap());
    #[cfg(unix)]
    let ino_sink0 = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&path_sink).unwrap());

    // Monotonic tail appends (seq 1, seq 2) -> Change::WalAppend -> append in-place.
    let f1 = a.syncer.local_wal("log.wal", &["{\"n\":1}"]).unwrap();
    let f2 = a.syncer.local_wal("log.wal", &["{\"n\":2}"]).unwrap();
    b.apply_and_persist(dup_msg(&f1), &dir_b);
    b.apply_and_persist(dup_msg(&f2), &dir_b);
    sink.apply_and_persist(f1, &dir_sink);
    sink.apply_and_persist(f2, &dir_sink);

    #[cfg(unix)]
    {
        let ino_b2 = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&path_b).unwrap());
        let ino_sink2 = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&path_sink).unwrap());
        assert_eq!(ino_b0, ino_b2, "in-place append must preserve inode");
        assert_eq!(ino_sink0, ino_sink2, "sink in-place append must preserve inode");
    }

    let disk_b = std::fs::read(&path_b).unwrap();
    let canonical_b = b.syncer.wal_canonical_bytes("log.wal").unwrap();
    assert_eq!(disk_b, canonical_b);
    assert_eq!(b.seen.get("log.wal"), Some(&*blake3::hash(&disk_b).as_bytes()));

    let disk_sink = std::fs::read(&path_sink).unwrap();
    let canonical_sink = sink.syncer.wal_canonical_bytes("log.wal").unwrap();
    assert_eq!(disk_sink, canonical_sink);
    assert_eq!(sink.seen.get("log.wal"), Some(&*blake3::hash(&disk_sink).as_bytes()));

    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
    let _ = std::fs::remove_dir_all(&dir_sink);
}

#[test]
fn wal_append_falls_back_when_local_writer_appended() {
    let dir_b = dir("wal-append-local-writer");
    let mut a = TreePeer::new();
    let mut b = TreePeer::new();

    let f0 = a.syncer.local_wal("log.wal", &["{\"from\":\"a\",\"n\":0}"]).unwrap();
    b.apply_and_persist(f0, &dir_b);

    // External local writer appends a raw line directly to disk.
    let path_b = dir_b.join("log.wal");
    {
        let mut f = OpenOptions::new().append(true).open(&path_b).unwrap();
        writeln!(f, "{{\"from\":\"local\",\"n\":99}}").unwrap();
        f.flush().unwrap();
    }

    // Remote seq 1 arrives as WalAppend -> must detect len/mtime mismatch, fall back,
    // preserve BOTH the local line and remote seq 1, and emit a reply with the framed local line.
    let f1 = a.syncer.local_wal("log.wal", &["{\"from\":\"a\",\"n\":1}"]).unwrap();
    let replies = b.apply_and_persist(f1, &dir_b);
    assert!(!replies.is_empty(), "fallback merge should emit reply for newly framed local line");

    let text = std::fs::read_to_string(&path_b).unwrap();
    assert!(text.contains("\"from\":\"a\",\"n\":0"));
    assert!(text.contains("\"from\":\"local\",\"n\":99"));
    assert!(text.contains("\"from\":\"a\",\"n\":1"));
    assert_eq!(text.as_bytes(), b.syncer.wal_canonical_bytes("log.wal").unwrap().as_slice());

    // Deliver b's newly framed local line to a so a's next append causally follows b's tail.
    for r in replies {
        a.syncer.receive(r);
    }

    // Subsequent remote seq 2 should succeed in-place again (same inode as after fallback).
    #[cfg(unix)]
    let ino_after_fallback = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&path_b).unwrap());
    let f2 = a.syncer.local_wal("log.wal", &["{\"from\":\"a\",\"n\":2}"]).unwrap();
    b.apply_and_persist(f2, &dir_b);
    #[cfg(unix)]
    {
        let ino_after_f2 = std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(&path_b).unwrap());
        assert_eq!(ino_after_fallback, ino_after_f2, "subsequent append should resume in-place");
    }
    let disk = std::fs::read(&path_b).unwrap();
    assert_eq!(disk, b.syncer.wal_canonical_bytes("log.wal").unwrap());
    assert_eq!(b.seen.get("log.wal"), Some(&*blake3::hash(&disk).as_bytes()));

    let _ = std::fs::remove_dir_all(&dir_b);
}

#[test]
fn wal_append_falls_back_on_missing_or_unterminated_file() {
    let dir_b = dir("wal-append-missing-unterminated");
    let mut a = TreePeer::new();
    let mut b = TreePeer::new();
    b.set_sync_mode(SyncMode::sink());

    let f0 = a.syncer.local_wal("log.wal", &["{\"n\":0}"]).unwrap();
    b.apply_and_persist(f0, &dir_b);

    let path_b = dir_b.join("log.wal");

    // Case 1: file deleted out from under TreePeer.
    std::fs::remove_file(&path_b).unwrap();
    let f1 = a.syncer.local_wal("log.wal", &["{\"n\":1}"]).unwrap();
    b.apply_and_persist(f1, &dir_b);
    let disk1 = std::fs::read(&path_b).unwrap();
    assert_eq!(disk1, b.syncer.wal_canonical_bytes("log.wal").unwrap());

    // Case 2: trailing newline truncated (unterminated line) — in-place append must refuse
    // to concatenate onto a non-newline tail and fall back to atomic full rewrite.
    let mut truncated = disk1.clone();
    assert_eq!(truncated.pop(), Some(b'\n'));
    std::fs::write(&path_b, &truncated).unwrap();
    let f2 = a.syncer.local_wal("log.wal", &["{\"n\":2}"]).unwrap();
    b.apply_and_persist(f2, &dir_b);
    let disk2 = std::fs::read(&path_b).unwrap();
    assert_eq!(disk2, b.syncer.wal_canonical_bytes("log.wal").unwrap());
    assert_eq!(b.seen.get("log.wal"), Some(&*blake3::hash(&disk2).as_bytes()));

    let _ = std::fs::remove_dir_all(&dir_b);
}

#[test]
fn duplicate_wal_frames_does_not_rewrite_disk() {
    let dir_b = dir("wal-append-dup");
    let mut a = TreePeer::new();
    let mut b = TreePeer::new();

    let f0 = a.syncer.local_wal("log.wal", &["{\"n\":0}"]).unwrap();
    b.apply_and_persist(dup_msg(&f0), &dir_b);

    let path_b = dir_b.join("log.wal");
    let meta0 = std::fs::metadata(&path_b).unwrap();
    #[cfg(unix)]
    let ino0 = std::os::unix::fs::MetadataExt::ino(&meta0);
    let mtime0 = meta0.modified().unwrap();

    // Re-deliver duplicate frame: remote_wal returns NoOp -> zero disk I/O.
    b.apply_and_persist(f0, &dir_b);

    let meta1 = std::fs::metadata(&path_b).unwrap();
    #[cfg(unix)]
    assert_eq!(ino0, std::os::unix::fs::MetadataExt::ino(&meta1));
    assert_eq!(mtime0, meta1.modified().unwrap());

    let _ = std::fs::remove_dir_all(&dir_b);
}
