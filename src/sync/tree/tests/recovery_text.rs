use super::*;

#[test]
fn a_revoked_devices_late_text_is_compensated_by_the_revoker() {
    let (mut founder, df, mut member, dm, _revokee, dc, removed) = held_text_board("prov", "hello evil world\n");
    hello_round(&mut founder, &df, &mut member, &dm);
    assert_eq!(assert_text_record(&df, &[]), "hello world\n");
    assert_eq!(std::fs::read_to_string(dm.join("card.md")).unwrap(), "hello world\n");
    let state = founder.load_recovery(&df).unwrap();
    assert!(state.text_intents().is_empty(), "landed compensation leaves no pending entry");
    assert_eq!(state.cuts()[&removed].cut.paths.len(), 1);
    drop(founder);
    let fresh = restart_founder(&df);
    assert_eq!(fresh.load_recovery(&df).unwrap().cuts(), state.cuts(), "the cut survives restart");
    for d in [&df, &dm, &dc] { std::fs::remove_dir_all(d).unwrap(); }
}

#[test]
fn recovery_native_retry_keeps_saved_edit() {
    let (mut founder, df, mut member, dm, _revokee, dc, _) = held_text_board("retry-saved", "world\n");
    let mut ordinary = Syncer::new("ordinary");
    for msg in founder.full_state() { ordinary.receive(msg); }
    founder.text.faults.insert(("card.md".into(), Barrier::Project));
    founder.apply_and_persist(ordinary.local_text("card.md", "hello world\nteammate\n").unwrap(), &df);
    assert!(founder.text_busy("card.md"), "the ordinary failed projection is reserved");
    assert!(!founder.failed_writes.contains("card.md"), "no ordinary byte retry can compete");
    // A late delta arriving while the path is reserved is deferred, not consumed and cached.
    founder.text.faults.insert(("card.md".into(), Barrier::Project));
    hello_round(&mut founder, &df, &mut member, &dm);
    assert!(founder.text.deferred.contains("card.md"));
    std::fs::write(df.join("card.md"), "hello world\nmy work\n").unwrap();
    let replies = founder.retry_tick(&df, None);
    assert!(replies.iter().any(|m| matches!(m, SyncMsg::Resync { path } if path == "card.md")));
    for msg in replies { member.apply_and_persist(msg, &dm); }
    founder.text.faults.insert(("card.md".into(), Barrier::WriteIntent));
    hello_round(&mut founder, &df, &mut member, &dm);
    assert!(founder.text.drafts.contains_key("card.md"));
    let undo = founder.text.drafts["card.md"].undo().to_vec();
    assert!(!undo.is_empty());
    founder.retry_tick(&df, None);
    let text = assert_text_record(&df, &undo);
    for part in ["hello world\n", "my work\n", "teammate\n"] { assert!(text.contains(part), "lost {part:?}: {text:?}"); }
    drop(founder);
    let fresh = restart_founder(&df);
    assert!(fresh.load_recovery(&df).unwrap().text_intents().is_empty());
    assert_eq!(assert_text_record(&df, &undo), text);
    for d in [&df, &dm, &dc] { std::fs::remove_dir_all(d).unwrap(); }
}

#[test]
fn recovery_native_crash_matrix() {
    for barrier in [Barrier::Planned, Barrier::Staged, Barrier::Record, Barrier::Ready, Barrier::Projected,
        Barrier::Visible, Barrier::Finished]
    {
        let tag = format!("text-crash-{barrier:?}");
        let (mut founder, df, mut member, dm, mut revokee, dc, removed) = held_text_board(&tag, "world\n");
        save_text(&mut member, &dm, "world\nteammate\n");
        let before = disk_text_record(&df);
        founder.text.faults.insert(("card.md".into(), Barrier::Planned));
        hello_round(&mut founder, &df, &mut member, &dm);
        let planned = founder.load_recovery(&df).unwrap().text_intents()["card.md"].clone();
        assert!(!planned.undo().is_empty());
        if barrier != Barrier::Planned {
            founder.text.faults.insert(("card.md".into(), barrier));
            assert!(founder.retry_tick(&df, None).is_empty(), "stop must emit nothing: {barrier:?}");
        }
        let card = df.join("card.md");
        let user_base = std::fs::read_to_string(&card).unwrap();
        if matches!(barrier, Barrier::Planned | Barrier::Staged | Barrier::Record | Barrier::Ready) {
            assert_eq!(user_base, "hello world\n", "record first, file second");
        } else {
            assert!(user_base.contains("teammate"));
        }
        if barrier != Barrier::Finished {
            let mid = founder.load_recovery(&df).unwrap();
            assert_eq!(mid.text_intents()["card.md"].undo(), planned.undo());
            assert!(mid.cuts()[&removed].cut.paths.is_empty(), "the cut is not ahead of the file");
        }
        assert!(founder.full_state().iter().all(|m| m.path() != Some("card.md")));
        assert!(matches!(founder.hello(), SyncMsg::Hello { versions, .. } if versions.is_empty()));
        if matches!(barrier, Barrier::Planned | Barrier::Staged) { assert_eq!(disk_text_record(&df), before); }
        std::fs::write(&card, format!("{user_base}first save\n")).unwrap();
        drop(founder);

        let mut fresh = restart_founder(&df);
        let text = assert_text_record(&df, planned.undo());
        assert!(text.contains("first save\n") && text.contains("teammate\n"), "{barrier:?}: {text:?}");
        for msg in save_text(&mut fresh, &df, &format!("{text}second save\n")) {
            member.apply_and_persist(msg, &dm);
        }
        for msg in save_text(&mut revokee, &dc, "world\nmore late\n") { member.apply_and_persist(msg, &dm); }
        hello_round(&mut fresh, &df, &mut member, &dm);
        let text = assert_text_record(&df, planned.undo());
        for part in ["teammate\n", "first save\n", "second save\n"] { assert!(text.contains(part), "{barrier:?}: {text:?}"); }
        assert_eq!(text.matches("hello ").count(), 1, "a restored span is not authored twice");
        assert!(!text.contains("more late"));
        assert!(fresh.load_recovery(&df).unwrap().text_intents().is_empty());
        for d in [&df, &dm, &dc] { std::fs::remove_dir_all(d).unwrap(); }
    }
}

