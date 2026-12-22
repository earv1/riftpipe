use super::*;
use crate::net::mock_pair;

#[tokio::test]
async fn recovery_native_link_excludes_link_and_mesh_writers() {
    async fn run_closed(peer: &mut TreePeer, dir: &Path) -> Result<()> {
        let (local, remote) = mock_pair();
        let (mut sink, mut source) = local.into_halves();
        let (remote_sink, _remote_source) = remote.into_halves();
        drop(remote_sink);
        let (_tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        run(peer, &mut rx, false, &mut sink, &mut source, dir).await
    }
    let d = dir("link-writer-lock");
    let (first, remote) = mock_pair();
    let (mut sink, mut source) = first.into_halves();
    let (_remote_sink, mut remote_source) = remote.into_halves();
    let (_tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut first = TreePeer::new();
    let existing = run(&mut first, &mut rx, false, &mut sink, &mut source, &d);
    tokio::pin!(existing);
    tokio::select! {
        frame = remote_source.recv() => assert!(frame.unwrap().is_some()),
        result = &mut existing => panic!("first link exited: {result:?}"),
    }
    assert!(run_closed(&mut TreePeer::new(), &d).await.is_err(), "a second link must fail before seed");
    let mut mesh = restricted_peer(1);
    mesh.set_board(BoardBinding::legacy(BOARD));
    assert!(mesh.recover_auth(&d).is_err(), "mesh cannot overlap a link");
    let dm = dir("mesh-link-writer-lock");
    mesh.recover_auth(&dm).unwrap();
    assert!(run_closed(&mut TreePeer::new(), &dm).await.is_err(), "link cannot overlap mesh");
    for dir in [&d, &dm] { std::fs::remove_dir_all(dir).unwrap(); }
}

#[tokio::test]
async fn recovery_native_namespace_switch_requires_completion() {
    for (from, to) in [(Some(BOARD), None), (None, Some(BOARD)), (Some(BOARD), Some([42; 32]))] {
        let d = dir("pending-namespace-switch");
        let mut original = if from.is_some() { restricted_peer(1) } else { TreePeer::new() };
        if let Some(topic) = from { original.set_board(BoardBinding::legacy(topic)); }
        original.text.faults.insert(("card.md".into(), Barrier::Projected));
        assert!(save_text(&mut original, &d, "projected but not committed\n").is_empty());
        assert!(original.text_busy("card.md"));
        drop(original);

        let mut other = TreePeer::new();
        let result = if let Some(topic) = to {
            other.set_board(BoardBinding::legacy(topic));
            other.recover_auth(&d).map_err(Into::into)
        } else {
            let (link, remote) = mock_pair();
            let (mut sink, mut source) = link.into_halves();
            let (remote_sink, _remote_source) = remote.into_halves();
            drop(remote_sink);
            let (_tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            run(&mut other, &mut rx, false, &mut sink, &mut source, &d).await
        };
        let error = result.expect_err("cannot switch namespaces with projected recovery pending").to_string();
        assert!(error.contains("card.md") && error.contains("resume"), "{error}");
        assert!(!record_path(&other.records_dir(&d), "card.md").exists());
        drop(other);

        let mut original = if from.is_some() { restricted_peer(1) } else { TreePeer::new() };
        if let Some(topic) = from { original.set_board(BoardBinding::legacy(topic)); }
        original.recover_auth(&d).unwrap();
        original.seed(&d);
        assert!(!original.text_busy("card.md"));
        drop(original);
        let mut other = TreePeer::new();
        if let Some(topic) = to { other.set_board(BoardBinding::legacy(topic)); }
        other.recover_auth(&d).unwrap();
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[cfg(feature = "mesh")]
    {
        let d = dir("pending-fresh-host");
        let host = crate::sync::mesh::load_or_create_host(&d, false).unwrap();
        let mut original = TreePeer::new();
        original.set_board(BoardBinding::from_secret(&host.board));
        original.text.faults.insert(("card.md".into(), Barrier::Projected));
        assert!(save_text(&mut original, &d, "pending host checkout\n").is_empty());
        drop(original);
        let error = crate::sync::mesh::load_or_create_host(&d, true).expect_err("old host key is needed for recovery");
        assert!(error.to_string().contains("card.md"));
        assert_eq!(crate::sync::mesh::load_or_create_host(&d, false).unwrap().board, host.board);
        std::fs::remove_dir_all(d).unwrap();
    }
}

#[test]
fn recovery_native_unbound_text_takes_journal_lock() {
    let d = dir("unbound-journal-lock");
    let lock = recovery::lock(&d.join(SYNC_DIR)).unwrap();
    let mut peer = TreePeer::new();
    std::fs::write(d.join("card.md"), "blocked").unwrap();
    peer.seed(&d);
    assert!(peer.full_state().is_empty(), "seed must not pass an unbound journal lock");
    drop(lock);
    assert!(peer.periodic(&d).iter().any(|m| m.path() == Some("card.md")));
    std::fs::remove_dir_all(d).unwrap();
}

#[test]
fn recovery_native_revoke_keeps_publication_after_auth_refresh_failure() {
    let (mut founder, df, mut member, dm, _revokee, dc) = restricted_board("revoke-after-refresh");
    let removed = DeviceKey::from_seed(&[3u8; 32]).id();
    founder.revoke_stop = Some(RevokeStop::AfterRefresh);
    assert!(founder.revoke_device(removed, &df).is_empty());
    assert!(founder.auth_recovery_blocked());
    let id = founder.load_recovery(&df).unwrap().cuts()[&removed].revoke_id;
    let out = founder.retry_revokes(&df);
    assert!(out.iter().any(|m| matches!(m, MeshMsg::Trust(TrustEntry::Revoke { sig, .. }) if *blake3::hash(sig).as_bytes() == id)), "retry must publish the durable revoke");
    assert!(out.iter().any(|m| matches!(m, MeshMsg::Epoch(a) if a.seq == 2)), "retry must rotate the epoch");
    for msg in out { member.authorize_and_apply(msg, &dm); }
    assert!(member.auth.trust().is_revoked(&removed));
    assert_eq!(member.epoch_held(), Some(2));
    assert!(founder.retry_revokes(&df).is_empty());
    for dir in [&df, &dm, &dc] { std::fs::remove_dir_all(dir).unwrap(); }
}

#[test]
fn recovery_native_redo_checks_new_revoke_before_publication() {
    for restart in [false, true] {
        let (mut founder, df, _member, dm, mut revokee, dc) = restricted_board("old-intent-new-revoke");
        let removed = revokee.device_id().unwrap();
        for msg in save_text(&mut founder, &df, "hello world\n") { revokee.apply_and_persist(msg, &dc); }
        founder.text.faults.insert(("card.md".into(), Barrier::Ready));
        for msg in save_text(&mut revokee, &dc, "world\n") {
            founder.authorize_and_apply(revokee.sign_mesh(msg).unwrap(), &df);
        }
        assert!(founder.text_busy("card.md"));
        assert_eq!(std::fs::read_to_string(df.join("card.md")).unwrap(), "hello world\n");
        assert!(!founder.revoke_device(removed, &df).is_empty());
        assert!(founder.load_recovery(&df).unwrap().cuts()[&removed].cut.paths.is_empty(), "the blocked merge is not part of the cut");
        if restart {
            drop(founder);
            founder = restart_founder(&df);
        } else {
            founder.text.faults.insert(("card.md".into(), Barrier::WriteIntent));
            assert!(founder.retry_tick(&df, None).is_empty(), "failed follow-up must suppress the old candidate");
            assert!(founder.full_state().is_empty());
            founder.retry_tick(&df, None);
        }
        assert_eq!(assert_text_record(&df, &[]), "hello world\n", "old redo must not release newly revoked ops without undo");
        assert!(founder.load_recovery(&df).unwrap().cuts()[&removed].cut.paths.contains_key("card.md"));
        for dir in [&df, &dm, &dc] { std::fs::remove_dir_all(dir).unwrap(); }
    }
}

#[cfg(unix)]
#[test]
fn recovery_native_finished_redo_stays_held_on_same_board_restart() {
    let d = crash_after_redo_finish_before_cut_reconciliation();
    let path = "card.md";
    let alias = d.join("preview.bin");
    std::os::unix::fs::symlink(path, &alias).unwrap();
    let mut fresh = restricted_peer(1);
    fresh.set_board(BoardBinding::legacy(BOARD));
    fresh.restore_auth(&d);
    fresh.recover_auth(&d).unwrap();
    fresh.text_state(&d).unwrap();
    assert!(fresh.local_changes(&alias, &d).is_empty(), "startup must not treat the held projection as an LWW file");
    fresh.text.faults.insert((path.into(), Barrier::WriteIntent));
    fresh.seed(&d);
    assert!(fresh.full_state().is_empty(), "a new compensation could not be planned yet");
    assert_eq!(std::fs::read_to_string(d.join(path)).unwrap(), "world\n");
    fresh.retry_tick(&d, None);
    assert_eq!(assert_text_record(&d, &[]), "hello world\n");
    assert!(!fresh.full_state().is_empty());
    assert!(!fresh.text.blocks(path));
    std::fs::remove_dir_all(d).unwrap();
}

#[tokio::test]
async fn recovery_native_finished_redo_blocks_namespace_switch() {
    let d = crash_after_redo_finish_before_cut_reconciliation();
    let (link, remote) = mock_pair();
    let (mut sink, mut source) = link.into_halves();
    let (remote_sink, _remote_source) = remote.into_halves();
    drop(remote_sink);
    let (_tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut link_peer = TreePeer::new();
    let error = run(&mut link_peer, &mut rx, false, &mut sink, &mut source, &d).await
        .expect_err("the original board's cut reconciliation is pending");
    assert!(error.to_string().contains("card.md"));
    assert!(!record_path(&link_peer.records_dir(&d), "card.md").exists());
    drop(link_peer);
    let fresh = restart_founder(&d);
    assert_eq!(assert_text_record(&d, &[]), "hello world\n");
    drop(fresh);
    TreePeer::new().lock_recovery_namespace(&d).unwrap();
    std::fs::remove_dir_all(d).unwrap();
}

#[test]
fn recovery_native_case_alias_cannot_publish_projected_candidate() {
    let d = dir("case-alias-gate");
    let mut peer = TreePeer::new();
    let original = d.join("Card.md");
    std::fs::write(&original, "unpublished\n").unwrap();
    peer.text.faults.insert(("Card.md".into(), Barrier::Projected));
    assert!(peer.local_changes(&original, &d).is_empty());
    assert!(peer.text_busy("Card.md"));
    let alias = "card.md";
    let file = d.join(alias);
    if file.exists() {
        // This spelling resolves to the same directory entry on this disk.
        assert!(peer.local_changes(&file, &d).is_empty());
        assert!(!record_path(&peer.records_dir(&d), alias).exists());
        assert!(peer.publishable(lww(alias, b"unpublished\n")).is_none());
        peer.text.faults.insert(("Card.md".into(), Barrier::Finish));
        assert!(peer.apply_and_persist(lww("card.MD", b"replace"), &d).is_empty());
    } else {
        // Here the user can make a separate directory entry with that spelling.
        std::fs::hard_link(&original, &file).unwrap();
        assert!(!peer.local_changes(&file, &d).is_empty());
    }
    assert_eq!(std::fs::read_to_string(&original).unwrap(), "unpublished\n");

    let nfc = "notes/café.md";
    let nfd = "notes/cafe\u{0301}.md";
    std::fs::create_dir(d.join("notes")).unwrap();
    std::fs::write(d.join(nfc), "held NFC\n").unwrap();
    peer.text.faults.insert((nfc.into(), Barrier::Projected));
    assert!(peer.local_changes(&d.join(nfc), &d).is_empty());
    assert!(peer.text_busy(nfc));
    if d.join(nfd).exists() {
        assert!(peer.local_changes(&d.join(nfd), &d).is_empty());
        assert!(!record_path(&peer.records_dir(&d), nfd).exists());
        assert!(peer.publishable(lww(nfd, b"held NFC\n")).is_none());
    } else {
        // Model two lookups of the same inode on a normalization-sensitive disk.
        assert!(recovery::same_entry_alias(&d, nfd, nfc, || true));
        std::fs::hard_link(d.join(nfc), d.join(nfd)).unwrap();
        assert!(!recovery::checkout_alias(&d, nfd, nfc), "two directory entries are independent");
    }
    std::fs::remove_dir_all(d).unwrap();
}

#[cfg(unix)]
#[test]
fn recovery_native_lww_alias_cannot_publish_held_text() {
    let d = dir("held-text-lww-alias");
    let mut peer = TreePeer::new();
    let direct = d.join("preview.bin");
    std::os::unix::fs::symlink("content/Card.md", &direct).unwrap();
    let linked_dir = d.join("mirror");
    std::os::unix::fs::symlink("content", &linked_dir).unwrap();
    std::fs::create_dir(d.join("content")).unwrap();
    let card = d.join("content/Card.md");
    std::fs::write(&card, "held bytes\n").unwrap();
    peer.text.faults.insert(("content/Card.md".into(), Barrier::Projected));
    assert!(peer.local_changes(&card, &d).is_empty());
    assert!(peer.text_busy("content/Card.md"));
    assert!(peer.local_changes(&direct, &d).is_empty(), "an LWW alias must not read held checkout bytes");
    assert!(peer.local_changes(&linked_dir.join("Card.md"), &d).is_empty());
    assert!(!record_path(&peer.records_dir(&d), "preview.bin").exists());
    assert!(peer.publishable(lww("preview.bin", b"held bytes\n")).is_none(), "an already-collected frame must also be gated");
    let independent = d.join("independent.bin");
    std::fs::write(&independent, b"independent").unwrap();
    let safe_link = d.join("unrelated.bin");
    std::os::unix::fs::symlink("independent.bin", &safe_link).unwrap();
    assert_eq!(peer.local_changes(&safe_link, &d)[0].path(), Some("unrelated.bin"));
    peer.text.faults.insert(("content/Card.md".into(), Barrier::Finish));
    assert!(peer.apply_and_persist(lww("preview.bin", b"replacement"), &d).is_empty());
    assert_eq!(std::fs::read(&card).unwrap(), b"held bytes\n");
    std::fs::remove_dir_all(d).unwrap();
}

#[cfg(unix)]
#[test]
fn recovery_native_symlink_to_own_stage_cannot_publish_candidate() {
    let d = dir("held-stage-symlink");
    let mut peer = TreePeer::new();
    let mut remote = Syncer::new("remote");
    peer.text.faults.insert(("card.md".into(), Barrier::Project));
    peer.apply_and_persist(remote.local_text("card.md", "unpublished\n").unwrap(), &d);
    let stage = std::fs::read_dir(&d).unwrap().map(|entry| entry.unwrap())
        .find(|entry| entry.file_name().to_string_lossy().starts_with(".riftpipe-projection-"))
        .expect("stalled Ready stage").file_name();
    let alias = d.join("preview.bin");
    std::os::unix::fs::symlink(stage, &alias).unwrap();
    assert!(peer.local_changes(&alias, &d).is_empty());
    assert!(peer.publishable(lww("preview.bin", b"unpublished\n")).is_none());
    std::fs::remove_dir_all(d).unwrap();
}

#[tokio::test]
async fn recovery_native_raw_link_gates_collected_batch() {
    let d = dir("link-gates-batch");
    let mut peer = TreePeer::new();
    let mut collected = save_text(&mut peer, &d, "committed\n");
    assert!(!collected.is_empty());
    collected.push(lww("other.bin", b"independent"));
    let records = d.join(SYNC_DIR).join(recovery::RECOVERY_FILE);
    std::fs::write(&records, b"corrupt").unwrap();
    assert!(peer.text_state(&d).is_err());
    let (local, remote) = mock_pair();
    let (mut sink, _source) = local.into_halves();
    let (_sink, mut source) = remote.into_halves();
    send_all(&mut peer, collected, &mut sink).await.unwrap();
    drop(sink);
    let first: SyncMsg = postcard::from_bytes(&source.recv().await.unwrap().unwrap()).unwrap();
    assert_eq!(first.path(), Some("other.bin"), "late gate suppresses collected text");
    assert!(source.recv().await.unwrap().is_none());
    std::fs::remove_dir_all(d).unwrap();
}

#[test]
fn recovery_native_detached_text_retains_resync_budget() {
    let d = dir("detached-resync-budget");
    let mut peer = TreePeer::new();
    let mut remote = riftpipe_core::file_types::text::EgWalkerText::new("remote");
    remote.edit_to("one\n");
    let ancestor = remote.version();
    remote.edit_to("one\ntwo\n");
    let mut requests = 0;
    for _ in 0..32 {
        let msg = SyncMsg::TextDelta {
            path: "card.md".into(), ops: remote.encode_delta(&ancestor), vv: remote.version_vector(), origin: remote.origin(),
        };
        requests += peer.apply_and_persist(msg, &d).iter().filter(|m| matches!(m, SyncMsg::Resync { .. })).count();
    }
    assert_eq!(requests, 3, "detached decoding must share the bounded retry budget");
    assert!(peer.parked_reported.contains("card.md"));
    let good = SyncMsg::TextDelta { path: "card.md".into(), ops: remote.encode_full(), vv: remote.version_vector(), origin: remote.origin() };
    peer.apply_and_persist(good, &d);
    assert_eq!(std::fs::read_to_string(d.join("card.md")).unwrap(), "one\ntwo\n");
    assert!(!peer.parked_reported.contains("card.md"));
    std::fs::remove_dir_all(d).unwrap();
}

#[test]
fn recovery_native_empty_checkout_beside_tomb_is_not_untracked() {
    let d = dir("empty-checkout-tracked-tomb");
    let mut peer = TreePeer::new();
    save_text(&mut peer, &d, "deleted\n");
    std::fs::remove_file(d.join("card.md")).unwrap();
    assert!(peer.detect_missing(&d).is_empty());
    assert!(matches!(&peer.detect_missing(&d)[..], [SyncMsg::Delete { .. }]));
    let card = d.join("card.md");
    std::fs::write(&card, "").unwrap();
    assert!(peer.local_changes(&card, &d).is_empty());
    assert!(peer.text.blocks("card.md"), "an empty save over a tomb is unproven");
    assert!(peer.syncer.is_tombstoned("card.md"));
    assert_eq!(std::fs::read(&card).unwrap(), b"", "rejection must not touch the user's file");
    std::fs::remove_dir_all(d).unwrap();
}
