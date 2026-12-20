use super::*;

/// Two tree peers editing different fields of one `row.toml` both keep both edits, on disk.
#[test]
fn rows_merge_per_field_between_tree_peers() {
    let (da, db) = (dir("row-merge-a"), dir("row-merge-b"));
    let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
    write_row(&da, "column = \"Todo\"\ndone = false\n");
    let m = a.local_change(&da.join(ROW_P), &da).expect("a row write syncs");
    assert!(matches!(&m, SyncMsg::Record { path, .. } if path == ROW_P));
    b.apply_and_persist(m, &db);
    assert_eq!(std::fs::read_to_string(db.join(ROW_P)).unwrap(), "column = \"Todo\"\ndone = false\n");

    write_row(&da, "column = \"Doing\"\ndone = false\n");
    write_row(&db, "column = \"Todo\"\ndone = true\n");
    let ma = a.local_change(&da.join(ROW_P), &da).unwrap();
    let mb = b.local_change(&db.join(ROW_P), &db).unwrap();
    a.apply_and_persist(mb, &da);
    b.apply_and_persist(ma, &db);
    for d in [&da, &db] {
        assert_eq!(std::fs::read_to_string(d.join(ROW_P)).unwrap(), "column = \"Doing\"\ndone = true\n");
    }
    assert!(a.local_change(&da.join(ROW_P), &da).is_none(), "no echo of a merged write");
    assert!(b.local_change(&db.join(ROW_P), &db).is_none(), "no echo of a merged write");
    std::fs::remove_dir_all(&da).ok();
    std::fs::remove_dir_all(&db).ok();
}

/// A fresh native TreePeer receiving `Lww`/`Record` (`row.toml`) before `TextDelta`
/// (`card.md`, `board.md`) writes each file cleanly with no replies or recovery churn, and converges.
#[test]
fn catchup_rows_before_text_converges_on_fresh_tree_peer() {
    let (da, db) = (dir("catchup-order-a"), dir("catchup-order-b"));
    let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
    std::fs::write(da.join("board.md"), "# Board\n\n- Backlog\n- Done\n").unwrap();
    std::fs::write(da.join("meta.toml"), "v = 1\n").unwrap();
    let card = "tickets/r1/card.md";
    std::fs::create_dir_all(da.join("tickets/r1")).unwrap();
    std::fs::write(da.join(card), "# Card One\n").unwrap();
    write_row(&da, "column = \"Backlog\"\ndone = false\nposition = 0\n");
    a.seed(&da);

    let replies = a.apply_and_persist(b.hello(), &da);
    let first_text = replies.iter().position(|m| matches!(m, SyncMsg::TextDelta { .. })).expect("text delta");
    let last_meta = replies
        .iter()
        .rposition(|m| matches!(m, SyncMsg::Lww { .. } | SyncMsg::Record { .. }))
        .expect("lww or record");
    assert!(last_meta < first_text, "Lww/Record must precede TextDelta in Hello reply");

    for m in replies {
        let out = b.apply_and_persist(m, &db);
        assert!(out.is_empty(), "fresh TreePeer should emit no replies during catch-up");
    }
    assert_eq!(std::fs::read_to_string(db.join("board.md")).unwrap(), "# Board\n\n- Backlog\n- Done\n");
    assert_eq!(std::fs::read_to_string(db.join("meta.toml")).unwrap(), "v = 1\n");
    assert_eq!(std::fs::read_to_string(db.join(card)).unwrap(), "# Card One\n");
    assert_eq!(std::fs::read_to_string(db.join(ROW_P)).unwrap(), "column = \"Backlog\"\ndone = false\nposition = 0\n");
    assert!(a.apply_and_persist(b.hello(), &da).is_empty(), "a sees b caught up");
    assert!(b.apply_and_persist(a.hello(), &db).is_empty(), "b sees a caught up");
    std::fs::remove_dir_all(&da).ok();
    std::fs::remove_dir_all(&db).ok();
}