#[test]
fn recovery_native_record_error_is_scoped_and_missing_redoes_the_plan() {
    let (mut founder, df, mut member, dm, _revokee, dc, _) = held_text_board("record-error", "world\n");
    save_text(&mut member, &dm, "world\nteammate\n");
    let record = record_path(&founder_records(&df), "card.md");
    founder.text.faults.insert(("card.md".into(), Barrier::WriteRecord));
    hello_round(&mut founder, &df, &mut member, &dm);
    let undo = founder.load_recovery(&df).unwrap().text_intents()["card.md"].undo().to_vec();
    assert_eq!(std::fs::read_to_string(df.join("card.md")).unwrap(), "hello world\n");
    std::fs::remove_file(&record).unwrap();
    std::fs::create_dir(&record).unwrap();
    let other = member.syncer.local_text("other.md", "another card\n").unwrap();
    founder.authorize_and_apply(member.sign_mesh(other).unwrap(), &df);
    assert!(record_path(&founder_records(&df), "other.md").is_file());
    assert!(founder.apply_and_persist(state_hello(), &df).iter().all(|m| m.path() != Some("card.md")));
    assert!(founder.apply_and_persist(SyncMsg::Resync { path: "card.md".into() }, &df).is_empty());
    assert!(founder.sign_mesh(SyncMsg::Resync { path: "card.md".into() }).is_none());
    drop(founder);
    let mut fresh = restart_founder(&df);
    assert!(fresh.text_busy("card.md"));
    assert_eq!(std::fs::read_to_string(df.join("card.md")).unwrap(), "hello world\n");
    std::fs::remove_dir(&record).unwrap();
    assert!(fresh.retry_tick(&df, None).iter().any(|m| m.path() == Some("card.md")));
    assert!(assert_text_record(&df, &undo).contains("teammate\n"));
    for d in [&df, &dm, &dc] { std::fs::remove_dir_all(d).unwrap(); }
}

#[test]
fn recovery_native_noop_cut_waits_for_exact_sources() {
    let (mut founder, df, mut member, dm, _revokee, dc, removed) =
        held_text_board("no-undo", "hello evil world\n");
    save_text(&mut member, &dm, "hello world\n"); // authorized deletion already hides the late insertion
    let old = disk_text_record(&df);
    founder.text.faults.insert(("card.md".into(), Barrier::WriteRecord));
    hello_round(&mut founder, &df, &mut member, &dm);
    let state = founder.load_recovery(&df).unwrap();
    let intent = state.text_intents()["card.md"].clone();
    assert!(intent.undo().is_empty());
    assert!(!intent.cut_updates()[&removed].sources.is_empty());
    assert!(state.cuts()[&removed].cut.paths.is_empty());
    assert_eq!(disk_text_record(&df), old);
    assert!(founder.full_state().is_empty());
    founder.retry_tick(&df, None);
    assert_eq!(assert_text_record(&df, &intent.cut_updates()[&removed].sources), "hello world\n");
    assert!(founder.load_recovery(&df).unwrap().cuts()[&removed].cut.paths.contains_key("card.md"));
    for d in [&df, &dm, &dc] { std::fs::remove_dir_all(d).unwrap(); }
}

