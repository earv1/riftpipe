use super::*;

/// A restricted founder restarted after a live revoke restores its trust log +
/// epochs: the revoke sticks (a replayed `--grant` is skipped), nothing is
/// re-minted, it re-opens its own wraps to read epoch-2 content, still rejects
/// the revokee, and can rotate again.
#[test]
fn restart_after_a_live_revoke_keeps_the_device_revoked_and_the_host_reads_and_rotates() {
    let (mut founder, df, mut member, dm, revokee, dc) = restricted_board("persist-revoke");
    let (b_id, c_id) = (DeviceKey::from_seed(&[2u8; 32]).id(), DeviceKey::from_seed(&[3u8; 32]).id());
    founder.set_board(BoardBinding::legacy(BOARD));
    founder.save_auth(&df);
    member.set_board(BoardBinding::legacy(BOARD));
    member.save_auth(&dm);
    for m in founder.revoke_device(c_id, &df) {
        member.authorize_and_apply(m, &dm);
    }
    assert_eq!(member.epoch_held(), Some(2));
    drop(founder);

    let mut f2 = restricted_peer(1);
    f2.set_board(BoardBinding::legacy(BOARD));
    assert!(matches!(f2.restore_auth(&df), AuthRestore::Restored { trust: 4, .. }));
    f2.add_trust(DeviceKey::from_seed(&[1u8; 32]).genesis());
    assert_eq!(f2.grant_at_startup(b_id), StartupGrant::AlreadyAuthorized);
    assert_eq!(f2.grant_at_startup(c_id), StartupGrant::Revoked, "a replayed --grant can't undo a live revoke");
    assert!(f2.startup().is_empty(), "no re-mint, no rotation");
    assert!(!f2.members().iter().any(|(d, _)| *d == c_id));
    assert_eq!((f2.epoch_held(), f2.epoch_known()), (Some(2), Some(2)));

    let after = member.sign_mesh(lww("after.bin", b"epoch two")).unwrap();
    f2.authorize_and_apply(after, &df);
    assert_eq!(std::fs::read(df.join("after.bin")).unwrap(), b"epoch two", "the restarted host reads epoch 2");

    let evil = revokee.sign_mesh(lww("evil.bin", b"z")).expect("the revokee still holds epoch 1");
    f2.authorize_and_apply(evil, &df);
    assert!(!df.join("evil.bin").exists(), "the revoked device stays out after the restart");

    let out = f2.revoke_device(b_id, &df);
    assert!(out.iter().any(|m| matches!(m, MeshMsg::Epoch(a) if a.seq == 3)), "the restarted host rotates");
    assert_eq!(f2.epoch_held(), Some(3));
    for d in [&df, &dm, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// Tombstone records share `<dir>/.riftpipe-sync/<board>/` with `auth.state` (D9): record
/// writes and removals never touch it, and a restart restores both — the delete, and the
/// still-revoked device set that keeps rejecting its sealed writes.
#[test]
fn restricted_restart_keeps_tombstones_and_auth_state() {
    let (mut founder, df, mut member, dm, revokee, dc) = restricted_board("del-persist");
    founder.set_board(BoardBinding::legacy(BOARD));
    founder.save_auth(&df);
    member.set_board(BoardBinding::legacy(BOARD));
    member.save_auth(&dm);

    std::fs::write(df.join("x.bin"), b"v1").unwrap();
    let xmsg = founder.local_change(&df.join("x.bin"), &df).unwrap();
    let x_sealed = founder.sign_mesh(xmsg).unwrap();
    let copy: MeshMsg = postcard::from_bytes(&postcard::to_allocvec(&x_sealed).unwrap()).unwrap();
    member.authorize_and_apply(copy, &dm);
    assert!(dm.join("x.bin").exists());

    std::fs::write(dm.join("keep.bin"), b"v1").unwrap();
    let keep_msg = member.local_change(&dm.join("keep.bin"), &dm).unwrap();
    let keep_sealed = member.sign_mesh(keep_msg).unwrap();
    founder.authorize_and_apply(keep_sealed, &df);
    assert!(df.join("keep.bin").exists());

    assert!(member.detect_missing(&dm).is_empty());
    std::fs::remove_file(dm.join("x.bin")).unwrap();
    assert!(member.detect_missing(&dm).is_empty());
    let del_x = member.detect_missing(&dm).remove(0);
    let del_x_sealed = member.sign_mesh(del_x).unwrap();
    founder.authorize_and_apply(del_x_sealed, &df);
    assert!(!df.join("x.bin").exists(), "the member's delete reached the founder");

    drop(founder);
    let mut f2 = restricted_peer(1);
    f2.set_board(BoardBinding::legacy(BOARD));
    assert!(
        matches!(f2.restore_auth(&df), AuthRestore::Restored { .. }),
        "auth.state survived the record writes/removals in the same dir"
    );
    f2.add_trust(DeviceKey::from_seed(&[1u8; 32]).genesis());
    f2.seed(&df);
    assert!(
        f2.full_state().iter().any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == "x.bin")),
        "the restarted host restores the tombstone"
    );
    assert!(!df.join("x.bin").exists());

    let c_id = DeviceKey::from_seed(&[3u8; 32]).id();
    for m in f2.revoke_device(c_id, &df) {
        member.authorize_and_apply(m, &dm);
    }
    let evil = SyncMsg::Delete {
        path: "keep.bin".into(),
        ids: vec![1],
        seen: vec![],
        origin: None,
        vv: vec![],
        version: u64::MAX,
    };
    let evil_sealed =
        revokee.sign_mesh(evil).expect("the revokee still holds epoch 1 (the rotation wasn't delivered to it)");
    f2.authorize_and_apply(evil_sealed, &df);
    assert!(df.join("keep.bin").exists(), "the revoked device's delete is rejected after the restart");

    for d in [&df, &dm, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// A restarted member re-opens its own wraps: it reads again with no Admin around.
#[test]
fn a_restarted_member_reads_without_an_admin() {
    let (founder, df, mut member, dm, _revokee, dc) = restricted_board("persist-member");
    member.set_board(BoardBinding::legacy(BOARD));
    member.save_auth(&dm);
    drop(member);

    let mut m2 = restricted_peer(2);
    m2.set_board(BoardBinding::legacy(BOARD));
    assert!(matches!(m2.restore_auth(&dm), AuthRestore::Restored { .. }));
    assert_eq!(m2.epoch_held(), Some(1));
    assert!(m2.read_request().is_none(), "a restored member doesn't ask again");
    m2.authorize_and_apply(founder.sign_mesh(lww("x.bin", b"sealed")).unwrap(), &dm);
    assert_eq!(std::fs::read(dm.join("x.bin")).unwrap(), b"sealed");
    for d in [&df, &dm, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// `auth.state` is owner-only and holds the announces' wraps, never the raw epoch key.
#[test]
fn auth_state_is_owner_only_and_never_holds_a_raw_epoch_key() {
    let d = dir("persist-nokey");
    let mut founder = founder_peer();
    founder.set_board(BoardBinding::legacy(BOARD));
    founder.save_auth(&d);
    let path = auth_store::auth_path(&d, &BOARD);
    let bytes = std::fs::read(&path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
    let me = DeviceKey::from_seed(&[1u8; 32]).id();
    let a = founder
        .auth_catchup()
        .into_iter()
        .find_map(|m| match m {
            MeshMsg::Epoch(a) => Some(a),
            _ => None,
        })
        .expect("epoch 1's announce");
    let w = a.wraps.iter().find(|w| w.device == me).expect("the founder is wrapped in");
    let k = riftpipe_core::security::keywrap::open_epoch(
        std::slice::from_ref(&w.wrapped),
        &riftpipe_core::security::keywrap::ClientEncKey::from_seed(&[1u8; 32]),
    )
    .unwrap();
    assert!(!bytes.windows(32).any(|w| w == k), "the raw epoch key is never written");
    std::fs::remove_dir_all(&d).ok();
}

/// A tampered or foreign file is rejected whole: nothing is applied.
#[test]
fn a_tampered_auth_state_restores_nothing() {
    let d = dir("persist-tamper");
    let mut founder = founder_peer();
    founder.set_board(BoardBinding::legacy(BOARD));
    founder.save_auth(&d);
    let path = auth_store::auth_path(&d, &BOARD);
    let original = std::fs::read(&path).unwrap();
    let mut tampered = original.clone();
    tampered[5] ^= 0x01;
    std::fs::write(&path, &tampered).unwrap();

    let mut f2 = restricted_peer(1);
    f2.set_board(BoardBinding::legacy(BOARD));
    assert!(matches!(f2.restore_auth(&d), AuthRestore::Rejected(_)));
    assert!(f2.members().is_empty());
    assert_eq!(f2.epoch_known(), None);

    std::fs::write(&path, &original).unwrap();
    let mut other_device = restricted_peer(9);
    other_device.set_board(BoardBinding::legacy(BOARD));
    assert!(matches!(other_device.restore_auth(&d), AuthRestore::Rejected(_)), "written for another device");

    let mut other_board = restricted_peer(1);
    other_board.set_board(BoardBinding::legacy([0x5c; 32]));
    assert_eq!(other_board.restore_auth(&d), AuthRestore::Absent);
    std::fs::remove_dir_all(&d).ok();
}

/// Open peers and peers with no bound board neither restore nor persist auth state.
#[test]
fn open_or_unbound_peers_neither_save_nor_restore() {
    let d = dir("persist-skip");
    assert_eq!(TreePeer::new().restore_auth(&d), AuthRestore::Skipped);
    let mut unbound = TreePeer::new();
    unbound.set_identity(DeviceKey::from_seed(&[1u8; 32]), true);
    assert_eq!(unbound.restore_auth(&d), AuthRestore::Skipped);
    unbound.save_auth(&d);
    assert!(!d.join(SYNC_DIR).exists(), "no board bound: nothing written");
    std::fs::remove_dir_all(&d).ok();
}

/// Make every auth.state write under `d` for BOARD fail (its parent dir is read-only, so no
/// temp file can be created). Undo with `fix_auth_writes`.
fn break_auth_writes(d: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let parent = auth_store::auth_path(d, &BOARD).parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&parent).unwrap();
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o555)).unwrap();
    parent
}

fn fix_auth_writes(parent: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// The ids of the trust entries `d`'s auth.state holds for the founder (seed 1).
fn stored_trust(d: &Path) -> Vec<[u8; 32]> {
    match auth_store::load(&auth_store::auth_path(d, &BOARD), &BOARD, &DeviceKey::from_seed(&[1u8; 32])) {
        auth_store::Loaded::Found(s) => s.trust.iter().map(auth_store::trust_id).collect(),
        other => panic!("expected a stored auth state, got {other:?}"),
    }
}

#[test]
fn recovery_native_revoke_crash() {
    let (mut founder, df, _member, dm, _revokee, dc) = restricted_board("recovery-revoke");
    founder.set_board(BoardBinding::legacy(BOARD));
    founder.save_auth(&df);
    let before = stored_trust(&df);
    let journal = founder.records_dir(&df).join("recovery.bin");
    std::fs::create_dir(&journal).unwrap();
    let removed = DeviceKey::from_seed(&[3; 32]).id();
    let out = founder.revoke_device(removed, &df);
    assert!(out.is_empty(), "failed intent write must not publish a revoke or epoch");
    assert_eq!(stored_trust(&df), before, "failed intent write must not commit auth");
    for d in [&df, &dm, &dc] {
        std::fs::remove_dir_all(d).unwrap();
    }

    for (tag, stop) in [("intent", RevokeStop::AfterIntent), ("auth", RevokeStop::AfterAuth), ("auth-error", RevokeStop::AuthWrite)] {
        let (mut founder, df, mut member, dm, mut revokee, dc) = restricted_board(tag);
        let file = df.join("card.md");
        std::fs::write(&file, "hello world\n").unwrap();
        let first = founder.local_change(&file, &df).unwrap();
        let first = founder.sign_mesh(first).unwrap();
        member.authorize_and_apply(wire(&first), &dm);
        revokee.authorize_and_apply(first, &dc);
        let held = revokee.syncer.local_text("card.md", "hello held world\n").unwrap();
        let held = revokee.sign_mesh(held).unwrap();
        founder.authorize_and_apply(wire(&held), &df);
        member.authorize_and_apply(held, &dm);
        let cut = founder.syncer.snapshot_revoked(removed);
        assert!(cut.paths.contains_key("card.md"));
        let late = revokee.syncer.local_text("card.md", "held world\n").unwrap();
        member.authorize_and_apply(revokee.sign_mesh(late).unwrap(), &dm);
        founder.save_auth(&df);
        founder.revoke_stop = Some(stop);
        assert!(founder.revoke_device(removed, &df).is_empty());
        assert!(founder.auth_catchup().is_empty());
        assert!(founder.sign_mesh(founder.hello()).is_none());
        assert!(founder.auth.trust().is_authorized(&removed), "live trust was not touched");
        let entry = founder.load_recovery(&df).unwrap().prepared_revoke().unwrap().clone();
        assert_eq!(entry.cut, cut);
        let auth_id = auth_store::trust_id(&entry.entry);
        assert_eq!(stored_trust(&df).contains(&auth_id), stop == RevokeStop::AfterAuth);
        drop(founder);

        let mut fresh = restricted_peer(1);
        fresh.set_board(BoardBinding::legacy(BOARD));
        fresh.restore_auth(&df);
        fresh.recover_auth(&df).unwrap();
        fresh.seed(&df);
        fresh.startup();
        let state = fresh.load_recovery(&df).unwrap();
        assert!(state.prepared_revoke().is_none());
        assert_eq!(state.cuts()[&removed].revoke_id, entry.id);
        assert_eq!(state.cuts()[&removed].cut, cut);
        assert_eq!(stored_trust(&df).iter().filter(|id| **id == auth_id).count(), 1);
        for m in fresh.auth_catchup() {
            member.authorize_and_apply(m, &dm);
        }
        hello_round(&mut fresh, &df, &mut member, &dm);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "hello held world\n");
        for d in [&df, &dm, &dc] {
            std::fs::remove_dir_all(d).unwrap();
        }
    }
}

/// An auth failure after preparation holds sends until the exact prepared entry commits.
#[test]
fn an_auth_write_failure_retries_the_prepared_revoke_before_sending() {
    let (mut founder, df, _member, dm, _revokee, dc) = restricted_board("persist-abort");
    let c_id = DeviceKey::from_seed(&[3u8; 32]).id();
    founder.set_board(BoardBinding::legacy(BOARD));
    founder.save_auth(&df);
    let before = stored_trust(&df);

    founder.revoke_stop = Some(RevokeStop::AuthWrite);
    assert!(founder.revoke_device(c_id, &df).is_empty(), "nothing goes out");
    assert!(founder.members().iter().any(|(d, _)| *d == c_id), "the revoke wasn't applied");
    assert!(!founder.auth.trust().is_revoked(&c_id));
    assert_eq!(founder.epoch_held(), Some(1), "no rotation");
    assert_eq!(stored_trust(&df), before, "the file is unchanged");

    let out = founder.retry_revokes(&df);
    assert!(out.iter().any(|m| matches!(m, MeshMsg::Trust(_))));
    assert!(out.iter().any(|m| matches!(m, MeshMsg::Epoch(a) if a.seq == 2)));
    let mut f2 = restricted_peer(1);
    f2.set_board(BoardBinding::legacy(BOARD));
    assert!(matches!(f2.restore_auth(&df), AuthRestore::Restored { .. }));
    assert!(f2.auth.trust().is_revoked(&c_id), "the revoke is on disk");
    assert_eq!(f2.epoch_known(), Some(2), "and so is the rotation");
    for d in [&df, &dm, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// A failed save is remembered and retried on the next `save_auth`, even with
/// no further auth change.
#[test]
fn a_failed_auth_save_is_retried() {
    let d = dir("persist-retry");
    let mut founder = founder_peer();
    founder.set_board(BoardBinding::legacy(BOARD));
    let tmp = break_auth_writes(&d);
    founder.save_auth(&d);
    assert!(founder.auth_save_failing);
    assert!(!auth_store::auth_path(&d, &BOARD).exists());

    fix_auth_writes(&tmp);
    founder.save_auth(&d);
    assert!(!founder.auth_save_failing);
    assert_eq!(stored_trust(&d).len(), 1, "the genesis is on disk");
    std::fs::remove_dir_all(&d).ok();
}

/// grant → revoke → re-grant restores as authorized (not revoked): the stored
/// order is the applied order, so a restart lands where the live log did.
#[test]
fn a_regranted_device_restores_as_authorized() {
    let d = dir("persist-regrant");
    let x = DeviceKey::from_seed(&[6u8; 32]).id();
    let mut founder = founder_peer();
    founder.set_board(BoardBinding::legacy(BOARD));
    founder.grant_device(x, &d);
    founder.revoke_device(x, &d);
    founder.grant_device(x, &d);
    assert!(founder.auth.trust().is_authorized(&x));

    let mut f2 = restricted_peer(1);
    f2.set_board(BoardBinding::legacy(BOARD));
    assert!(matches!(f2.restore_auth(&d), AuthRestore::Restored { trust: 4, .. }));
    assert!(f2.auth.trust().is_authorized(&x));
    assert!(!f2.auth.trust().is_revoked(&x));
    assert_eq!(f2.grant_at_startup(x), StartupGrant::AlreadyAuthorized);
    std::fs::remove_dir_all(&d).ok();
}

/// A restored log holding a revoke whose rotation never reached the disk: the
/// restarted founder rotates away from the revoked device at startup.
#[test]
fn a_restored_epoch_that_still_wraps_a_revoked_device_rotates_at_startup() {
    let (mut founder, df, _member, dm, _revokee, dc) = restricted_board("persist-rotate");
    let (f_key, c_id) = (DeviceKey::from_seed(&[1u8; 32]), DeviceKey::from_seed(&[3u8; 32]).id());
    founder.set_board(BoardBinding::legacy(BOARD));
    founder.save_auth(&df);
    auth_store::save(&auth_store::auth_path(&df, &BOARD), &BOARD, &f_key, &[f_key.revoke(c_id, [9u8; 16])], &[])
        .unwrap();
    drop(founder);

    let mut f2 = restricted_peer(1);
    f2.set_board(BoardBinding::legacy(BOARD));
    assert!(matches!(f2.restore_auth(&df), AuthRestore::Restored { .. }));
    assert_eq!(f2.epoch_held(), Some(1), "epoch 1 restored, still wrapping the revoked device");
    assert!(f2.auth.trust().is_revoked(&c_id));
    let out = f2.startup();
    let rotated = out
        .iter()
        .find_map(|m| match m {
            MeshMsg::Epoch(a) if a.seq == 2 => Some(a),
            _ => None,
        })
        .expect("startup rotates to epoch 2");
    assert!(!rotated.wraps.iter().any(|w| w.device == c_id), "the revoked device isn't wrapped in");
    assert_eq!(f2.epoch_held(), Some(2));
    for d in [&df, &dm, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
}

// ---- the general-access dial ----

/// Viewer: a plain link-holder learns the setting from the trust log, reads the
/// founder's unsealed signed writes and gets its Hello answered, but its own edits
/// never leave it and an unsigned write is dropped by the founder.
#[test]
fn viewer_board_link_holder_reads_but_never_writes() {
    let (df, dl) = (dir("viewer-f"), dir("viewer-l"));
    let mut founder = viewer_founder();
    let mut l = TreePeer::new();
    l.set_board(BoardBinding::legacy(BOARD));
    for m in founder.auth_catchup() {
        l.authorize_and_apply(m, &dl);
    }
    assert_eq!(l.mode(), AccessMode::LinkViewer);

    std::fs::write(df.join("board.bin"), b"for everyone").unwrap();
    let msg = founder.local_change(&df.join("board.bin"), &df).unwrap();
    let out = founder.sign_mesh(msg).unwrap();
    assert!(matches!(out, MeshMsg::SignedSync(_)), "viewer content is not epoch-sealed");
    l.authorize_and_apply(out, &dl);
    assert_eq!(std::fs::read(dl.join("board.bin")).unwrap(), b"for everyone");

    std::fs::write(dl.join("mine.bin"), b"mine").unwrap();
    let edit = l.local_change(&dl.join("mine.bin"), &dl).expect("the edit is kept locally");
    assert!(l.sign_local(edit).is_none(), "a view-only edit never goes out");

    founder.authorize_and_apply(MeshMsg::Sync(lww("forged.bin", b"x")), &df);
    assert!(!df.join("forged.bin").exists(), "an unsigned write is dropped on a viewer board");

    // A second link-holder that holds nothing yet asks; the founder answers with the board.
    let (mut l2, dl2) = (TreePeer::new(), dir("viewer-l2"));
    l2.set_board(BoardBinding::legacy(BOARD));
    for m in founder.auth_catchup() {
        l2.authorize_and_apply(m, &dl2);
    }
    let hello = l2.sign_mesh(l2.hello()).expect("a read request goes out");
    let out = founder.authorize_and_apply(hello, &df);
    assert!(!out.swarm.is_empty(), "the reader's Hello is answered");
    for m in out.swarm {
        l2.authorize_and_apply(m, &dl2);
    }
    assert_eq!(std::fs::read(dl2.join("board.bin")).unwrap(), b"for everyone");
    for d in [&df, &dl, &dl2] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// Viewer: a member's signed (unsealed) write lands; a device with an identity that
/// isn't a member is view-only, and its hand-signed write is dropped — it can still
/// ask to edit.
#[test]
fn viewer_board_member_writes_land_nonmember_signed_writes_dont() {
    let (df, dm, dx) = (dir("viewer-mem-f"), dir("viewer-mem-m"), dir("viewer-mem-x"));
    let k = DeviceKey::from_seed(&[1u8; 32]);
    let mut founder = restricted_peer(1);
    founder.add_trust(k.genesis());
    founder.add_trust(k.set_access(AccessMode::LinkViewer, 1, [9u8; 16]));
    founder.add_trust(k.grant(DeviceKey::from_seed(&[2u8; 32]).id(), Role::Member, [7u8; 16]));
    founder.startup();

    let mut member = restricted_peer(2);
    for m in founder.auth_catchup() {
        member.authorize_and_apply(m, &dm);
    }
    let w = member.sign_mesh(lww("m.bin", b"member")).expect("a member writes");
    assert!(matches!(w, MeshMsg::SignedSync(_)));
    founder.authorize_and_apply(w, &df);
    assert_eq!(std::fs::read(df.join("m.bin")).unwrap(), b"member");

    let mut x = restricted_peer(5);
    for m in founder.auth_catchup() {
        x.authorize_and_apply(m, &dx);
    }
    assert_eq!(x.mode(), AccessMode::LinkViewer);
    assert!(x.sign_mesh(lww("x.bin", b"x")).is_none(), "view-only: no write goes out");
    let forged = MeshMsg::SignedSync(
        DeviceKey::from_seed(&[5u8; 32]).sign_write(postcard::to_allocvec(&lww("x.bin", b"x")).unwrap()),
    );
    founder.authorize_and_apply(forged, &df);
    assert!(!df.join("x.bin").exists(), "a non-member's signed write is dropped");
    assert!(x.read_request().is_some(), "a non-member can ask to edit");
    for d in [&df, &dm, &dx] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// `set_access`: Admin only, no-ops skipped, persisted, and the switch back into
/// Restricted rotates the epoch key.
#[test]
fn set_access_is_admin_only_persists_first_and_rotates_into_restricted() {
    let (mut founder, df, mut member, dm, _revokee, dc) = restricted_board("dial");
    founder.set_board(BoardBinding::legacy(BOARD));
    assert!(member.set_access(AccessMode::LinkViewer, &dm).is_empty(), "a Member can't move the dial");
    assert!(founder.set_access(AccessMode::Restricted, &df).is_empty(), "already restricted");

    let out = founder.set_access(AccessMode::LinkViewer, &df);
    let access = match &out[0] {
        MeshMsg::Trust(e @ TrustEntry::Access { .. }) => e.clone(),
        _ => panic!("expected the Access entry first"),
    };
    assert_eq!(founder.mode(), AccessMode::LinkViewer);
    assert!(!out.iter().any(|m| matches!(m, MeshMsg::Epoch(_))), "opening up doesn't rotate");
    for m in &out {
        member.authorize_and_apply(wire(m), &dm);
    }
    assert_eq!(member.mode(), AccessMode::LinkViewer);

    let out = founder.set_access(AccessMode::Restricted, &df);
    assert!(out.iter().any(|m| matches!(m, MeshMsg::Epoch(_))), "entering restricted rotates");
    assert_eq!(founder.epoch_held(), Some(2));
    assert!(stored_trust(&df).contains(&auth_store::trust_id(&access)), "the setting is on disk");
    for d in [&df, &dm, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// A mode change sends a member's whole tree in the new mode's format; a view-only
/// link-holder that learns the setting sends no content (only read requests).
#[test]
fn mode_change_sends_full_state_for_members_only() {
    let (df, dl) = (dir("mode-full-f"), dir("mode-full-l"));
    let mut founder = founder_peer();
    std::fs::write(df.join("a.bin"), b"a").unwrap();
    founder.local_change(&df.join("a.bin"), &df).unwrap();
    founder.set_board(BoardBinding::legacy(BOARD));
    let out = founder.set_access(AccessMode::LinkViewer, &df);
    assert!(out.iter().any(|m| matches!(m, MeshMsg::SignedSync(_))), "the full state goes out unsealed");

    let mut l = TreePeer::new();
    l.set_board(BoardBinding::legacy(BOARD));
    std::fs::write(dl.join("l.bin"), b"l").unwrap();
    l.local_change(&dl.join("l.bin"), &dl).unwrap();
    let mut sent = Vec::new();
    for m in founder.auth_catchup() {
        sent.extend(l.authorize_and_apply(m, &dl).swarm);
    }
    assert_eq!(l.mode(), AccessMode::LinkViewer);
    let content = |m: &MeshMsg| match m {
        MeshMsg::Sync(s) => !s.is_read_request(),
        MeshMsg::SignedSync(_) | MeshMsg::Sealed(_) => true,
        _ => false,
    };
    assert!(!sent.iter().any(content), "a view-only link-holder sends no content");
    for d in [&df, &dl] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// Content a member sealed while the board was Restricted still lands after the
/// founder opens it up (sealed content opens in any mode).
#[test]
fn members_still_open_sealed_content_after_opening_up() {
    let (mut founder, df, member, dm, _revokee, dc) = restricted_board("open-up");
    let sealed = member.sign_mesh(lww("pre.bin", b"pre")).unwrap();
    assert!(matches!(sealed, MeshMsg::Sealed(_)));
    founder.set_access(AccessMode::LinkViewer, &df);
    founder.authorize_and_apply(sealed, &df);
    assert_eq!(std::fs::read(df.join("pre.bin")).unwrap(), b"pre");
    for d in [&df, &dm, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// Housekeeping runs in Viewer mode too: a revoke rotates the epoch, and the
/// revoked member is left a plain link-holder — it can't write, but still reads.
#[test]
fn viewer_revoke_rotates_and_the_revoked_member_becomes_a_link_holder() {
    let (mut founder, df, mut member, dm, mut revokee, dc) = restricted_board("viewer-revoke");
    for m in founder.set_access(AccessMode::LinkViewer, &df) {
        member.authorize_and_apply(wire(&m), &dm);
        revokee.authorize_and_apply(m, &dc);
    }
    let out = founder.revoke_device(DeviceKey::from_seed(&[3u8; 32]).id(), &df);
    assert!(out.iter().any(|m| matches!(m, MeshMsg::Epoch(_))), "a revoke rotates in Viewer mode");
    for m in out {
        member.authorize_and_apply(wire(&m), &dm);
        revokee.authorize_and_apply(m, &dc);
    }
    assert!(revokee.sign_local(lww("c.bin", b"c")).is_none(), "the revoked member is view-only");
    let forged = MeshMsg::SignedSync(
        DeviceKey::from_seed(&[3u8; 32]).sign_write(postcard::to_allocvec(&lww("c.bin", b"c")).unwrap()),
    );
    founder.authorize_and_apply(wire(&forged), &df);
    member.authorize_and_apply(forged, &dm);
    assert!(!df.join("c.bin").exists() && !dm.join("c.bin").exists(), "a revoked member's signed write is dropped");
    let v = founder.sign_mesh(lww("v.bin", b"v")).unwrap();
    revokee.authorize_and_apply(v, &dc);
    assert_eq!(std::fs::read(dc.join("v.bin")).unwrap(), b"v", "a link-holder still reads in Viewer");
    for d in [&df, &dm, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// P1-1: a member that missed the switch to Restricted (it got the rotation, not
/// the `Access` entry) still writes unsealed. The founder drops that write and
/// re-sends the access setting — once per signer per window — and the member
/// then seals.
#[test]
fn a_member_that_missed_the_switch_to_restricted_is_sent_the_access_entry() {
    let (mut founder, df, mut member, dm, mut revokee, dc) = restricted_board("missed-restrict");
    for m in founder.set_access(AccessMode::LinkViewer, &df) {
        member.authorize_and_apply(wire(&m), &dm);
        revokee.authorize_and_apply(m, &dc);
    }
    for m in founder.set_access(AccessMode::Restricted, &df) {
        if matches!(m, MeshMsg::Epoch(_)) {
            member.authorize_and_apply(m, &dm); // the Trust(Access) frame is lost
        }
    }
    assert_eq!(member.mode(), AccessMode::LinkViewer, "the member missed the switch");
    assert_eq!(member.epoch_held(), Some(2), "but it is wrapped into the new epoch");
    let leak = member.sign_mesh(lww("leak.bin", b"x")).unwrap();
    assert!(matches!(leak, MeshMsg::SignedSync(_)), "it still writes unsealed");

    let out = founder.authorize_and_apply(leak, &df);
    assert!(!df.join("leak.bin").exists(), "the founder drops the unsealed write");
    let repair: Vec<MeshMsg> = out
        .swarm
        .into_iter()
        .filter(|m| matches!(m, MeshMsg::Trust(TrustEntry::Access { mode: AccessMode::Restricted, .. })))
        .collect();
    assert_eq!(repair.len(), 1, "the founder re-sends the winning access setting");
    let again = member.sign_mesh(lww("leak2.bin", b"y")).unwrap();
    assert!(founder.authorize_and_apply(again, &df).swarm.is_empty(), "rate-limited per signer");

    for m in repair {
        member.authorize_and_apply(m, &dm);
    }
    assert_eq!(member.mode(), AccessMode::Restricted);
    assert!(matches!(member.sign_mesh(lww("ok.bin", b"z")), Some(MeshMsg::Sealed(_))), "it seals from now on");
    for d in [&df, &dm, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// The mirror case: a member that missed the switch to Viewer still seals; the
/// founder applies the sealed write and re-sends the Viewer setting.
#[test]
fn a_member_that_missed_opening_up_is_sent_the_access_entry() {
    let (mut founder, df, mut member, dm, _revokee, dc) = restricted_board("missed-open");
    founder.set_access(AccessMode::LinkViewer, &df); // never reaches the member
    let sealed = member.sign_mesh(lww("pre.bin", b"p")).unwrap();
    assert!(matches!(sealed, MeshMsg::Sealed(_)));
    let out = founder.authorize_and_apply(sealed, &df);
    assert!(df.join("pre.bin").exists(), "sealed content still lands");
    let repair: Vec<MeshMsg> = out
        .swarm
        .into_iter()
        .filter(|m| matches!(m, MeshMsg::Trust(TrustEntry::Access { mode: AccessMode::LinkViewer, .. })))
        .collect();
    assert_eq!(repair.len(), 1);
    for m in repair {
        member.authorize_and_apply(m, &dm);
    }
    assert_eq!(member.mode(), AccessMode::LinkViewer);
    for d in [&df, &dm, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// Anti-entropy on the read-only path: a member counts a reader's Hello as answered
/// and never as "ahead" (its held edits can't reach us); a view-only peer whose
/// fellow reader is ahead doesn't count it, so its round escalates to members.
#[test]
fn read_only_hellos_feed_anti_entropy() {
    let (df, dl, dl2) = (dir("ro-hello-f"), dir("ro-hello-l"), dir("ro-hello-l2"));
    let mut founder = viewer_founder();
    std::fs::write(df.join("a.bin"), b"a").unwrap();
    founder.local_change(&df.join("a.bin"), &df).unwrap();
    let (mut l, mut l2) = (TreePeer::new(), TreePeer::new());
    l.set_board(BoardBinding::legacy(BOARD));
    l2.set_board(BoardBinding::legacy(BOARD));
    for m in founder.auth_catchup() {
        l.authorize_and_apply(wire(&m), &dl);
        l2.authorize_and_apply(m, &dl2);
    }
    std::fs::write(dl.join("held.bin"), b"held").unwrap();
    l.local_change(&dl.join("held.bin"), &dl).unwrap();
    let hello = l.sign_mesh(l.hello()).unwrap();

    let out = founder.authorize_and_apply(wire(&hello), &df);
    let c = out.hello.expect("a reader's Hello still counts as answered");
    assert!(!c.they_ahead, "a reader is never ahead of a member");
    assert!(c.we_ahead, "the founder has a.bin the reader lacks");

    let out = l2.authorize_and_apply(hello, &dl2);
    assert!(out.hello.is_none(), "a view-only peer whose reader neighbor is ahead escalates");
    for d in [&df, &dl, &dl2] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// P2-1: `--access` sets only a board with no stored setting — a restart never
/// undoes a live `riftpipe access` change.
#[test]
fn access_at_startup_never_overrides_a_stored_setting() {
    let df = dir("startup-access");
    let mut founder = founder_peer();
    founder.set_board(BoardBinding::legacy(BOARD));
    assert_eq!(founder.access_at_startup(AccessMode::Restricted, &df), StartupAccess::Unchanged);
    assert_eq!(founder.access_at_startup(AccessMode::LinkViewer, &df), StartupAccess::Set);
    assert_eq!(founder.mode(), AccessMode::LinkViewer);
    founder.set_access(AccessMode::Restricted, &df); // the owner cuts a leaked link off
    drop(founder);

    let mut f2 = restricted_peer(1);
    f2.set_board(BoardBinding::legacy(BOARD));
    assert!(matches!(f2.restore_auth(&df), AuthRestore::Restored { .. }));
    f2.add_trust(DeviceKey::from_seed(&[1u8; 32]).genesis());
    assert_eq!(f2.access_at_startup(AccessMode::LinkViewer, &df), StartupAccess::Kept(AccessMode::Restricted));
    assert_eq!(f2.mode(), AccessMode::Restricted, "the restart keeps the live change");
    assert_eq!(f2.access_at_startup(AccessMode::Restricted, &df), StartupAccess::Unchanged);
    std::fs::remove_dir_all(&df).ok();
}

/// P2-3: a trust entry still waiting for its signer is neither re-sent nor
/// persisted; it is once it applies.
#[test]
fn waiting_trust_entries_are_stored_only_once_they_apply() {
    let df = dir("waiting-entries");
    let f_key = DeviceKey::from_seed(&[1u8; 32]);
    let admin2 = DeviceKey::from_seed(&[6u8; 32]);
    let mut founder = founder_peer();
    founder.set_board(BoardBinding::legacy(BOARD));
    let access_count =
        |p: &TreePeer| p.auth_catchup().iter().filter(|m| matches!(m, MeshMsg::Trust(TrustEntry::Access { .. }))).count();

    assert!(!founder.add_trust(DeviceKey::from_seed(&[9u8; 32]).set_access(AccessMode::LinkEditor, 1, [1; 16])));
    let e = admin2.set_access(AccessMode::LinkViewer, 1, [2; 16]);
    assert!(!founder.add_trust(e.clone()));
    assert_eq!(access_count(&founder), 0, "waiting entries aren't re-sent");
    founder.save_auth(&df);
    assert!(!stored_trust(&df).contains(&auth_store::trust_id(&e)), "nor persisted");

    founder.add_trust(f_key.grant(admin2.id(), Role::Admin, [3; 16]));
    assert_eq!(access_count(&founder), 1, "it is stored once its signer is an Admin");
    assert_eq!(founder.mode(), AccessMode::LinkViewer);
    founder.save_auth(&df);
    assert!(stored_trust(&df).contains(&auth_store::trust_id(&e)));
    std::fs::remove_dir_all(&df).ok();
}

#[test]
fn identity_makes_the_syncer_agent_device_bound() {
    let mut p = restricted_peer(5);
    let Some(SyncMsg::WalFrames { frames, .. }) = p.syncer.local_wal("x.wal", &["a"]) else {
        panic!("expected WalFrames")
    };
    let w = &frames[0].writer;
    let tag = riftpipe_core::security::provenance::device_tag(&DeviceKey::from_seed(&[5; 32]).id());
    assert!(w.starts_with(&tag), "{w}");
    assert_eq!(w.len(), 34, "{w}");
}

#[test]
fn link_viewer_hello_first_converges_image_without_full_state() {
    let (df, dl) = (dir("viewer-img-f"), dir("viewer-img-l"));
    let mut founder = founder_peer();
    founder.set_board(BoardBinding::legacy(BOARD));

    let png = riftpipe_core::file_types::binary::image::encode_rgba(
        64,
        64,
        &[30, 180, 90, 255].repeat(64 * 64),
    );
    std::fs::create_dir_all(df.join("att")).unwrap();
    std::fs::write(df.join("att/pic.png"), &png).unwrap();
    founder.local_change(&df.join("att/pic.png"), &df).unwrap();
    // Switch to LinkViewer; intentionally ignore the mode-change full_state broadcast so the
    // late-joining viewer must converge purely via Hello-first diffing.
    let _ = founder.set_access(AccessMode::LinkViewer, &df);

    let mut viewer = TreePeer::new();
    viewer.set_board(BoardBinding::legacy(BOARD));
    for m in founder.auth_catchup() {
        viewer.authorize_and_apply(m, &dl);
    }
    assert_eq!(viewer.mode(), AccessMode::LinkViewer);
    assert!(viewer.view_only());

    // 1. Viewer sends Hello -> founder answers with StratAdvert(DigestFrom).
    let hello = viewer.sign_mesh(viewer.syncer.hello()).expect("viewer signs Hello");
    let founder_out = founder.authorize_and_apply(hello, &df);
    assert!(!founder_out.swarm.is_empty(), "founder must reply to viewer Hello");

    // 2. Viewer receives StratAdvert(DigestFrom) -> replies with StratAdvert(GridTo).
    let mut viewer_replies = Vec::new();
    for m in founder_out.swarm {
        viewer_replies.extend(viewer.authorize_and_apply(m, &dl).swarm);
    }
    assert!(!viewer_replies.is_empty(), "viewer must reply with image StratAdvert(GridTo)");

    // 3. Founder receives viewer's StratAdvert(GridTo) as ReadOnly -> replies with StratDelta.
    let mut founder_deltas = Vec::new();
    for m in viewer_replies {
        founder_deltas.extend(founder.authorize_and_apply(m, &df).swarm);
    }
    assert!(!founder_deltas.is_empty(), "founder must reply with StratDelta");

    // 4. Viewer receives StratDelta -> writes full PNG to disk.
    for m in founder_deltas {
        viewer.authorize_and_apply(m, &dl);
    }
    assert_eq!(
        std::fs::read(dl.join("att/pic.png")).expect("viewer wrote att/pic.png"),
        png,
        "viewer must reconstruct exact PNG via Hello-first exchange"
    );

    for d in [&df, &dl] {
        std::fs::remove_dir_all(d).ok();
    }
}