/// A restart keeps every field's stamp; a field edited while down is re-stamped alone.
#[test]
fn row_restart_keeps_stamps_and_offline_edits_restamp_one_field() {
    let d = dir("row-restart");
    write_row(&d, "a = 1\nb = 1\n");
    let mut p1 = TreePeer::new();
    p1.seed(&d);
    let s1 = record_fields(&p1.full_state(), ROW_P);
    drop(p1);

    let mut p2 = TreePeer::new();
    p2.seed(&d);
    assert_eq!(record_fields(&p2.full_state(), ROW_P), s1, "restart keeps every stamp");
    drop(p2);

    write_row(&d, "a = 2\nb = 1\n");
    let mut p3 = TreePeer::new();
    p3.seed(&d);
    let s3 = record_fields(&p3.full_state(), ROW_P);
    let version = |fields: &[(String, riftpipe_core::file_types::record::Field)], k: &str| {
        fields.iter().find(|(key, _)| key == k).map(|(_, f)| f.version).unwrap()
    };
    assert_eq!(version(&s3, "b"), version(&s1, "b"), "the untouched field keeps its stamp");
    assert!(version(&s3, "a") > version(&s1, "a"), "the offline edit is re-stamped");
    std::fs::remove_dir_all(&d).ok();
}

/// A row arriving for a `row.toml` edited on disk but not yet reported keeps that edit: the
/// local edit is recorded first, so the merged file holds both fields (and the sender gets ours).
#[test]
fn row_merge_keeps_an_unreported_local_field_edit() {
    let (da, db) = (dir("row-unreported-a"), dir("row-unreported-b"));
    let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
    write_row(&da, "column = \"Todo\"\ndone = false\n");
    b.apply_and_persist(a.local_change(&da.join(ROW_P), &da).unwrap(), &db);

    write_row(&db, "column = \"Todo\"\ndone = true\n"); // the watcher hasn't reported it yet
    write_row(&da, "column = \"Doing\"\ndone = false\n");
    let ma = a.local_change(&da.join(ROW_P), &da).unwrap();
    let replies = b.apply_and_persist(ma, &db);
    assert_eq!(std::fs::read_to_string(db.join(ROW_P)).unwrap(), "column = \"Doing\"\ndone = true\n");
    let mine = replies.into_iter().find(|m| matches!(m, SyncMsg::Record { .. })).expect("b's edit goes back out");
    a.apply_and_persist(mine, &da);
    assert_eq!(std::fs::read_to_string(da.join(ROW_P)).unwrap(), "column = \"Doing\"\ndone = true\n");
    std::fs::remove_dir_all(&da).ok();
    std::fs::remove_dir_all(&db).ok();
}

/// A row arriving for a `row.toml` created on disk but never reported merges with it too.
#[test]
fn row_merge_keeps_an_unreported_new_row() {
    let (da, db) = (dir("row-unreported-new-a"), dir("row-unreported-new-b"));
    let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
    write_row(&da, "column = \"Todo\"\n");
    write_row(&db, "done = true\n");
    let ma = a.local_change(&da.join(ROW_P), &da).unwrap();
    b.apply_and_persist(ma, &db);
    assert_eq!(std::fs::read_to_string(db.join(ROW_P)).unwrap(), "column = \"Todo\"\ndone = true\n");
    std::fs::remove_dir_all(&da).ok();
    std::fs::remove_dir_all(&db).ok();
}

/// Deleting a row's file on one tree peer removes it on the other.
#[test]
fn row_delete_propagates_between_tree_peers() {
    let (da, db) = (dir("row-del-a"), dir("row-del-b"));
    let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
    write_row(&da, "column = \"Todo\"\n");
    b.apply_and_persist(a.local_change(&da.join(ROW_P), &da).unwrap(), &db);
    assert!(db.join(ROW_P).exists());

    std::fs::remove_file(da.join(ROW_P)).unwrap();
    assert!(a.detect_missing(&da).is_empty(), "one miss is not yet a delete");
    let del = a.detect_missing(&da);
    assert!(matches!(del.as_slice(), [SyncMsg::Delete { path, .. }] if path == ROW_P));
    b.apply_and_persist(del.into_iter().next().unwrap(), &db);
    assert!(!db.join(ROW_P).exists());
    assert!(b.syncer.is_tombstoned(ROW_P));
    std::fs::remove_dir_all(&da).ok();
    std::fs::remove_dir_all(&db).ok();
}