#[test]
fn recovery_native_delete_witness_spares_a_recreation() {
    let (df, dm) = (dir("delete-witness-founder"), dir("delete-witness-member"));
    let (mut founder, mut member) = (TreePeer::new(), TreePeer::new());
    for m in save_text(&mut founder, &df, "old origin\n") { member.apply_and_persist(m, &dm); }
    std::fs::remove_file(dm.join("card.md")).unwrap();
    assert!(member.detect_missing(&dm).is_empty());
    founder.text.faults.insert(("card.md".into(), Barrier::Projected));
    for m in member.detect_missing(&dm) { assert!(founder.apply_and_persist(m, &df).is_empty()); }
    assert!(founder.text_busy("card.md"));
    assert!(!df.join("card.md").exists());
    std::fs::write(df.join("card.md"), "recreated\n").unwrap();
    drop(founder);
    let mut fresh = TreePeer::new();
    fresh.seed(&df);
    assert_eq!(std::fs::read_to_string(df.join("card.md")).unwrap(), "recreated\n");
    let mut state = fresh.full_state().into_iter();
    let restore = state.next().unwrap();
    assert!(matches!(restore, SyncMsg::Restore { .. }));
    member.apply_and_persist(restore, &dm);
    assert!(!dm.join("card.md").exists(), "standalone Restore must not create a file");
    assert!(!member.syncer.is_tombstoned("card.md"));
    assert!(matches!(
        recovery::read_record(&record_path(&dm.join(SYNC_DIR), "card.md"), "card.md"),
        Lookup::Found(DurablePath { kind: DurableKind::TextReborn { ops, .. }, .. }) if ops.is_empty()
    ));
    std::fs::write(dm.join("card.md"), b"").unwrap();
    assert!(member.local_changes(&dm.join("card.md"), &dm).is_empty());
    assert!(!member.text.blocks("card.md"), "an empty file after Restore is untracked");
    member.apply_and_persist(state.next().unwrap(), &dm);
    assert_eq!(std::fs::read_to_string(dm.join("card.md")).unwrap(), "recreated\n");
    for d in [&df, &dm] { std::fs::remove_dir_all(d).unwrap(); }
}

#[test]
fn recovery_native_confirmed_absence_precedes_recreation() {
    for recreated in ["original\n", "different bytes\n"] {
        let d = dir("recreation-after-confirmed-stat");
        let path = "card.md";
        let card = d.join(path);
        let mut peer = TreePeer::new();
        let original = text_origin(&save_text(&mut peer, &d, "original\n"), path).unwrap();
        std::fs::remove_file(&card).unwrap();
        assert!(peer.detect_missing(&d).is_empty());
        assert!(recovery::file_missing(&card), "the second stat confirms removal");
        std::fs::write(&card, recreated).unwrap();
        let replies = peer.confirm_text_removal(&d, path);
        assert!(matches!(replies.first(), Some(SyncMsg::Restore { .. })), "must record the confirmed deletion before treating the file as a recreation");
        assert_ne!(text_origin(&replies, path).unwrap(), original);
        assert_eq!(std::fs::read_to_string(&card).unwrap(), recreated);
        std::fs::remove_dir_all(&d).unwrap();
    }
}

#[test]
fn recovery_native_restore_unblocks_empty_checkout_over_tomb() {
    for pending_delete in [false, true] {
        let d = dir("restore-over-empty-checkout");
        let card = d.join("card.md");
        let path = "card.md";
        let mut peer = TreePeer::new();
        save_text(&mut peer, &d, "old text\n");
        std::fs::remove_file(&card).unwrap();
        assert!(peer.detect_missing(&d).is_empty());
        let ids = if pending_delete {
            peer.text.faults.insert((path.into(), Barrier::WriteRecord));
            assert!(peer.detect_missing(&d).is_empty());
            let state = peer.load_recovery(&d).unwrap();
            let DurableKind::Deleted { tomb, .. } = &state.text_intents()[path].initial().kind else {
                panic!("expected pending Delete");
            };
            tomb.ids.clone()
        } else {
            let [SyncMsg::Delete { ids, .. }] = &peer.detect_missing(&d)[..] else { panic!("expected Delete") };
            ids.clone()
        };
        std::fs::write(&card, b"").unwrap();
        if !pending_delete {
            assert!(peer.local_changes(&card, &d).is_empty());
            assert!(peer.text.blocks(path));
            peer.apply_and_persist(SyncMsg::Restore { path: path.into(), ids: Vec::new() }, &d);
            assert!(peer.syncer.is_tombstoned(path), "invalid Restore must not clear the tomb");
            assert!(peer.text.blocks(path));
        }
        peer.text.faults.insert((path.into(), Barrier::Project));
        peer.apply_and_persist(SyncMsg::Restore { path: path.into(), ids }, &d);
        assert!(!peer.syncer.is_tombstoned(path), "valid Restore must clear the tomb without admitting the empty save");
        assert!(!peer.text.blocks(path));
        assert!(peer.text.faults.remove(&(path.into(), Barrier::Project)), "metadata must not project the checkout");
        assert_eq!(peer.text_observation(&d, path).unwrap().1, VisibleBase::EmptyUntracked);
        assert_eq!(std::fs::read(&card).unwrap(), b"");
        std::fs::remove_dir_all(&d).unwrap();
    }
}

