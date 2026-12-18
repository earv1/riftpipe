use super::*;
use notify::event::{AccessKind, AccessMode as NAccessMode, CreateKind, ModifyKind, RemoveKind};
use notify::EventKind;

#[test]
fn is_change_filters_read_only_access() {
    assert!(!is_change(&EventKind::Access(AccessKind::Open(NAccessMode::Read))));
    assert!(!is_change(&EventKind::Access(AccessKind::Open(NAccessMode::Any))));
    assert!(!is_change(&EventKind::Access(AccessKind::Read)));
    assert!(!is_change(&EventKind::Access(AccessKind::Close(NAccessMode::Read))));
    assert!(!is_change(&EventKind::Access(AccessKind::Close(NAccessMode::Execute))));
    assert!(!is_change(&EventKind::Access(AccessKind::Close(NAccessMode::Any))));
    assert!(!is_change(&EventKind::Access(AccessKind::Any)));
    assert!(is_change(&EventKind::Access(AccessKind::Close(NAccessMode::Write))));
    assert!(is_change(&EventKind::Create(CreateKind::File)));
    assert!(is_change(&EventKind::Modify(ModifyKind::Any)));
    assert!(is_change(&EventKind::Remove(RemoveKind::File)));
    assert!(is_change(&EventKind::Any));
    assert!(is_change(&EventKind::Other));
}

/// An idle, already-synced board costs nothing between safety-net rescans.
/// At either size, only the full check stats every path. First-time journaling
/// of a local checkout is not part of the idle workload.
#[test]
fn idle_board_ticks_dont_scale_with_tickets() {
    for n in [10usize, 1000] {
        let d = ticket_board(&format!("idle-scale-{n}"), n);
        let mut p = TreePeer::new();
        let records = p.records_dir(&d);
        std::fs::create_dir_all(&records).unwrap();
        let mut committed = Syncer::new("idle-board-fixture");
        let mut files = Vec::new();
        scan_files(&d, &mut files);
        for file in files {
            let path = rel_of(&file, &d).unwrap();
            if is_text_path(&path) {
                let text = std::fs::read_to_string(file).unwrap();
                committed.local_text(&path, &text).unwrap();
                let record = committed.durable(&path).unwrap();
                std::fs::write(record_path(&records, &path), postcard::to_allocvec(&record).unwrap()).unwrap();
            }
        }
        p.seed(&d);
        assert_eq!(p.text.checkout_writes, 0, "the board starts with committed text");
        for _ in 0..30 {
            assert!(p.periodic(&d).is_empty());
        }
        assert_eq!((p.stat_checks(), p.scanned_files()), (0, 0), "{n} tickets, 30 idle ticks");
        assert!(p.detect_missing(&d).is_empty());
        assert_eq!(p.stat_checks(), 3 * n as u64, "the full check stats every file");
        std::fs::remove_dir_all(&d).ok();
    }
}

#[test]
fn recovery_native_first_import_has_bounded_writes_and_idle_ticks() {
    let n = 10;
    let d = ticket_board("raw-idle", n);
    let mut peer = TreePeer::new();
    assert!(!peer.records_dir(&d).exists());
    recovery::PRIVATE_WRITES.with(|count| count.set(0));
    peer.seed(&d);
    let writes = recovery::PRIVATE_WRITES.with(|count| count.get());
    // Five journal replaces, one canonical record and one checkout hold per text path;
    // one canonical record per row. The native rename witness counts separately, once per text path.
    assert!(writes <= 7 * 2 * n + n, "{writes} durable replaces for {} text files", 2 * n);
    assert_eq!(peer.text.checkout_writes, 2 * n);
    assert_eq!(peer.full_state().iter().filter(|msg| matches!(msg, SyncMsg::TextDelta { .. })).count(), 2 * n);
    let journal_loads = peer.text.journal_loads.get();
    peer.last_full = std::time::Instant::now();
    for _ in 0..30 {
        assert!(peer.retry_revokes(&d).is_empty());
        assert!(peer.periodic(&d).is_empty());
    }
    assert_eq!((peer.stat_checks(), peer.scanned_files()), (0, 0));
    assert_eq!(peer.text.journal_loads.get(), journal_loads);
    assert_eq!(recovery::PRIVATE_WRITES.with(|count| count.get()), writes);
    std::fs::remove_dir_all(d).unwrap();
}