/// A file edited while its peer was down becomes a proper local edit on
/// top of the restored history — a clean merge, not an origin-conflict
/// adoption (the restarted peer's origin is unchanged).
#[test]
fn restart_turns_offline_edits_into_local_changes() {
    let d = dir("restart-offline");
    std::fs::write(d.join("a.md"), "# one\n").unwrap();

    let mut p1 = TreePeer::new();
    p1.seed(&d);
    let state1 = p1.full_state();
    let origin1 = text_origin(&state1, "a.md");
    drop(p1);

    std::fs::write(d.join("a.md"), "# two\n").unwrap();
    let mut p2 = TreePeer::new();
    p2.seed(&d);
    let state2 = p2.full_state();
    let origin2 = text_origin(&state2, "a.md");

    let mut c = Syncer::new("c");
    for m in state1.into_iter().filter(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == "a.md")) {
        c.apply(m);
    }
    let mut persisted = None;
    for m in state2.into_iter().filter(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == "a.md")) {
        let (persist, _) = c.apply(m);
        if let Some((_, bytes)) = persist {
            persisted = Some(bytes);
        }
    }
    assert_eq!(persisted, Some(b"# two\n".to_vec()), "offline edit lands as a clean merge");
    assert_eq!(origin2, origin1, "no origin-conflict adoption");
    std::fs::remove_dir_all(&d).ok();
}

/// `apply_and_persist` writes a durable record alongside the file, not
/// just on local edits — so a remote-only peer still resumes correctly.
#[test]
fn remote_merge_writes_a_record() {
    let d = dir("remote-merge");
    let mut s = Syncer::new("s");
    let m = s.local_text("r.md", "# r\n").unwrap();
    let mut peer = TreePeer::new();
    peer.apply_and_persist(m, &d);
    assert!(d.join("r.md").exists());
    assert!(record_path(&d.join(SYNC_DIR), "r.md").exists());
    std::fs::remove_dir_all(&d).ok();
}

/// A path deleted while a peer was down — its record exists but the file doesn't — becomes a
/// tombstone on the next seed, found and synced instead of lingering forever as a live record.
#[test]
fn files_deleted_while_down_become_tombstones() {
    let d = dir("deleted-while-down");
    std::fs::write(d.join("a.md"), "# one\n").unwrap();
    std::fs::write(d.join("m.toml"), "v1").unwrap();
    let mut p1 = TreePeer::new();
    p1.seed(&d);
    let stale = p1.full_state();
    drop(p1);
    std::fs::remove_file(d.join("a.md")).unwrap();

    let mut p2 = TreePeer::new();
    p2.seed(&d);
    let full2 = p2.full_state();
    assert!(full2.iter().any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == "a.md")));
    assert!(!full2.iter().any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == "m.toml")));
    let rec = std::fs::read(record_path(&d.join(SYNC_DIR), "a.md")).unwrap();
    let decoded: DurablePath = postcard::from_bytes(&rec).unwrap();
    assert!(matches!(decoded.kind, DurableKind::Deleted { .. }));
    drop(p2);

    let mut p3 = TreePeer::new();
    p3.seed(&d);
    assert!(
        p3.full_state().iter().any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == "a.md")),
        "still a Delete after another restart"
    );
    for m in stale {
        p3.apply_and_persist(m, &d);
    }
    assert!(!d.join("a.md").exists(), "the stale pre-delete state can't resurrect a tombstoned path");
    std::fs::remove_dir_all(&d).ok();
}