#[test]
fn recovery_native_two_rebirths_converge_on_newest_without_deletes() {
    let writer_dir = dir("two-rebirths-writer");
    let peer_dir = dir("two-rebirths-peer");
    let mut writer = TreePeer::new();
    let mut peer = TreePeer::new();
    let path = "card.md";
    for msg in save_text(&mut writer, &writer_dir, "original\n") {
        peer.apply_and_persist(msg, &peer_dir);
    }
    assert_eq!(std::fs::read_to_string(peer_dir.join(path)).unwrap(), "original\n");

    let mut generations = Vec::new();
    for text in ["first recreation\n", "second recreation\n"] {
        std::fs::remove_file(writer_dir.join(path)).unwrap();
        assert!(writer.detect_missing(&writer_dir).is_empty());
        let deletes = writer.detect_missing(&writer_dir);
        assert!(matches!(&deletes[..], [SyncMsg::Delete { path: p, .. }] if p == path));
        assert_ne!(std::fs::read_to_string(peer_dir.join(path)).unwrap(), text);
        // The peer receives the recreation but neither of the two Deletes.
        let recreated = save_text(&mut writer, &writer_dir, text);
        let (agent, _) = text_origin(&recreated, path).unwrap();
        // Ignore the random intent ID so a reset counter cannot pass by chance.
        generations.push(agent.rsplit_once('-').unwrap().0.to_owned());
        for msg in recreated {
            peer.apply_and_persist(msg, &peer_dir);
        }
        assert_eq!(std::fs::read_to_string(peer_dir.join(path)).unwrap(), text);
    }
    assert!(generations[0] < generations[1], "both recreations must advance the same session counter");
    std::fs::remove_dir_all(writer_dir).unwrap();
    std::fs::remove_dir_all(peer_dir).unwrap();
}