#[test]
fn recovery_native_clean_startup_reuses_journal_and_idle_ticks_do_not_read_it() {
    let d = ticket_board("clean-startup", 10);
    let mut peer = TreePeer::new();
    peer.seed(&d);
    drop(peer);

    let mut restarted = TreePeer::new();
    restarted.seed(&d);
    let startup_reads = restarted.text.journal_loads.get();
    assert_eq!(restarted.text.checkout_writes, 0, "an unchanged restart must not project checkouts");
    for _ in 0..30 {
        assert!(restarted.retry_revokes(&d).is_empty());
        assert!(restarted.periodic(&d).is_empty());
    }
    assert_eq!(restarted.text.journal_loads.get(), startup_reads, "idle ticks must not load recovery state");
    assert_eq!(startup_reads, 1, "one checked journal read covers the locked startup scan");
    std::fs::remove_dir_all(d).unwrap();
}

#[test]
fn recovery_native_startup_reloads_journal_after_failed_plan() {
    for barrier in [Barrier::WriteIntent, Barrier::Planned] {
        let d = dir(&format!("failed-startup-plan-{barrier:?}"));
        std::fs::write(d.join("a.md"), "held text\n").unwrap();
        std::fs::write(d.join("b.md"), "independent text\n").unwrap();
        let mut peer = TreePeer::new();
        let mut journal = Some(peer.text_state(&d).unwrap());
        peer.text.faults.insert(("a.md".into(), barrier));

        peer.seed_text(&d, "a.md", &mut journal);
        assert!(journal.is_none(), "a failed plan invalidates the cache");
        peer.seed_text(&d, "b.md", &mut journal);
        let confirmed = journal.as_ref().expect("the independent checkout committed");
        assert_eq!(peer.text.journal_loads.get(), 2);
        assert_eq!(confirmed.text_intents().contains_key("a.md"), barrier == Barrier::Planned);
        let published = peer.full_state();
        assert!(text_origin(&published, "b.md").is_some());
        assert!(published.iter().all(|m| m.path() != Some("a.md")));
        std::fs::remove_dir_all(d).unwrap();
    }
}

/// A safety-net rescan is one burst of about the file count, then quiet again. The interval
/// passing is simulated by backdating `last_full`, not slept: on a loaded machine seeding the
/// 150 files alone can outlast a short real interval, so the clock starts after `seed`, not
/// during it.
#[test]
fn safety_net_rescan_runs_once_per_interval() {
    let d = ticket_board("safety-net", 50);
    let mut p = TreePeer::new();
    p.seed(&d);
    p.safety_scan = Duration::from_secs(SAFETY_SCAN_SECS);
    p.last_full = std::time::Instant::now(); // start the clock after setup, not during it
    assert!(p.periodic(&d).is_empty());
    assert_eq!(p.scanned_files(), 0);
    std::fs::write(d.join("tickets/tk_0/card.md"), "# missed by the watcher\n").unwrap();
    p.last_full = std::time::Instant::now().checked_sub(p.safety_scan).expect("two minutes of uptime");
    let found = p.periodic(&d);
    assert!(text_origin(&found, "tickets/tk_0/card.md").is_some(), "the rescan finds the edit");
    assert_eq!((p.scanned_files(), p.stat_checks()), (150, 150), "one read and one stat per file");
    assert!(p.periodic(&d).is_empty());
    assert_eq!((p.scanned_files(), p.stat_checks()), (150, 150), "not again until the next interval");
    std::fs::remove_dir_all(&d).ok();
}

/// A delete is found (on the second tick) by stat'ing only the paths the watcher named; a
/// removed directory covers the files that were under it.
#[test]
fn watched_delete_stats_only_the_named_paths() {
    let d = ticket_board("watched-delete", 100);
    let mut p = TreePeer::new();
    p.seed(&d);
    std::fs::remove_file(d.join("tickets/tk_7/card.md")).unwrap();
    std::fs::remove_dir_all(d.join("tickets/tk_8")).unwrap();
    assert!(p.watch_event(&d.join("tickets/tk_7/card.md"), &d).is_empty());
    assert!(p.watch_event(&d.join("tickets/tk_8"), &d).is_empty());
    assert!(p.periodic(&d).is_empty(), "the first miss only notes it");
    let mut deleted: Vec<String> = p
        .periodic(&d)
        .into_iter()
        .filter_map(|m| match m {
            SyncMsg::Delete { path, .. } => Some(path),
            _ => None,
        })
        .collect();
    deleted.sort();
    assert_eq!(
        deleted,
        ["tickets/tk_7/card.md", "tickets/tk_8/card.md", "tickets/tk_8/comments/1700000000000__a.md", "tickets/tk_8/row.toml"]
    );
    assert!(p.periodic(&d).is_empty());
    assert_eq!(p.stat_checks(), 4 + 4, "4 paths on each of the two checks, then none");
    assert_eq!(p.scanned_files(), 0);
    std::fs::remove_dir_all(&d).ok();
}