/// A path re-created (written back) while a peer was down is a re-creation on the next seed,
/// not a delete: the tombstone is overruled and the text continues under a fresh agent.
#[test]
fn recreated_while_down_is_a_recreation() {
    let d = dir("recreated-while-down");
    std::fs::write(d.join("a.md"), "# one\n").unwrap();
    std::fs::write(d.join("m.toml"), "v1").unwrap();
    let mut p1 = TreePeer::new();
    p1.seed(&d);
    drop(p1);
    std::fs::remove_file(d.join("a.md")).unwrap();
    let mut p2 = TreePeer::new();
    p2.seed(&d);
    drop(p2);

    std::fs::write(d.join("a.md"), "# back\n").unwrap();
    let mut p3 = TreePeer::new();
    p3.seed(&d);
    let full3 = p3.full_state();
    assert!(full3.iter().any(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == "a.md")));
    assert!(!full3.iter().any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == "a.md")));
    let rec = std::fs::read(record_path(&d.join(SYNC_DIR), "a.md")).unwrap();
    let decoded: DurablePath = postcard::from_bytes(&rec).unwrap();
    assert!(matches!(decoded.kind, DurableKind::TextReborn { .. }));
    std::fs::remove_dir_all(&d).ok();
}

/// A remote delete removes the file, prunes emptied parent dirs, never echoes a reply, and
/// never touches a dot-path — even one crafted to spoof a tree delete.
#[test]
fn remote_delete_removes_prunes_and_never_echoes() {
    let (da, db) = (dir("rm-prune-a"), dir("rm-prune-b"));
    let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
    std::fs::create_dir_all(da.join("tickets/tk_1")).unwrap();
    std::fs::write(da.join("tickets/tk_1/card.md"), "# card\n").unwrap();
    std::fs::write(da.join("tickets/tk_1/meta.toml"), "col=Todo").unwrap();
    let mc = a.local_change(&da.join("tickets/tk_1/card.md"), &da).unwrap();
    let mm = a.local_change(&da.join("tickets/tk_1/meta.toml"), &da).unwrap();
    assert!(b.apply_and_persist(mc, &db).is_empty());
    assert!(b.apply_and_persist(mm, &db).is_empty());
    assert!(db.join("tickets/tk_1/card.md").exists());

    std::fs::remove_dir_all(da.join("tickets/tk_1")).unwrap();
    assert!(a.detect_missing(&da).is_empty(), "needs two checks");
    let deletes = a.detect_missing(&da);
    assert_eq!(deletes.len(), 2);

    for m in deletes {
        assert!(b.apply_and_persist(m, &db).is_empty(), "a delete never echoes a reply");
    }
    assert!(!db.join("tickets").exists());
    assert!(b.detect_missing(&db).is_empty());
    assert!(b.detect_missing(&db).is_empty());
    let rec = std::fs::read(record_path(&db.join(SYNC_DIR), "tickets/tk_1/card.md")).unwrap();
    let decoded: DurablePath = postcard::from_bytes(&rec).unwrap();
    assert!(matches!(decoded.kind, DurableKind::Deleted { .. }));

    let hostile = SyncMsg::Delete {
        path: ".site".into(),
        ids: vec![1],
        seen: vec![],
        origin: None,
        vv: vec![],
        version: u64::MAX,
    };
    std::fs::write(db.join(".site"), b"id").unwrap();
    b.apply_and_persist(hostile, &db);
    assert!(db.join(".site").exists(), "a dot-path delete never touches disk");

    for d in [&da, &db] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// A delete needs two consecutive 1-tick checks: a file missing for only one check (an editor's
/// atomic save) is not a delete.
#[test]
fn detect_missing_waits_one_check() {
    let d = dir("detect-wait");
    std::fs::write(d.join("x.md"), "# x\n").unwrap();
    let mut p = TreePeer::new();
    p.seed(&d);

    std::fs::remove_file(d.join("x.md")).unwrap();
    assert!(p.detect_missing(&d).is_empty(), "first check just notes it's missing");

    std::fs::write(d.join("x.md"), "# x\n").unwrap();
    assert!(p.detect_missing(&d).is_empty(), "back before a second check: not a delete");
    assert!(!p.syncer.is_tombstoned("x.md"));

    std::fs::remove_file(d.join("x.md")).unwrap();
    assert!(p.detect_missing(&d).is_empty(), "missing again: first check");
    assert_eq!(p.detect_missing(&d).len(), 1, "missing twice in a row: a delete");
    assert!(p.syncer.is_tombstoned("x.md"));
    std::fs::remove_dir_all(&d).ok();
}

/// Remember a never-held Delete without inventing a file. If the user already saved
/// a checkout, observe it first and retain the foreign Delete in its origin history.
#[test]
fn unknown_path_delete_leaves_disk_alone_and_is_recorded() {
    let d = dir("unknown-delete");
    std::fs::write(d.join("x.md"), "# mine\n").unwrap();
    let mut p = TreePeer::new();
    let mut other = Syncer::new("other");
    for path in ["x.md", "missing.md"] {
        other.local_text(path, "# theirs\n");
        p.apply_and_persist(other.local_delete(path).unwrap(), &d);
    }
    assert_eq!(std::fs::read_to_string(d.join("x.md")).unwrap(), "# mine\n");
    assert!(!d.join("missing.md").exists());
    let load = |path| recovery::read_record(&record_path(&d.join(SYNC_DIR), path), path);
    let Lookup::Found(DurablePath { kind: DurableKind::TextReborn { past, .. }, .. }) = load("x.md") else {
        panic!("the local checkout must overrule the earlier origin's Delete");
    };
    assert_eq!(past.len(), 1);
    assert_eq!(past[0].tomb.origin.as_ref().map(|(agent, _)| agent.as_str()), Some("other"));
    assert!(matches!(load("missing.md"), Lookup::Found(DurablePath { kind: DurableKind::Deleted { .. }, .. })));
    std::fs::remove_dir_all(&d).ok();
}

/// A remote `Remove` for a path we edited locally but haven't pushed yet loses to that edit:
/// the file is re-created (reasserted) and we never tombstone.
#[test]
fn remove_with_an_unpushed_local_edit_recreates() {
    let (da, db) = (dir("recreate-a"), dir("recreate-b"));
    let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
    std::fs::write(da.join("x.md"), "# from a\n").unwrap();
    let msg = a.local_change(&da.join("x.md"), &da).unwrap();
    assert!(b.apply_and_persist(msg, &db).is_empty());
    assert!(db.join("x.md").exists());

    std::fs::write(db.join("x.md"), "# mine\n").unwrap(); // not pushed

    std::fs::remove_file(da.join("x.md")).unwrap();
    assert!(a.detect_missing(&da).is_empty());
    let del = a.detect_missing(&da).remove(0);

    let replies = b.apply_and_persist(del, &db);
    assert_eq!(std::fs::read_to_string(db.join("x.md")).unwrap(), "# mine\n");
    assert!(
        replies.iter().any(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == "x.md")),
        "the unpushed edit is reasserted"
    );
    assert!(!b.syncer.is_tombstoned("x.md"));
    assert!(
        !b.full_state().iter().any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == "x.md")),
        "b never tombstones x.md"
    );
    for d in [&da, &db] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// An unpushed local edit that beats a delete stays in the SAME doc (same origin): it isn't