#[test]
fn recovery_native_confirmed_delete_reobserves_same_byte_recreation() {
    let d = dir("confirmed-delete-recreation");
    let card = d.join("card.md");
    let path = "card.md";
    let mut peer = TreePeer::new();
    let original = text_origin(&save_text(&mut peer, &d, "same text\n"), path).unwrap();
    std::fs::remove_file(&card).unwrap();
    assert!(peer.detect_missing(&d).is_empty());
    peer.text.faults.insert((path.into(), Barrier::WriteRecord));
    assert!(peer.detect_missing(&d).is_empty());
    assert!(peer.text_busy(path));

    std::fs::write(&card, "same text\n").unwrap();
    peer.text.faults.insert((path.into(), Barrier::Planned));
    assert!(peer.retry_tick(&d, None).is_empty(), "hold publication during the recreation intent");
    assert_eq!(std::fs::read_to_string(&card).unwrap(), "same text\n");
    assert!(matches!(
        recovery::read_record(&record_path(&d.join(SYNC_DIR), path), path),
        Lookup::Found(DurablePath { kind: DurableKind::Deleted { .. }, .. })
    ));
    assert!(peer.full_state().is_empty());
    let replies = peer.retry_tick(&d, None);
    assert!(matches!(replies.first(), Some(SyncMsg::Restore { .. })));
    assert_ne!(text_origin(&replies, path).unwrap(), original);
    assert_eq!(std::fs::read_to_string(&card).unwrap(), "same text\n");
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn recovery_native_failed_transition_does_not_leak_into_another_path_commit() {
    let d = dir("journal-path-isolation");
    let mut old = TreePeer::new();
    for path in ["a.md", "b.md"] {
        let full = d.join(path);
        std::fs::write(&full, path).unwrap();
        old.local_changes(&full, &d);
        std::fs::remove_file(full).unwrap();
    }
    let before = old.syncer.durable("a.md").unwrap();
    drop(old);
    let mut fresh = TreePeer::new();
    // Startup checks absent records in path order. The second path succeeds in the
    // same startup pass without accidentally saving the first path's failed plan.
    fresh.text.faults.insert(("a.md".into(), Barrier::WriteIntent));
    fresh.seed(&d);
    assert!(fresh.text_busy("a.md"));
    assert!(fresh.load_recovery(&d).unwrap().text_intents().is_empty());
    assert_eq!(recovery::read_record(&record_path(&fresh.records_dir(&d), "a.md"), "a.md"), Lookup::Found(before));
    assert!(matches!(&fresh.full_state()[..], [SyncMsg::Delete { path, .. }] if path == "b.md"));
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn recovery_native_unknown_journal_suppresses_text_until_rescan() {
    let d = dir("unknown-journal");
    let mut founder = TreePeer::new();
    save_text(&mut founder, &d, "before\n");
    let path = founder.records_dir(&d).join(recovery::RECOVERY_FILE);
    let good = std::fs::read(&path).unwrap();
    drop(founder);
    std::fs::write(&path, "unreadable journal").unwrap();
    std::fs::write(d.join("card.md"), "offline edit\n").unwrap();
    std::fs::write(d.join("other.bin"), "ordinary content").unwrap();
    let mut fresh = TreePeer::new();
    fresh.seed(&d);
    assert!(fresh.text.unknown);
    assert_eq!(fresh.full_state().iter().filter_map(SyncMsg::path).collect::<Vec<_>>(), vec!["other.bin"]);
    std::fs::write(&path, good).unwrap();
    assert!(fresh.periodic(&d).iter().any(|m| m.path() == Some("card.md")));
    assert!(!fresh.text.unknown);
    assert_eq!(std::fs::read_to_string(d.join("card.md")).unwrap(), "offline edit\n");
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn regranting_clears_only_the_cut_and_new_writes_are_untouched() {
    let (mut founder, df, mut member, dm, mut revokee, dc, removed) = held_text_board("regrant-late", "hello evil world\n");
    founder.text.faults.insert(("card.md".into(), Barrier::Ready));
    hello_round(&mut founder, &df, &mut member, &dm);
    let intent = founder.load_recovery(&df).unwrap().text_intents()["card.md"].clone();
    for m in founder.grant_device(removed, &df) { member.authorize_and_apply(m, &dm); }
    let state = founder.load_recovery(&df).unwrap();
    assert!(state.cuts().is_empty(), "the durable re-grant dropped the cut");
    assert_eq!(state.text_intents()["card.md"], intent, "durable redo is not discarded");
    for m in founder.retry_tick(&df, None) { member.apply_and_persist(m, &dm); }
    for m in save_text(&mut revokee, &dc, "hello evil world\nmore\n") { member.apply_and_persist(m, &dm); }
    hello_round(&mut founder, &df, &mut member, &dm);
    assert_eq!(assert_text_record(&df, intent.undo()), "hello world\nmore\n");
    for d in [&df, &dm, &dc] { std::fs::remove_dir_all(d).unwrap(); }
}

#[test]
fn only_one_process_per_dir_compensates() {
    let d = dir("recovery-lock");
    let mut a = restricted_peer(1);
    a.set_board(BoardBinding::legacy(BOARD));
    a.recover_auth(&d).unwrap();
    let mut b = restricted_peer(1);
    b.set_board(BoardBinding::legacy([0x44; 32]));
    assert!(b.recover_auth(&d).is_err(), "the directory lock also covers a different topic");
    drop(a);
    b.recover_auth(&d).unwrap();
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn recovery_native_ambiguous_finish_then_revoke_blocks_namespace_switch() {
    let (mut founder, df, _member, dm, mut revokee, dc) = restricted_board("ambiguous-finish-then-revoke");
    let path = "card.md";
    let removed = revokee.device_id().unwrap();
    for msg in save_text(&mut founder, &df, "hello world\n") { revokee.apply_and_persist(msg, &dc); }
    founder.text.faults.insert((path.into(), Barrier::Finished));
    for msg in save_text(&mut revokee, &dc, "world\n") {
        founder.authorize_and_apply(revokee.sign_mesh(msg).unwrap(), &df);
    }
    let state = founder.load_recovery(&df).unwrap();
    assert!(state.text_intents().is_empty() && state.cuts().is_empty());
    assert_eq!(std::fs::read_to_string(df.join(path)).unwrap(), "world\n");
    assert!(founder.text_busy(path));
    assert!(!founder.revoke_device(removed, &df).is_empty());
    assert!(founder.load_recovery(&df).unwrap().cuts()[&removed].cut.paths.is_empty());
    drop(founder);
    let mut link = TreePeer::new();
    let error = link.lock_recovery_namespace(&df).expect_err("unimported Finish must survive the later revoke");
    assert!(error.to_string().contains(path));
    drop(link);
    let fresh = restart_founder(&df);
    assert_eq!(assert_text_record(&df, &[]), "hello world\n");
    drop(fresh);
    for d in [df, dm, dc] { std::fs::remove_dir_all(d).unwrap(); }
}

#[test]
fn recovery_native_undurable_regrant_keeps_reconciliation_pending() {
    let (mut founder, df, _member, dm, mut revokee, dc) = restricted_board("undurable-regrant");
    let path = "card.md";
    let removed = revokee.device_id().unwrap();
    for msg in save_text(&mut founder, &df, "hello world\n") { revokee.apply_and_persist(msg, &dc); }
    founder.text.faults.insert((path.into(), Barrier::Ready));
    for msg in save_text(&mut revokee, &dc, "world\n") {
        founder.authorize_and_apply(revokee.sign_mesh(msg).unwrap(), &df);
    }
    assert!(!founder.revoke_device(removed, &df).is_empty());
    founder.text.faults.insert((path.into(), Barrier::Finished));
    assert!(founder.retry_tick(&df, None).is_empty());
    let auth = auth_store::auth_path(&df, &BOARD);
    let backup = auth.with_extension("backup");
    std::fs::rename(&auth, &backup).unwrap();
    std::fs::create_dir(&auth).unwrap();
    founder.grant_device(removed, &df);
    assert!(founder.auth.trust().is_authorized(&removed) && founder.auth_save_failing);
    assert!(founder.load_recovery(&df).unwrap().cuts().contains_key(&removed));
    founder.text.faults.insert((path.into(), Barrier::WriteIntent));
    assert!(founder.retry_tick(&df, None).is_empty(), "a volatile grant must not release the late bytes");
    std::fs::remove_dir(&auth).unwrap();
    std::fs::rename(backup, auth).unwrap();
    drop(founder);
    let mut link = TreePeer::new();
    assert!(link.lock_recovery_namespace(&df).is_err(), "a volatile grant must not clear the durable hold");
    drop(link);
    let fresh = restart_founder(&df);
    assert_eq!(assert_text_record(&df, &[]), "hello world\n");
    drop(fresh);
    for d in [df, dm, dc] { std::fs::remove_dir_all(d).unwrap(); }
}

#[cfg(feature = "manifest")]
#[test]
fn recovery_native_folder_workspace_refuses_pending_tree_namespace() {
    use crate::sync::{manifest::Manifest, workspace::Workspace};
    let d = dir("pending-tree-folder-switch");
    let mut mesh = restricted_peer(1);
    mesh.set_board(BoardBinding::legacy(BOARD));
    mesh.lock_recovery_namespace(&d).unwrap();
    mesh.text.faults.insert(("card.md".into(), Barrier::Projected));
    assert!(save_text(&mut mesh, &d, "projected\n").is_empty());
    drop(mesh);
    let error = Workspace::new(&d, Manifest::default(), false).err().expect("folder open must refuse a pending tree journal");
    assert!(error.to_string().contains("card.md"));
    let mut mesh = restricted_peer(1);
    mesh.set_board(BoardBinding::legacy(BOARD));
    mesh.lock_recovery_namespace(&d).unwrap();
    mesh.seed(&d);
    drop(mesh);
    let workspace = Workspace::new(&d, Manifest::default(), false).unwrap();
    assert!(TreePeer::new().lock_recovery_namespace(&d).is_err(), "the folder session keeps the shared lock");
    drop(workspace);
    TreePeer::new().lock_recovery_namespace(&d).unwrap();
    std::fs::remove_dir_all(d).unwrap();
}

#[test]
fn recovery_native_busy_confirmed_absence_precedes_recreation() {
    let d = dir("busy-recreation-after-confirmed-stat");
    let remote_dir = dir("busy-recreation-remote");
    let path = "card.md";
    let card = d.join(path);
    let mut peer = TreePeer::new();
    let mut remote = TreePeer::new();
    let first = save_text(&mut peer, &d, "original\n");
    let original = text_origin(&first, path).unwrap();
    for msg in first { remote.apply_and_persist(msg, &remote_dir); }
    peer.text.faults.insert((path.into(), Barrier::Projected));
    for msg in save_text(&mut remote, &remote_dir, "projected\n") {
        peer.apply_and_persist(msg, &d);
    }
    assert_eq!(std::fs::read_to_string(&card).unwrap(), "projected\n");
    assert!(peer.text_busy(path));
    std::fs::remove_file(&card).unwrap();
    assert!(peer.retry_tick(&d, None).is_empty());
    assert!(peer.load_recovery(&d).unwrap().text_intents().is_empty(), "exact redo finished");
    assert!(peer.detect_missing(&d).is_empty());
    assert!(peer.detect_missing(&d).is_empty());
    assert!(peer.text.confirmed_missing.contains(path));
    std::fs::write(&card, "projected\n").unwrap();
    let replies = peer.retry_tick(&d, None);
    assert!(matches!(replies.first(), Some(SyncMsg::Restore { .. })), "busy recovery must commit the confirmed deletion before recreation");
    assert_ne!(text_origin(&replies, path).unwrap(), original);
    assert_eq!(std::fs::read_to_string(&card).unwrap(), "projected\n");
    for d in [d, remote_dir] { std::fs::remove_dir_all(d).unwrap(); }
}

#[test]
fn recovery_native_corrupt_namespace_requires_repair_or_clean_checkout() {
    let d = dir("corrupt-namespace-switch");
    let ns = d.join(SYNC_DIR);
    std::fs::create_dir_all(&ns).unwrap();
    std::fs::write(ns.join(recovery::RECOVERY_FILE), b"not a journal").unwrap();
    let mut mesh = restricted_peer(1);
    mesh.set_board(BoardBinding::legacy(BOARD));
    let error = mesh.lock_recovery_namespace(&d).unwrap_err().to_string();
    assert!(error.contains("unreadable") && error.contains("verified backup") && error.contains("clean checkout"), "{error}");
    assert!(!error.contains("resume"), "a corrupt journal cannot be resumed: {error}");
    std::fs::remove_dir_all(d).unwrap();
}

#[test]
fn recovery_native_absence_during_stalled_first_create_is_not_a_delete() {
    let d = dir("stalled-first-create");
    let remote_dir = dir("stalled-first-create-remote");
    let path = "card.md";
    let mut peer = TreePeer::new();
    let mut remote = TreePeer::new();
    let create = save_text(&mut remote, &remote_dir, "first checkout\n");
    let original = text_origin(&create, path).unwrap();
    peer.text.faults.insert((path.into(), Barrier::Project));
    for msg in create { peer.apply_and_persist(msg, &d); }
    assert!(peer.text_busy(path) && !d.join(path).exists());
    assert!(peer.detect_missing_in(&d, true).is_empty());
    assert!(peer.detect_missing_in(&d, true).is_empty());
    assert!(peer.text.confirmed_missing.contains(path));
    peer.retry_tick(&d, None);
    assert_eq!(std::fs::read_to_string(d.join(path)).unwrap(), "first checkout\n");
    assert_eq!(text_origin(&peer.full_state(), path).unwrap(), original,
        "a stalled first create must retain the remote origin after two misses");
    for dir in [d, remote_dir] { std::fs::remove_dir_all(dir).unwrap(); }
}

#[test]
fn recovery_native_identical_recreation_after_stalled_first_projection_rebirths() {
    for barrier in [Barrier::Projected, Barrier::Finish] {
        let d = dir("stalled-first-projection");
        let remote_dir = dir("stalled-first-projection-remote");
        let path = "card.md";
        let card = d.join(path);
        let body = "first checkout\n";
        let mut peer = TreePeer::new();
        let mut remote = TreePeer::new();
        let create = save_text(&mut remote, &remote_dir, body);
        let original = text_origin(&create, path).unwrap();
        peer.text.faults.insert((path.into(), barrier));
        for msg in create { peer.apply_and_persist(msg, &d); }
        assert!(peer.text_busy(path) && !peer.seen.contains_key(path));
        assert_eq!(std::fs::read_to_string(&card).unwrap(), body);
        std::fs::remove_file(&card).unwrap();
        assert!(peer.detect_missing_in(&d, true).is_empty());
        assert!(peer.detect_missing_in(&d, true).is_empty());
        std::fs::write(&card, body).unwrap();
        let replies = peer.retry_tick(&d, None);
        assert!(matches!(replies.first(), Some(SyncMsg::Restore { .. })),
            "a projected checkout existed before the confirmed delete: {barrier:?}");
        assert_ne!(text_origin(&replies, path).unwrap(), original);
        assert_eq!(std::fs::read_to_string(&card).unwrap(), body);
        for dir in [d, remote_dir] { std::fs::remove_dir_all(dir).unwrap(); }
    }
}

#[test]
fn recovery_native_observes_editor_save_after_projection_hold() {
    let d = dir("editor-save-after-hold");
    let remote_dir = dir("editor-save-after-hold-remote");
    let mut peer = TreePeer::new();
    let mut remote = TreePeer::new();
    for msg in save_text(&mut peer, &d, "alpha\nmiddle\nomega\n") {
        remote.apply_and_persist(msg, &remote_dir);
    }
    peer.text.save_after_projection_hold = Some("alpha\nmiddle\nOMEGA\n".into());
    for msg in save_text(&mut remote, &remote_dir, "ALPHA\nmiddle\nomega\n") {
        peer.apply_and_persist(msg, &d);
    }
    assert_eq!(std::fs::read_to_string(d.join("card.md")).unwrap(), "ALPHA\nmiddle\nOMEGA\n",
        "the rename save during projection preflight must be observed, not overwritten");
    for dir in [d, remote_dir] { std::fs::remove_dir_all(dir).unwrap(); }
}

#[cfg(unix)]
#[test]
fn recovery_native_unreadable_subtree_does_not_hold_reconciled_card() {
    use std::os::unix::fs::PermissionsExt;
    let d = crash_after_redo_finish_before_cut_reconciliation();
    let unreadable = d.join("unreadable");
    std::fs::create_dir(&unreadable).unwrap();
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
    assert!(std::fs::read_dir(&unreadable).is_err());
    let fresh = restart_founder(&d);
    let held = fresh.text.blocks("card.md");
    let published = fresh.full_state().iter().any(|msg| msg.path() == Some("card.md"));
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(assert_text_record(&d, &[]), "hello world\n");
    assert!(!held && published, "an unrelated unreadable directory must not hold the reconciled card");
    std::fs::remove_dir_all(d).unwrap();
}

#[test]
fn recovery_native_truncate_save_to_hard_link_is_local_authorship() {
    let d = crash_after_redo_finish_before_cut_reconciliation();
    let card = d.join("card.md");
    let alias = d.join("preview.bin");
    let edited = "world\nfirst save\n";
    std::fs::hard_link(&card, &alias).unwrap();
    std::fs::write(&card, edited).unwrap(); // ordinary truncate-save changes both names
    for _ in 0..2 {
        let fresh = restart_founder(&d);
        assert_eq!(assert_text_record(&d, &[]), "hello world\nfirst save\n");
        assert_eq!(std::fs::read_to_string(&alias).unwrap(), edited);
        assert!(fresh.full_state().iter().any(|msg| matches!(msg,
            SyncMsg::Lww { path, bytes, .. } if path == "preview.bin" && bytes == edited.as_bytes()
        )), "the user's distinct name is an ordinary LWW file");
        assert!(!fresh.records_dir(&d).join("cut-reconciliation.bin").exists());
    }
    TreePeer::new().lock_recovery_namespace(&d).unwrap();
    std::fs::remove_dir_all(d).unwrap();
}

#[test]
fn recovery_native_hard_linked_row_keeps_field_tombstones_during_recovery() {
    let d = crash_after_redo_finish_before_cut_reconciliation();
    let preview = d.join("preview.bin");
    std::fs::hard_link(d.join("card.md"), &preview).unwrap();
    let mut before = restart_founder(&d);
    write_row(&d, "keep = 1\nremoved = 2\n");
    before.local_changes(&d.join(ROW_P), &d);
    write_row(&d, "keep = 1\n");
    before.local_changes(&d.join(ROW_P), &d);
    let fields = record_fields(&before.full_state(), ROW_P);
    assert!(fields.iter().any(|(name, field)| name == "removed" && field.value.is_none()));
    std::fs::hard_link(d.join(ROW_P), d.join("row-copy.bin")).unwrap();
    drop(before);
    let mut fresh = restart_founder(&d);
    std::fs::remove_file(preview).unwrap();
    fresh.request_rescan();
    fresh.periodic(&d);
    assert_eq!(record_fields(&fresh.full_state(), ROW_P), fields, "same field clocks and tombstone");
    std::fs::remove_dir_all(d).unwrap();
}

#[test]
fn recovery_native_raw_link_does_not_drop_updates_to_user_hard_links() {
    let d = crash_after_redo_finish_before_cut_reconciliation();
    std::fs::hard_link(d.join("card.md"), d.join("preview.bin")).unwrap();
    let mut peer = restart_founder(&d);
    let path = "other.bin".to_owned();
    peer.apply_and_persist(SyncMsg::Lww { path: path.clone(), version: 1, bytes: b"old".to_vec() }, &d);
    std::fs::hard_link(d.join(&path), d.join("other-copy.bin")).unwrap();
    peer.apply_and_persist(SyncMsg::Lww { path: path.clone(), version: 2, bytes: b"new".to_vec() }, &d);
    assert_eq!(std::fs::read(d.join(&path)).unwrap(), b"new", "no reconnect or resync required");
    std::fs::remove_dir_all(d).unwrap();
}

#[cfg(unix)]
#[test]
fn recovery_native_unreadable_canonical_path_stays_held_and_requests_raw_resync() {
    use std::os::unix::fs::PermissionsExt;
    let d = dir("unreadable-canonical-card");
    let path = "cards/card.md";
    let mut peer = TreePeer::new();
    let mut remote = Syncer::new("remote");
    peer.apply_and_persist(remote.local_text(path, "one\n").unwrap(), &d);
    peer.text.faults.insert((path.into(), Barrier::Finish));
    peer.apply_and_persist(remote.local_text(path, "one\ntwo\n").unwrap(), &d);
    assert!(peer.text_busy(path));
    let parent = d.join("cards");
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o000)).unwrap();
    assert!(std::fs::metadata(d.join(path)).is_err());
    let published = peer.full_state().iter().any(|msg| msg.path() == Some(path));
    peer.apply_and_persist(remote.local_text(path, "one\ntwo\nthree\n").unwrap(), &d);
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!published, "an unreadable canonical path still has a checked name reservation");
    let resync = peer.retry_tick(&d, None).into_iter().find(|msg| matches!(msg,
        SyncMsg::Resync { path: name } if name == path
    )).expect("a raw link must request the deferred update when canonical redo completes");
    for msg in remote.receive(resync).replies { peer.apply_and_persist(msg, &d); }
    assert_eq!(std::fs::read_to_string(d.join(path)).unwrap(), "one\ntwo\nthree\n");
    std::fs::remove_dir_all(d).unwrap();
}