/// A directory moved (or created) into the tree is reported as the directory alone — its files
/// were never watched — so `watch_event` reads the files under it. The rename's old path
/// becomes a delete.
#[test]
fn watched_directory_rename_pushes_its_files_and_deletes_the_old_ones() {
    let d = ticket_board("watched-rename", 20);
    let mut p = TreePeer::new();
    p.seed(&d);
    std::fs::rename(d.join("tickets/tk_3"), d.join("tickets/tk_99")).unwrap();
    assert!(p.watch_event(&d.join("tickets/tk_3"), &d).is_empty());
    let pushed = p.watch_event(&d.join("tickets/tk_99"), &d);
    assert!(text_origin(&pushed, "tickets/tk_99/card.md").is_some());
    assert!(text_origin(&pushed, "tickets/tk_99/comments/1700000000000__a.md").is_some());
    assert_eq!(pushed.len(), 3, "card.md, the comment and row.toml");
    assert_eq!(p.scanned_files(), 3, "only the moved directory is read");
    assert!(p.periodic(&d).is_empty());
    let deletes = p.periodic(&d).into_iter().filter(|m| matches!(m, SyncMsg::Delete { .. })).count();
    assert_eq!(deletes, 3, "tk_3's three files");
    std::fs::remove_dir_all(&d).ok();
}

/// Lost events (an overflow, sent by `watch` as the watch root) force a full rescan that
/// finds the edit, create and delete the watcher never reported.
#[test]
fn lost_events_force_a_full_rescan_and_nothing_is_missed() {
    let d = dir("overflow");
    std::fs::write(d.join("edit.md"), "one\n").unwrap();
    std::fs::write(d.join("gone.md"), "bye\n").unwrap();
    let mut p = TreePeer::new();
    p.seed(&d);
    assert!(p.periodic(&d).is_empty());
    // No events for any of these: the queue overflowed.
    std::fs::write(d.join("edit.md"), "two\n").unwrap();
    std::fs::write(d.join("new.md"), "new\n").unwrap();
    std::fs::remove_file(d.join("gone.md")).unwrap();
    assert!(p.periodic(&d).is_empty(), "invisible without a rescan");
    assert!(p.watch_event(&d, &d).is_empty());
    let first = p.periodic(&d);
    assert!(text_origin(&first, "edit.md").is_some() && text_origin(&first, "new.md").is_some());
    let second = p.periodic(&d);
    assert!(
        second.iter().any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == "gone.md")),
        "the delete is confirmed on the next tick"
    );
    assert_eq!(p.scanned_files(), 2);
    std::fs::remove_dir_all(&d).ok();
}

#[tokio::test]
async fn watch_ignores_reads_but_sees_writes() {
    let d = dir("watch-reads");
    let f = d.join("a.txt");
    std::fs::write(&f, "one").unwrap();
    let (w, mut rx) = watch(&d);
    let _w = w.expect("watcher starts");
    // Drain startup/creation events.
    sleep(Duration::from_millis(300)).await;
    while rx.try_recv().is_ok() {}

    #[cfg(target_os = "linux")]
    {
        for _ in 0..20 {
            let _ = std::fs::read_to_string(&f).unwrap();
        }
        assert!(
            timeout(Duration::from_millis(500), rx.recv()).await.is_err(),
            "read-only access must not produce events"
        );
    }

    std::fs::write(&f, "two").unwrap();
    let got = timeout(Duration::from_secs(5), async {
        while let Some(p) = rx.recv().await {
            if p.file_name() == f.file_name() {
                return Some(p);
            }
        }
        None
    })
    .await;
    assert!(matches!(got, Ok(Some(_))), "write must produce an event");
}

/// riftpipe's own dot files (the auth snapshot and its `.tmp` + rename, the peer lock, the
/// durable records) don't even reach the loop; a real file still does.
#[tokio::test]
async fn watch_drops_dot_paths() {
    let d = dir("watch-dots");
    let (w, mut rx) = watch(&d);
    let _w = w.expect("watcher starts");
    sleep(Duration::from_millis(300)).await;
    while rx.try_recv().is_ok() {}

    crate::sync::control::write_state(&d, "{}").unwrap();
    crate::sync::control::write_state(&d, "{\"a\":1}").unwrap();
    let _lock = crate::sync::control::lock_peer(&d).unwrap();
    std::fs::create_dir_all(d.join(SYNC_DIR)).unwrap();
    std::fs::write(d.join(SYNC_DIR).join("x.rec"), "r").unwrap();
    std::fs::write(d.join("a.md"), "a\n").unwrap();
    let first = timeout(Duration::from_secs(5), rx.recv()).await.expect("an event").unwrap();
    assert_eq!(first, d.join("a.md"), "no dot path came first");
    sleep(Duration::from_millis(300)).await;
    while let Ok(p) = rx.try_recv() {
        assert_eq!(p, d.join("a.md"), "only a.md's events");
    }
    std::fs::remove_dir_all(&d).ok();
}