/// turned into a re-creation, so it merges with the deleter's history and the deleter revives
/// the file with it.
#[test]
fn unpushed_local_edit_beats_a_delete_in_the_same_doc() {
    let (da, db) = (dir("same-doc-a"), dir("same-doc-b"));
    let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
    std::fs::write(da.join("x.md"), "# from a\n").unwrap();
    let msg = a.local_change(&da.join("x.md"), &da).unwrap();
    let origin = match &msg {
        SyncMsg::TextDelta { origin, .. } => origin.clone(),
        _ => panic!("a text delta"),
    };
    assert!(b.apply_and_persist(msg, &db).is_empty());
    std::fs::write(db.join("x.md"), "# from a\n# mine\n").unwrap(); // not pushed

    std::fs::remove_file(da.join("x.md")).unwrap();
    assert!(a.detect_missing(&da).is_empty());
    let del = a.detect_missing(&da).remove(0);
    let replies = b.apply_and_persist(del, &db);
    let deltas: Vec<&SyncMsg> =
        replies.iter().filter(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == "x.md")).collect();
    assert!(!deltas.is_empty(), "the unpushed edit is reasserted");
    for m in deltas {
        assert!(matches!(m, SyncMsg::TextDelta { origin: o, .. } if *o == origin), "same doc, not a re-creation");
    }
    for r in replies {
        a.apply_and_persist(r, &da);
    }
    assert_eq!(std::fs::read_to_string(da.join("x.md")).unwrap(), "# from a\n# mine\n", "a revives it");
    assert!(!a.syncer.is_tombstoned("x.md") && !b.syncer.is_tombstoned("x.md"));
    for d in [&da, &db] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// A dir reused for ANOTHER mesh board never restores the first board's
