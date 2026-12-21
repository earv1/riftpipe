use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::sync::layout::ContentTarget;

use super::*;

fn leftover_temp_names(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(d: &Path, out: &mut Vec<String>) {
        let Ok(entries) = std::fs::read_dir(d) else { return };
        for entry in entries.flatten() {
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_riftpipe_temp_name(&name) {
                out.push(name.clone());
            }
            if p.is_dir() && name != SYNC_DIR {
                walk(&p, out);
            }
        }
    }
    walk(dir, &mut out);
    out
}

#[test]
fn atomic_write_never_exposes_partial_reads_across_file_types() {
    let root = dir("atomic-partial-reads");
    let cases = ["card.md", "row.toml", "img.png", "log.wal", "blob.bin"];
    let payload_a = vec![0xAAu8; 64 * 1024];
    let payload_b = vec![0xBBu8; 64 * 1024];

    for name in cases {
        let path = root.join(name);
        atomic_write(&path, &payload_a).unwrap();

        let done = Arc::new(AtomicBool::new(false));
        let done_reader = Arc::clone(&done);
        let reader_path = path.clone();
        let expected_a = payload_a.clone();
        let expected_b = payload_b.clone();

        let reader = std::thread::spawn(move || {
            let mut reads = 0usize;
            while !done_reader.load(Ordering::Acquire) || reads < 100 {
                if let Ok(bytes) = std::fs::read(&reader_path) {
                    assert!(
                        bytes == expected_a || bytes == expected_b,
                        "partial or mixed read on {reader_path:?}: len={}, first={:?}",
                        bytes.len(),
                        bytes.first()
                    );
                    reads += 1;
                }
                if done_reader.load(Ordering::Acquire) && reads >= 100 {
                    break;
                }
            }
            reads
        });

        for i in 0..100 {
            let payload = if i % 2 == 0 { &payload_b } else { &payload_a };
            atomic_write(&path, payload).unwrap();
        }
        done.store(true, Ordering::Release);
        let reads = reader.join().unwrap();
        assert!(reads >= 100, "reader should observe at least 100 reads for {name}");
    }

    assert!(leftover_temp_names(&root).is_empty(), "zero temp files should remain");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn atomic_temp_writer_drop_leaves_target_intact_and_cleans_up() {
    let root = dir("atomic-drop-cleanup");
    let target = root.join("card.md");
    atomic_write(&target, b"original-content").unwrap();

    {
        let mut writer = AtomicTempWriter::create(&target).unwrap();
        assert!(writer.temp_path().exists());
        assert!(is_riftpipe_temp_path(writer.temp_path()));
        writer.write_all(b"corrupt-partial").unwrap();
        // Drop without calling commit()
    }

    assert_eq!(std::fs::read(&target).unwrap(), b"original-content");
    assert!(
        leftover_temp_names(&root).is_empty(),
        "dropped AtomicTempWriter must clean up its temp file"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn atomic_temp_writer_out_of_order_chunks_commits_atomically() {
    let root = dir("atomic-out-of-order");
    let target = root.join("nested/blob.bin");
    let chunk0 = b"chunk-0-AAAA";
    let chunk1 = b"chunk-1-BBBB";
    let chunk2 = b"chunk-2-CCCC";
    let total_len = (chunk0.len() + chunk1.len() + chunk2.len()) as u64;

    let mut writer = AtomicTempWriter::create(&target).unwrap();
    writer.set_len(total_len).unwrap();
    writer.write_at((chunk0.len() + chunk1.len()) as u64, chunk2).unwrap();
    writer.write_at(0, chunk0).unwrap();
    writer.write_at(chunk0.len() as u64, chunk1).unwrap();

    assert!(!target.exists(), "target must not appear before commit()");
    writer.commit().unwrap();

    let mut expected = Vec::new();
    expected.extend_from_slice(chunk0);
    expected.extend_from_slice(chunk1);
    expected.extend_from_slice(chunk2);
    assert_eq!(std::fs::read(&target).unwrap(), expected);
    assert!(leftover_temp_names(&root).is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn stale_temp_files_ignored_by_scan_layout_and_watcher() {
    let root = dir("atomic-stale-ignored");
    let card = root.join("card.md");
    std::fs::write(&card, "# hello\n").unwrap();
    std::fs::write(root.join(".card.md.riftpipe-tmp.99999.1"), "stale-new").unwrap();
    std::fs::write(root.join(".card.md.riftpipe-tmp"), "stale-legacy").unwrap();

    // 1. scan_files returns only card.md
    let mut scanned = Vec::new();
    scan_files(&root, &mut scanned);
    assert_eq!(scanned, vec![card.clone()]);

    // 2. ContentTarget::allows_rel rejects temp paths for both Dir and File
    let dir_target = ContentTarget::Dir(root.clone());
    let file_target = ContentTarget::File(card.clone());
    for temp_rel in [
        ".card.md.riftpipe-tmp.99999.1",
        ".card.md.riftpipe-tmp",
        "sub/.x.riftpipe-tmp.1.0",
    ] {
        assert!(!dir_target.allows_rel(temp_rel), "Dir target must reject {temp_rel}");
        assert!(!file_target.allows_rel(temp_rel), "File target must reject {temp_rel}");
    }
    assert!(dir_target.allows_rel("card.md"));
    assert!(file_target.allows_rel("card.md"));

    // 3. watch_target emits zero events referencing any .riftpipe-tmp path on uncommitted write
    let (_watcher, mut rx) = watch_target(&dir_target);
    sleep(Duration::from_millis(100)).await;
    while rx.try_recv().is_ok() {}

    {
        let mut writer = AtomicTempWriter::create(&root.join("draft.bin")).unwrap();
        writer.write_all(b"transient-bytes").unwrap();
    }

    let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
    while let Ok(Some(ev_path)) = timeout(
        deadline.saturating_duration_since(tokio::time::Instant::now()),
        rx.recv(),
    )
    .await
    {
        assert!(
            !is_riftpipe_temp_path(&ev_path),
            "watcher must never emit temp path: {ev_path:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn tree_peer_apply_uses_atomic_write_no_leftover_temps() {
    let dir_a = dir("atomic-apply-a");
    let dir_b = dir("atomic-apply-b");
    let mut peer_a = TreePeer::new();
    let mut peer_b = TreePeer::new();

    std::fs::create_dir_all(dir_a.join("tickets/t1")).unwrap();
    std::fs::write(dir_a.join("blob.bin"), b"\x00\x01\x02binary-lww").unwrap();
    std::fs::write(dir_a.join("note.md"), "# hello atomic\n").unwrap();
    std::fs::write(dir_a.join("tickets/t1/row.toml"), "column = \"Todo\"\nposition = 1\n").unwrap();
    std::fs::write(dir_a.join("events.wal"), "alpha\nbeta\n").unwrap();

    let mut msgs = Vec::new();
    for rel in ["blob.bin", "note.md", "tickets/t1/row.toml", "events.wal"] {
        msgs.extend(peer_a.local_changes(&dir_a.join(rel), &dir_a));
    }
    assert!(msgs.iter().any(|m| matches!(m, SyncMsg::Lww { .. })));
    assert!(msgs.iter().any(|m| matches!(m, SyncMsg::TextDelta { .. })));
    assert!(msgs.iter().any(|m| matches!(m, SyncMsg::Record { .. })));
    assert!(msgs.iter().any(|m| matches!(m, SyncMsg::WalFrames { .. })));

    for msg in msgs {
        peer_b.apply_and_persist(msg, &dir_b);
    }

    assert_eq!(std::fs::read(dir_b.join("blob.bin")).unwrap(), b"\x00\x01\x02binary-lww");
    assert_eq!(std::fs::read_to_string(dir_b.join("note.md")).unwrap(), "# hello atomic\n");
    assert_eq!(
        std::fs::read_to_string(dir_b.join("tickets/t1/row.toml")).unwrap(),
        std::fs::read_to_string(dir_a.join("tickets/t1/row.toml")).unwrap()
    );
    assert_eq!(
        std::fs::read_to_string(dir_b.join("events.wal")).unwrap(),
        std::fs::read_to_string(dir_a.join("events.wal")).unwrap()
    );
    assert!(leftover_temp_names(&dir_a).is_empty());
    assert!(leftover_temp_names(&dir_b).is_empty());

    #[cfg(feature = "server")]
    {
        let dir_c = dir("atomic-apply-bundle");
        let snap = peer_b.export_bundle_state();
        let board = riftpipe_core::security::crypto::BoardSecret::generate_bound([0x42; 32]);
        let bundle = crate::server::bundle::BoardBundleV1 {
            format: crate::server::bundle::FORMAT_V1,
            topic: board.topic(),
            bundle_gen: 1,
            board,
            claimed: snap.claimed,
            auth_caught_up: snap.auth_caught_up,
            inbox_overflow: snap.inbox_overflow,
            durable_paths: snap.durable_paths,
            files: snap.files,
            trust: snap.trust,
            epochs: snap.epochs,
            pending_requests: snap.pending_requests,
            peers: Vec::new(),
        };
        let mut peer_c = TreePeer::new();
        peer_c.restore_bundle_state(&bundle);
        peer_c.materialize_bundle_dir(&dir_c).unwrap();
        assert_eq!(std::fs::read(dir_c.join("blob.bin")).unwrap(), b"\x00\x01\x02binary-lww");
        assert_eq!(std::fs::read_to_string(dir_c.join("note.md")).unwrap(), "# hello atomic\n");
        assert!(leftover_temp_names(&dir_c).is_empty());
        let _ = std::fs::remove_dir_all(&dir_c);
    }

    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
}