/// history (which `full_state` would ship to the new board's peers, deleted
/// text included): records are scoped per board, and the old board's stay
/// for when it's opened again.
#[test]
fn records_are_scoped_per_board() {
    let d = dir("board-scoped-records");
    std::fs::write(d.join("a.md"), "# one\n").unwrap();
    let mut on_a = TreePeer::new();
    on_a.set_board(BoardBinding::legacy([0xa; 32]));
    on_a.seed(&d);
    let origin_a = text_origin(&on_a.full_state(), "a.md");
    drop(on_a);

    let mut on_b = TreePeer::new();
    on_b.set_board(BoardBinding::legacy([0xb; 32]));
    on_b.seed(&d);
    assert_ne!(text_origin(&on_b.full_state(), "a.md"), origin_a, "board B starts fresh");

    let mut a_again = TreePeer::new();
    a_again.set_board(BoardBinding::legacy([0xa; 32]));
    a_again.seed(&d);
    assert_eq!(text_origin(&a_again.full_state(), "a.md"), origin_a, "board A's history is intact");
    std::fs::remove_dir_all(&d).ok();
}

/// The NeighborUp Hello on a restricted board: it goes out sealed, a wrapped
/// member answers it (sealed, swarm-wide) with its gap edit, and the
/// founder persists it. An unsealed Hello is dropped, and a device revoked
/// since can't read the new-epoch Hello, so it answers nothing.
#[test]
fn restricted_hello_is_sealed_and_pulls_the_gap() {
    let (mut founder, df, mut member, dm, mut revokee, dc) = restricted_board("hello");
    std::fs::write(dm.join("gap.md"), "# made while apart\n").unwrap();
    assert!(member.local_change(&dm.join("gap.md"), &dm).is_some(), "the gap edit (never delivered)");

    let hello = founder.sign_mesh(founder.hello()).expect("a key holder can send its Hello");
    assert!(matches!(hello, MeshMsg::Sealed(_)), "the Hello is sealed on a restricted board");
    let out = member.authorize_and_apply(hello, &dm);
    assert!(!out.swarm.is_empty() && out.swarm.iter().all(|m| matches!(m, MeshMsg::Sealed(_))));
    for m in out.swarm {
        founder.authorize_and_apply(m, &df);
    }
    assert_eq!(std::fs::read(df.join("gap.md")).unwrap(), b"# made while apart\n");

    let plain = MeshMsg::Sync(SyncMsg::Hello { versions: vec![], lww_versions: vec![] });
    assert!(member.authorize_and_apply(plain, &dm).swarm.is_empty(), "an unsealed Hello is dropped");

    founder.revoke_device(DeviceKey::from_seed(&[3u8; 32]).id(), &df);
    let hello2 = founder.sign_mesh(founder.hello()).expect("sealed under the new epoch");
    assert!(revokee.authorize_and_apply(hello2, &dc).swarm.is_empty(), "a revoked device can't answer it");
    for d in [&df, &dm, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// Explicit local WAL eviction (`TreePeer::evict_local_wal` / `evict_local_wals`)
/// removes the file and all local tracking without emitting `SyncMsg::Delete`,
/// creating a tombstone, or triggering rewrite-back on subsequent delete scans.
#[test]
fn evict_local_wal_does_not_rewrite_back_or_emit_delete() {
    let d = dir("evict-local-wal");
    let mut peer = TreePeer::new();
    let seg_dir = d.join("metrics/board1/dev1");
    std::fs::create_dir_all(&seg_dir).unwrap();
    let rel1 = "metrics/board1/dev1/2026-12-19.0000.wal";
    let rel2 = "metrics/board1/dev1/2026-12-19.0001.wal";
    let rel_keep = "metrics/board1/dev1/2026-12-20.0000.wal";

    std::fs::write(d.join(rel1), "event-1\n").unwrap();
    std::fs::write(d.join(rel2), "event-2\n").unwrap();
    std::fs::write(d.join(rel_keep), "event-keep\n").unwrap();

    assert!(peer.local_change(&d.join(rel1), &d).is_some());
    assert!(peer.local_change(&d.join(rel2), &d).is_some());
    assert!(peer.local_change(&d.join(rel_keep), &d).is_some());
    assert!(peer.syncer.wal_paths().contains(&rel1.to_string()));
    assert!(peer.seen.contains_key(rel1));
    assert!(peer.wal_state.contains_key(rel1));

    // Evict rel1 explicitly.
    assert!(peer.evict_local_wal(&d, rel1).unwrap());
    assert!(!d.join(rel1).exists());
    assert!(!peer.syncer.wal_paths().contains(&rel1.to_string()));
    assert!(!peer.syncer.is_tombstoned(rel1));
    assert!(!peer.seen.contains_key(rel1));
    assert!(!peer.seen_stat.contains_key(rel1));
    assert!(!peer.wal_state.contains_key(rel1));
    assert!(!peer.missing.contains(rel1));
    assert!(!peer.failed_writes.contains(rel1));

    // Calling evict again is idempotent (NotFound ignored, returns false).
    assert!(!peer.evict_local_wal(&d, rel1).unwrap());

    // Batch eviction removes rel2 and ignores already-gone rel1.
    assert_eq!(peer.evict_local_wals(&d, &[rel1, rel2]).unwrap(), 1);
    assert!(!d.join(rel2).exists());
    assert!(!peer.syncer.wal_paths().contains(&rel2.to_string()));

    // Running full delete checks twice must NOT rewrite rel1/rel2 back or emit Delete.
    for _ in 0..3 {
        let msgs = peer.detect_missing_in(&d, true);
        assert!(
            msgs.is_empty(),
            "evicted WAL segments must not emit SyncMsg::Delete (got {} msgs)",
            msgs.len()
        );
        assert!(!d.join(rel1).exists(), "evicted WAL must not be rewritten back");
        assert!(!d.join(rel2).exists(), "evicted WAL must not be rewritten back");
    }

    // Active kept segment is unaffected, and out-of-band deletion of it still rewrites back.
    assert!(d.join(rel_keep).exists());
    std::fs::remove_file(d.join(rel_keep)).unwrap();
    assert!(peer.detect_missing_in(&d, true).is_empty());
    assert!(peer.detect_missing_in(&d, true).is_empty());
    assert!(
        d.join(rel_keep).exists(),
        "un-evicted WAL deleted out-of-band is still rewritten back"
    );

    // Non-WAL paths are refused by evict_local_wal.
    std::fs::write(d.join("note.md"), "# keep\n").unwrap();
    assert!(!peer.evict_local_wal(&d, "note.md").unwrap());
    assert!(d.join("note.md").exists());

    std::fs::remove_dir_all(&d).ok();
}
