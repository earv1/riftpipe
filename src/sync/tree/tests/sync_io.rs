use super::*;
use crate::net::mock_pair;

/// A Hello's replies go to the whole swarm, like a Resync answer: a
/// neighbors-only reply can miss an asker that plumtree holds as lazy (see
/// `Outbound`) — the restricted CLI host-restart e2e lost gap edits that way.
#[test]
fn hello_replies_go_to_the_whole_swarm() {
    let d = dir("hello-scope");
    std::fs::write(d.join("a.md"), "# a\n").unwrap();
    let mut peer = TreePeer::new();
    peer.seed(&d);
    let out = peer.authorize_and_apply(MeshMsg::Sync(SyncMsg::Hello { versions: vec![], lww_versions: vec![] }), &d);
    assert!(
        out.swarm.iter().any(|m| matches!(m, MeshMsg::Sync(SyncMsg::TextDelta { path, .. }) if path == "a.md")),
        "the asker's missing doc goes swarm-wide"
    );
    let out = peer.authorize_and_apply(MeshMsg::Sync(SyncMsg::Resync { path: "a.md".into() }), &d);
    assert!(!out.swarm.is_empty(), "a Resync answer reaches whoever asked, anywhere in the swarm");
    std::fs::remove_dir_all(&d).ok();
}

/// A `Hello` naming a tombstoned path draws its `Delete` back, like any other reply: swarm-wide,
/// keyed so several neighbors' Hellos collapse to one re-assert in the outbound queue.
#[test]
fn hello_naming_a_tombstone_gets_the_delete_swarm_wide() {
    let d = dir("hello-tomb");
    std::fs::write(d.join("a.md"), "# a\n").unwrap();
    let mut peer = TreePeer::new();
    peer.seed(&d);
    std::fs::remove_file(d.join("a.md")).unwrap();
    assert!(peer.detect_missing(&d).is_empty(), "needs two checks");
    assert_eq!(peer.detect_missing(&d).len(), 1);

    let out = peer.authorize_and_apply(
        MeshMsg::Sync(SyncMsg::Hello { versions: vec![("a.md".into(), vec![])], lww_versions: vec![] }),
        &d,
    );
    assert_eq!(out.hello, Some(HelloCmp { we_ahead: true, they_ahead: false }));
    let (key, msg) = out.keyed_swarm().next().expect("a reply");
    match msg {
        MeshMsg::Sync(SyncMsg::Delete { path, .. }) => assert_eq!(path, "a.md"),
        _ => panic!("expected a Delete"),
    }
    assert!(key.unwrap().starts_with("del:a.md:"));
    std::fs::remove_dir_all(&d).ok();
}

/// Anti-entropy input: an applied Hello reports which side is ahead, and the
/// reply carries a write the other side never received.
#[test]
fn ae_hello_reports_divergence_and_pulls_the_missing_write() {
    let (da, db) = (dir("ae-open-a"), dir("ae-open-b"));
    let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
    std::fs::write(da.join("x.toml"), "v1").unwrap();
    a.local_change(&da.join("x.toml"), &da).expect("a local write"); // never delivered

    let out = a.authorize_and_apply(b.sign_mesh(b.hello()).unwrap(), &da);
    assert_eq!(out.hello, Some(HelloCmp { we_ahead: true, they_ahead: false }));
    assert_eq!(out.swarm.len(), 1, "a answers b's Hello with the missed write");

    let at_b = b.authorize_and_apply(a.sign_mesh(a.hello()).unwrap(), &db);
    assert_eq!(at_b.hello, Some(HelloCmp { we_ahead: false, they_ahead: true }));

    let generation = b.generation();
    for m in out.swarm {
        b.authorize_and_apply(m, &db);
    }
    assert_eq!(std::fs::read(db.join("x.toml")).unwrap(), b"v1");
    assert!(b.generation() > generation, "the repaired write moves b's generation");
    let again = b.authorize_and_apply(a.sign_mesh(a.hello()).unwrap(), &db);
    assert!(again.hello.expect("a Hello is compared").consistent());

    for d in [&da, &db] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// A merged file whose disk write failed is written on a later message, even
/// a duplicate that merges nothing (and so persists nothing by itself).
#[test]
fn failed_merge_write_is_retried_on_a_later_message() {
    let (da, db) = (dir("wfail-a"), dir("wfail-b"));
    let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
    std::fs::write(da.join("x.toml"), "v1").unwrap();
    let msg = a.local_change(&da.join("x.toml"), &da).expect("a local write");
    let bytes = postcard::to_allocvec(&msg).unwrap();
    std::fs::create_dir_all(db.join("x.toml")).unwrap(); // a dir in the way: the write fails
    b.apply_and_persist(postcard::from_bytes(&bytes).unwrap(), &db);
    assert!(db.join("x.toml").is_dir(), "the write failed");
    std::fs::remove_dir_all(db.join("x.toml")).unwrap();
    b.apply_and_persist(postcard::from_bytes(&bytes).unwrap(), &db); // a duplicate: merges nothing
    assert_eq!(std::fs::read(db.join("x.toml")).unwrap(), b"v1", "the failed write was retried");
    for d in [&da, &db] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// A `remove_file` failure (anything but `NotFound`) is retried before every later apply,
/// mirroring a failed merge write (D10): `seen` and the old (not yet `Deleted`) record are kept
/// in the meantime, so the still-present file is never mistaken for a local re-creation.
#[test]
#[cfg(unix)]
fn failed_remove_is_retried_and_never_recreates() {
    use std::os::unix::fs::PermissionsExt;
    let (da, db) = (dir("rmfail-a"), dir("rmfail-b"));
    let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
    std::fs::create_dir_all(da.join("sub")).unwrap();
    std::fs::write(da.join("sub/x.toml"), "v1").unwrap();
    let msg = a.local_change(&da.join("sub/x.toml"), &da).expect("a local write");
    assert!(b.apply_and_persist(msg, &db).is_empty());
    assert!(db.join("sub/x.toml").exists());

    std::fs::remove_file(da.join("sub/x.toml")).unwrap();
    assert!(a.detect_missing(&da).is_empty());
    let del = a.detect_missing(&da).remove(0);

    std::fs::set_permissions(db.join("sub"), std::fs::Permissions::from_mode(0o555)).unwrap();
    let del_bytes = postcard::to_allocvec(&del).unwrap();
    b.apply_and_persist(del, &db);
    assert!(db.join("sub/x.toml").exists(), "the remove failed (no write permission on the parent dir)");
    let rec = std::fs::read(record_path(&db.join(SYNC_DIR), "sub/x.toml")).unwrap();
    let decoded: DurablePath = postcard::from_bytes(&rec).unwrap();
    assert!(matches!(decoded.kind, DurableKind::Lww { .. }), "the record is kept, not Deleted");
    assert!(
        b.local_change(&db.join("sub/x.toml"), &db).is_none(),
        "seen was kept, so the still-present file doesn't look recreated"
    );

    std::fs::set_permissions(db.join("sub"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let dup: SyncMsg = postcard::from_bytes(&del_bytes).unwrap(); // a duplicate Delete: a no-op by itself
    b.apply_and_persist(dup, &db);
    assert!(!db.join("sub/x.toml").exists(), "the retry removed the file");
    assert!(!db.join("sub").exists(), "pruned");
    let rec = std::fs::read(record_path(&db.join(SYNC_DIR), "sub/x.toml")).unwrap();
    let decoded: DurablePath = postcard::from_bytes(&rec).unwrap();
    assert!(matches!(decoded.kind, DurableKind::Deleted { .. }));

    for d in [&da, &db] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// A delete that failed to remove its file and waits for a retry never removes the file once
/// the user edits it (the edit re-creates it): the retry is dropped.
#[test]
#[cfg(unix)]
fn failed_remove_retry_never_deletes_a_recreated_file() {
    use std::os::unix::fs::PermissionsExt;
    let (da, db) = (dir("rmfail-recreate-a"), dir("rmfail-recreate-b"));
    let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
    std::fs::create_dir_all(da.join("sub")).unwrap();
    std::fs::write(da.join("sub/x.toml"), "v1").unwrap();
    let msg = a.local_change(&da.join("sub/x.toml"), &da).expect("a local write");
    assert!(b.apply_and_persist(msg, &db).is_empty());
    std::fs::remove_file(da.join("sub/x.toml")).unwrap();
    assert!(a.detect_missing(&da).is_empty());
    let del = a.detect_missing(&da).remove(0);
    let del_bytes = postcard::to_allocvec(&del).unwrap();

    std::fs::set_permissions(db.join("sub"), std::fs::Permissions::from_mode(0o555)).unwrap();
    b.apply_and_persist(del, &db);
    assert!(db.join("sub/x.toml").exists(), "the remove failed and waits for a retry");
    std::fs::write(db.join("sub/x.toml"), "v2 by b").unwrap(); // the file itself stays writable
    assert!(b.local_change(&db.join("sub/x.toml"), &db).is_some(), "the edit re-creates it");
    std::fs::set_permissions(db.join("sub"), std::fs::Permissions::from_mode(0o755)).unwrap();

    b.apply_and_persist(postcard::from_bytes(&del_bytes).unwrap(), &db); // any later message
    assert_eq!(std::fs::read(db.join("sub/x.toml")).unwrap(), b"v2 by b", "the retry never ran");
    assert!(!b.syncer.is_tombstoned("sub/x.toml"));
    for d in [&da, &db] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// A failed remove's retry spares an edit saved since that the watcher hasn't reported yet:
/// the changed file is re-created (and pushed), not removed.
#[test]
#[cfg(unix)]
fn failed_remove_retry_spares_an_unreported_edit() {
    use std::os::unix::fs::PermissionsExt;
    let (da, db) = (dir("rmfail-unreported-a"), dir("rmfail-unreported-b"));
    let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
    std::fs::create_dir_all(da.join("sub")).unwrap();
    std::fs::write(da.join("sub/x.toml"), "v1").unwrap();
    let msg = a.local_change(&da.join("sub/x.toml"), &da).expect("a local write");
    assert!(b.apply_and_persist(msg, &db).is_empty());
    std::fs::remove_file(da.join("sub/x.toml")).unwrap();
    assert!(a.detect_missing(&da).is_empty());
    let del = a.detect_missing(&da).remove(0);
    let del_bytes = postcard::to_allocvec(&del).unwrap();

    std::fs::set_permissions(db.join("sub"), std::fs::Permissions::from_mode(0o555)).unwrap();
    b.apply_and_persist(del, &db);
    assert!(db.join("sub/x.toml").exists(), "the remove failed and waits for a retry");
    std::fs::write(db.join("sub/x.toml"), "v2 by b").unwrap(); // saved; no watcher event yet
    std::fs::set_permissions(db.join("sub"), std::fs::Permissions::from_mode(0o755)).unwrap();

    let replies = b.apply_and_persist(postcard::from_bytes(&del_bytes).unwrap(), &db);
    assert_eq!(std::fs::read(db.join("sub/x.toml")).unwrap(), b"v2 by b", "the edit survives the retry");
    assert!(!b.syncer.is_tombstoned("sub/x.toml"));
    assert!(
        replies.iter().any(|m| matches!(m, SyncMsg::Lww { path, .. } if path == "sub/x.toml")),
        "the re-creation is pushed"
    );
    for d in [&da, &db] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// A 128×128 white PNG with `tiles` (tile coords) filled in their colours.
fn png_with(tiles: &[((u32, u32), [u8; 4])]) -> Vec<u8> {
    let mut px = [255u8; 4].repeat(128 * 128);
    for &((tx, ty), c) in tiles {
        for y in ty * 64..(ty + 1) * 64 {
            for x in tx * 64..(tx + 1) * 64 {
                let i = ((y * 128 + x) * 4) as usize;
                px[i..i + 4].copy_from_slice(&c);
            }
        }
    }
    riftpipe_core::file_types::binary::image::encode_rgba(128, 128, &px)
}

fn pixel_at(path: &Path, x: u32, y: u32) -> [u8; 4] {
    let img = riftpipe_core::file_types::binary::image::decode_rgba(&std::fs::read(path).unwrap()).expect("a decodable PNG");
    let i = ((y * img.w + x) * 4) as usize;
    [img.px[i], img.px[i + 1], img.px[i + 2], img.px[i + 3]]
}

/// A `.png` change ships as a tile patch on the strategy channel, and the receiver writes the
/// merged image as a canonical PNG plus its durable record.
#[test]
fn image_change_ships_tiles_and_merge_writes_canonical_png() {
    let (da, db) = (dir("img-ship-a"), dir("img-ship-b"));
    let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
    std::fs::write(da.join("pic.png"), png_with(&[((0, 0), [255, 0, 0, 255])])).unwrap();
    let msg = a.local_change(&da.join("pic.png"), &da).expect("a local image write");
    assert!(matches!(&msg, SyncMsg::StratDelta { path, .. } if path == "pic.png"));
    assert!(b.apply_and_persist(msg, &db).is_empty());
    assert_eq!(pixel_at(&db.join("pic.png"), 10, 10), [255, 0, 0, 255]);
    assert_eq!(pixel_at(&db.join("pic.png"), 70, 70), [255, 255, 255, 255]);
    assert!(record_path(&b.records_dir(&db), "pic.png").exists(), "the record is saved");
    assert!(matches!(b.syncer.durable("pic.png").unwrap().kind, DurableKind::Image { .. }));
    // Undecodable bytes ship nothing.
    std::fs::write(da.join("junk.png"), b"not a png").unwrap();
    assert!(a.local_change(&da.join("junk.png"), &da).is_none());
    for d in [&da, &db] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// An image edit saved on B but not yet scanned survives an arriving tile patch: B observes
/// its disk before merging, so both tiles land and B's edit goes back out.
#[test]
fn unscanned_image_edit_survives_an_arriving_tile_delta() {
    let (da, db) = (dir("img-unscanned-a"), dir("img-unscanned-b"));
    let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
    std::fs::write(da.join("pic.png"), png_with(&[])).unwrap();
    let base = a.local_change(&da.join("pic.png"), &da).unwrap();
    b.apply_and_persist(base, &db);
    std::fs::write(db.join("pic.png"), png_with(&[((1, 1), [0, 0, 255, 255])])).unwrap(); // no scan yet
    std::fs::write(da.join("pic.png"), png_with(&[((0, 0), [255, 0, 0, 255])])).unwrap();
    let red = a.local_change(&da.join("pic.png"), &da).unwrap();
    let replies = b.apply_and_persist(red, &db);
    assert_eq!(pixel_at(&db.join("pic.png"), 10, 10), [255, 0, 0, 255]);
    assert_eq!(pixel_at(&db.join("pic.png"), 70, 70), [0, 0, 255, 255], "B's unscanned edit survives");
    assert!(
        replies.iter().any(|m| matches!(m, SyncMsg::StratDelta { path, .. } if path == "pic.png")),
        "B's edit is pushed"
    );
    for d in [&da, &db] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// An undecodable file saved over a synced PNG is kept: a peer's merge doesn't overwrite
/// it. Once a decodable (but older-based) copy is saved again, the peer's merged tile is
/// kept rather than reverted, and the merged image is written back to disk.
#[test]
fn undecodable_overwrite_is_kept_then_a_stale_save_keeps_merged_tiles() {
    let (da, db) = (dir("img-undecodable-a"), dir("img-undecodable-b"));
    let (mut a, mut b) = (TreePeer::new(), TreePeer::new());
    std::fs::write(da.join("pic.png"), png_with(&[])).unwrap();
    let base = a.local_change(&da.join("pic.png"), &da).unwrap();
    b.apply_and_persist(base, &db);
    std::fs::write(db.join("pic.png"), b"GIF89a not a png").unwrap(); // unscanned
    std::fs::write(da.join("pic.png"), png_with(&[((0, 0), [255, 0, 0, 255])])).unwrap();
    let red = a.local_change(&da.join("pic.png"), &da).unwrap();
    b.apply_and_persist(red, &db);
    assert_eq!(std::fs::read(db.join("pic.png")).unwrap(), b"GIF89a not a png", "the user's file is kept");
    // B saves its old (pre-red) copy plus its own blue tile.
    std::fs::write(db.join("pic.png"), png_with(&[((1, 1), [0, 0, 255, 255])])).unwrap();
    let pushed = b.local_changes(&db.join("pic.png"), &db);
    assert_eq!(pushed.len(), 1, "B's blue tile ships");
    assert_eq!(pixel_at(&db.join("pic.png"), 10, 10), [255, 0, 0, 255], "the merged red tile is written back");
    assert_eq!(pixel_at(&db.join("pic.png"), 70, 70), [0, 0, 255, 255]);
    a.apply_and_persist(pushed.into_iter().next().unwrap(), &da);
    assert_eq!(std::fs::read(da.join("pic.png")).unwrap(), std::fs::read(db.join("pic.png")).unwrap());
    for d in [&da, &db] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// A Hello's `Lww` reply carries its path's coalescing key, so the same reply
/// to several neighbors' Hellos collapses in the outbound queue.
#[test]
fn hello_lww_replies_carry_their_coalescing_key() {
    let (da, db) = (dir("ae-key-a"), dir("ae-key-b"));
    let (mut a, b) = (TreePeer::new(), TreePeer::new());
    std::fs::write(da.join("x.toml"), "v1").unwrap();
    a.local_change(&da.join("x.toml"), &da).expect("a local write");
    std::fs::write(da.join("n.md"), "# n\n").unwrap();
    a.local_change(&da.join("n.md"), &da).expect("a local text write");
    let out = a.authorize_and_apply(b.sign_mesh(b.hello()).unwrap(), &da);
    let keys: Vec<Option<String>> = out.keyed_swarm().map(|(k, _)| k).collect();
    assert_eq!(keys.len(), 2, "both files go back");
    assert!(keys.contains(&Some("lww:x.toml".into())), "the LWW reply is keyed: {keys:?}");
    assert!(keys.contains(&None), "a text delta stays unkeyed: {keys:?}");

    let mut q = riftpipe_core::sync::outqueue::OutQueue::new();
    for _ in 0..3 {
        let out = a.authorize_and_apply(b.sign_mesh(b.hello()).unwrap(), &da);
        for (key, m) in out.keyed_swarm() {
            q.push(riftpipe_core::sync::outqueue::Scope::Swarm, key, &m);
        }
    }
    assert_eq!(q.coalesced(), 2, "three identical LWW replies leave one queued");
    for d in [&da, &db] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// On a restricted board the Hello travels sealed and is still compared; the
/// sealed reply repairs the missed write; an unsealed Hello is never compared.
#[test]
fn ae_hello_is_sealed_and_compared_on_a_restricted_board() {
    let (mut founder, df, mut member, dm, _revokee, dc) = restricted_board("ae");
    std::fs::write(dm.join("m.bin"), "v1").unwrap();
    member.local_change(&dm.join("m.bin"), &dm).expect("a local write");
    std::fs::write(dm.join("m.bin"), "v2").unwrap();
    member.local_change(&dm.join("m.bin"), &dm).expect("a local change"); // the founder misses both

    let member_hello = member.sign_mesh(member.hello()).expect("a wrapped member seals");
    assert!(matches!(member_hello, MeshMsg::Sealed(_)));
    let at_founder = founder.authorize_and_apply(member_hello, &df);
    assert!(at_founder.hello.expect("a sealed Hello is compared").they_ahead);

    let founder_hello = founder.sign_mesh(founder.hello()).expect("the founder seals");
    let at_member = member.authorize_and_apply(founder_hello, &dm);
    assert!(at_member.hello.expect("a sealed Hello is compared").we_ahead);
    assert!(at_member.swarm.iter().any(|m| matches!(m, MeshMsg::Sealed(_))), "the repair goes out sealed");

    for m in at_member.swarm {
        founder.authorize_and_apply(m, &df);
    }
    assert_eq!(std::fs::read(df.join("m.bin")).unwrap(), b"v2", "the missed write reaches the founder");

    let member_key = DeviceKey::from_seed(&[2u8; 32]);
    let unsealed = MeshMsg::SignedSync(member_key.sign_write(postcard::to_allocvec(&member.hello()).unwrap()));
    assert_eq!(founder.authorize_and_apply(unsealed, &df).hello, None, "an unsealed Hello is dropped unread");

    for d in [&df, &dm, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
}

#[test]
fn open_peer_ignores_sealed_content() {
    use riftpipe_core::security::epoch::SealedMsg;
    let d = dir("open-sealed");
    let mut peer = TreePeer::new();
    let out = peer.authorize_and_apply(MeshMsg::Sealed(SealedMsg { seq: 1, id: [0; 8], body: vec![1] }), &d);
    assert!(out.swarm.is_empty());
    assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0, "nothing persisted");
    std::fs::remove_dir_all(&d).ok();
}

/// Open mode (the default — no identity, `LinkEditor`) is unchanged:
/// plain unsigned writes still apply, so the shipped kanban flow keeps working.
#[test]
fn open_mode_still_accepts_unsigned_writes() {
    let d = dir("open");
    let mut peer = TreePeer::new(); // no identity
    let plain = MeshMsg::Sync(SyncMsg::Lww { path: "open.bin".into(), version: 1000, bytes: b"z".to_vec() });
    peer.authorize_and_apply(plain, &d);
    assert_eq!(std::fs::read(d.join("open.bin")).unwrap(), b"z", "open mode applies unsigned writes");
    std::fs::remove_dir_all(&d).ok();
}

/// Drive two crossed TreePeers over a mock link: feed `feed` (paths
/// relative to `da`) to A as watcher events, run both sessions until
/// `settled()` holds, keep pumping briefly so in-flight messages land, then
/// tear down by dropping A's send half — B's `source.recv()` sees the
/// close and its `run()` returns (the session-end path under test).
async fn converge(da: &Path, db: &Path, feed: &[&str], settled: impl Fn() -> bool) {
    let (la, lb) = mock_pair();
    let (mut sink_a, mut source_a) = la.into_halves();
    let (mut sink_b, mut source_b) = lb.into_halves();

    let (tx_a, mut rx_a) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (_tx_b, mut rx_b) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    for f in feed {
        tx_a.send(da.join(f)).unwrap();
    }

    let db_owned = db.to_path_buf();
    let b_task = tokio::spawn(async move {
        let mut pb = TreePeer::new();
        run(&mut pb, &mut rx_b, false, &mut sink_b, &mut source_b, &db_owned)
            .await
            .expect("B's session ends cleanly when A hangs up");
    });

    {
        let mut pa = TreePeer::new();
        let run_a = run(&mut pa, &mut rx_a, false, &mut sink_a, &mut source_a, da);
        tokio::pin!(run_a);
        loop {
            tokio::select! {
                r = &mut run_a => panic!("A's session ended early: {r:?}"),
                _ = sleep(Duration::from_millis(20)) => {
                    if settled() {
                        break;
                    }
                }
            }
        }
        // Settled — keep both sides pumping a little longer so anything
        // still in flight (e.g. a wrongly-pushed dotfile) would land and
        // be caught by the assertions.
        tokio::select! {
            r = &mut run_a => panic!("A's session ended early: {r:?}"),
            _ = sleep(Duration::from_millis(300)) => {}
        }
    } // run_a dropped here, releasing the borrow on sink_a
    drop(sink_a); // close B's source → B's run() returns
    b_task.await.unwrap();
}

fn at_lines(text: &str) -> usize {
    text.lines().filter(|l| l.starts_with('@')).count()
}

/// Session agents (also the WAL writer ids, which stay in a log forever) are 64-bit random:
/// a collision between two sessions' ids would be an accidental equivocation.
#[test]
fn session_writer_ids_are_64_bit() {
    let mut p = TreePeer::new();
    let Some(SyncMsg::WalFrames { frames, .. }) = p.syncer.local_wal("x.wal", &["a"]) else {
        panic!("expected WalFrames")
    };
    let w = &frames[0].writer;
    assert_eq!(w.len(), 17, "n + 16 hex digits: {w}");
    assert!(w.starts_with('n') && w[1..].bytes().all(|b| b.is_ascii_hexdigit()));
}

#[test]
fn wal_raw_lines_are_framed_and_rewritten() {
    let d = dir("wal-raw");
    let f = d.join("log.wal");
    std::fs::write(&f, "a\nb\n").unwrap();
    let mut p = TreePeer::new();
    let Some(SyncMsg::WalFrames { frames, .. }) = p.local_change(&f, &d) else {
        panic!("expected WalFrames")
    };
    assert_eq!(frames.len(), 2);
    let text = std::fs::read_to_string(&f).unwrap();
    assert_eq!(at_lines(&text), 2, "both raw lines framed: {text:?}");
    assert!(text.lines().all(|l| l.starts_with('@')), "no raw line left: {text:?}");
    assert!(p.local_change(&f, &d).is_none(), "the rewrite is not a new local change");
    assert!(!record_path(&d.join(SYNC_DIR), "log.wal").exists(), "a .wal log keeps no record");
    std::fs::remove_dir_all(&d).ok();
}

#[test]
fn wal_merge_keeps_unreported_local_appends() {
    let (da, db) = (dir("wal-merge-a"), dir("wal-merge-b"));
    std::fs::write(da.join("log.wal"), "x\n").unwrap();
    let mut a = TreePeer::new();
    let a_msg = a.local_change(&da.join("log.wal"), &da).expect("A frames x");

    let mut b = TreePeer::new();
    b.seed(&db);
    std::fs::write(db.join("log.wal"), "y\n").unwrap(); // appended, not yet reported
    let replies = b.apply_and_persist(a_msg, &db);
    let sent_y = replies.iter().any(|m| match m {
        SyncMsg::WalFrames { frames, .. } => frames.iter().any(|f| f.payload == b"y"),
        _ => false,
    });
    assert!(sent_y, "the unreported append is framed and sent, not overwritten");
    let text = std::fs::read_to_string(db.join("log.wal")).unwrap();
    assert_eq!(at_lines(&text), 2, "x and y: {text:?}");
    assert!(text.lines().any(|l| l.ends_with(" x")) && text.lines().any(|l| l.ends_with(" y")));
    std::fs::remove_dir_all(&da).ok();
    std::fs::remove_dir_all(&db).ok();
}

#[test]
fn wal_file_deleted_is_rewritten_not_tombstoned() {
    let d = dir("wal-del");
    let f = d.join("log.wal");
    std::fs::write(&f, "one\n").unwrap();
    let mut p = TreePeer::new();
    p.seed(&d);
    std::fs::remove_file(&f).unwrap();
    assert!(p.detect_missing(&d).is_empty());
    assert!(p.detect_missing(&d).is_empty(), "no Delete for a .wal log");
    let text = std::fs::read_to_string(&f).expect("rewritten from the synced frames");
    assert_eq!(at_lines(&text), 1);
    assert!(!p.syncer.is_tombstoned("log.wal"));
    std::fs::remove_dir_all(&d).ok();
}

#[test]
fn wal_seed_drops_old_records() {
    let d = dir("wal-rec");
    let records = d.join(SYNC_DIR);
    std::fs::create_dir_all(&records).unwrap();
    let rec = DurablePath { path: "log.wal".into(), kind: DurableKind::Lww { version: 1 }, disk: [0; 32] };
    let rp = record_path(&records, "log.wal");
    std::fs::write(&rp, postcard::to_allocvec(&rec).unwrap()).unwrap();
    std::fs::write(d.join("log.wal"), "z\n").unwrap();
    let mut p = TreePeer::new();
    p.seed(&d);
    assert!(!rp.exists(), "a pre-v7 record for a .wal path is dropped");
    assert_eq!(p.syncer.wal_entries("log.wal").len(), 1);
    std::fs::remove_dir_all(&d).ok();
}

#[test]
fn restricted_board_seals_wal_frames() {
    let (mut founder, df, member, dm, revokee, dc) = restricted_board("walauth");
    let mut author = Syncer::new("m");
    let msg = author.local_wal("log.wal", &["v"]).unwrap();
    let sealed = member.sign_mesh(msg).expect("a wrapped member seals");
    assert!(matches!(sealed, MeshMsg::Sealed(_)));
    founder.authorize_and_apply(sealed, &df);
    let text = std::fs::read_to_string(df.join("log.wal")).expect("sealed WAL frames persisted");
    assert!(text.lines().any(|l| l.ends_with(" v")), "{text:?}");

    let other = author.local_wal("other.wal", &["w"]).unwrap();
    let other_bytes = postcard::to_allocvec(&other).unwrap();
    let member_key = DeviceKey::from_seed(&[2u8; 32]);
    founder.authorize_and_apply(MeshMsg::SignedSync(member_key.sign_write(other_bytes)), &df);
    founder.authorize_and_apply(MeshMsg::Sync(other), &df);
    assert!(!df.join("other.wal").exists(), "unsealed or unsigned WAL frames dropped on a restricted board");

    let out = founder.revoke_device(DeviceKey::from_seed(&[3u8; 32]).id(), &df);
    assert!(out.iter().any(|m| matches!(m, MeshMsg::Epoch(_))), "revoke rotates the epoch");
    let evil = author.local_wal("evil.wal", &["z"]).unwrap();
    let evil = revokee.sign_mesh(evil).expect("still holds epoch 1");
    founder.authorize_and_apply(evil, &df);
    assert!(!df.join("evil.wal").exists(), "a revoked member's sealed WAL frames are rejected");
    for d in [&df, &dm, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
}

#[tokio::test]
async fn two_peers_converge_wal() {
    let da = dir("conv-wal-a");
    let db = dir("conv-wal-b");
    std::fs::write(da.join("log.wal"), "from a\n").unwrap();
    std::fs::write(db.join("log.wal"), "from b\n").unwrap();
    let (fa, fb) = (da.join("log.wal"), db.join("log.wal"));
    let settled = || {
        let (Ok(a), Ok(b)) = (std::fs::read_to_string(&fa), std::fs::read_to_string(&fb)) else {
            return false;
        };
        a == b && at_lines(&a) == 2 && a.lines().all(|l| l.starts_with('@'))
    };
    timeout(Duration::from_secs(15), converge(&da, &db, &["log.wal"], settled))
        .await
        .expect("WAL sync timed out");
    std::fs::remove_dir_all(&da).ok();
    std::fs::remove_dir_all(&db).ok();
}

#[tokio::test]
async fn two_peers_converge_text_and_lww() {
    let da = dir("conv-a");
    let db = dir("conv-b");
    std::fs::create_dir_all(da.join("tickets/tk_1")).unwrap();
    std::fs::write(da.join("tickets/tk_1/card.md"), "# card one\n\nbody\n").unwrap();
    std::fs::write(da.join("tickets/tk_1/meta.toml"), "column = \"Todo\"\nposition = 0\n").unwrap();

    let (cb, mb) = (db.join("tickets/tk_1/card.md"), db.join("tickets/tk_1/meta.toml"));
    timeout(
        Duration::from_secs(15),
        converge(
            &da,
            &db,
            &["tickets/tk_1/card.md", "tickets/tk_1/meta.toml"],
            || cb.is_file() && mb.is_file(),
        ),
    )
    .await
    .expect("tree sync timed out");

    assert_eq!(
        std::fs::read(db.join("tickets/tk_1/card.md")).unwrap(),
        b"# card one\n\nbody\n",
        "text file arrives byte-identical via the CRDT path",
    );
    assert_eq!(
        std::fs::read(db.join("tickets/tk_1/meta.toml")).unwrap(),
        b"column = \"Todo\"\nposition = 0\n",
        "structural file arrives via LWW",
    );
    std::fs::remove_dir_all(&da).ok();
    std::fs::remove_dir_all(&db).ok();
}

/// A local delete detected by the 1 s tick in `run` (stat'ing the path the watcher named)
/// propagates over the link: the file is removed, the emptied directory pruned, and nothing
/// comes back.
#[tokio::test]
async fn delete_propagates_over_a_link() {
    let da = dir("delete-link-a");
    let db = dir("delete-link-b");
    std::fs::create_dir_all(da.join("tickets/tk_1")).unwrap();
    std::fs::write(da.join("tickets/tk_1/card.md"), "# doomed\n").unwrap();
    std::fs::write(da.join("tickets/tk_1/meta.toml"), "column = \"Todo\"\n").unwrap();
    std::fs::write(da.join("keep.md"), "# keep\n").unwrap();

    let (la, lb) = mock_pair();
    let (mut sink_a, mut source_a) = la.into_halves();
    let (mut sink_b, mut source_b) = lb.into_halves();
    let (tx_a, mut rx_a) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    for f in ["tickets/tk_1/card.md", "tickets/tk_1/meta.toml", "keep.md"] {
        tx_a.send(da.join(f)).unwrap();
    }
    let (_tx_b, mut rx_b) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();

    let db_owned = db.to_path_buf();
    let b_task = tokio::spawn(async move {
        let mut pb = TreePeer::new();
        run(&mut pb, &mut rx_b, false, &mut sink_b, &mut source_b, &db_owned)
            .await
            .expect("B's session ends cleanly when A hangs up");
    });

    let (cb, mb, kb) = (db.join("tickets/tk_1/card.md"), db.join("tickets/tk_1/meta.toml"), db.join("keep.md"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    {
        let mut pa = TreePeer::new();
        let run_a = run(&mut pa, &mut rx_a, false, &mut sink_a, &mut source_a, &da);
        tokio::pin!(run_a);
        loop {
            assert!(tokio::time::Instant::now() < deadline, "tree sync timed out waiting for the files");
            tokio::select! {
                r = &mut run_a => panic!("A's session ended early: {r:?}"),
                _ = sleep(Duration::from_millis(20)) => {
                    if cb.is_file() && mb.is_file() && kb.is_file() {
                        break;
                    }
                }
            }
        }
        std::fs::remove_dir_all(da.join("tickets/tk_1")).unwrap();
        tx_a.send(da.join("tickets/tk_1")).unwrap(); // what the watcher reports for a removed dir
        loop {
            assert!(tokio::time::Instant::now() < deadline, "the delete never synced");
            tokio::select! {
                r = &mut run_a => panic!("A's session ended early: {r:?}"),
                _ = sleep(Duration::from_millis(20)) => {
                    if !cb.exists() && !mb.exists() {
                        break;
                    }
                }
            }
        }
        // Settled — keep pumping a little longer so anything still in flight would land.
        tokio::select! {
            r = &mut run_a => panic!("A's session ended early: {r:?}"),
            _ = sleep(Duration::from_millis(300)) => {}
        }
    } // run_a dropped here, releasing the borrow on sink_a
    drop(sink_a); // close B's source → B's run() returns
    b_task.await.unwrap();

    assert!(kb.exists(), "an unrelated file is untouched");
    assert!(!db.join("tickets/tk_1").exists(), "the emptied directory is pruned");
    assert!(!da.join("tickets/tk_1/card.md").exists(), "nothing came back to A");
    std::fs::remove_dir_all(&da).ok();
    std::fs::remove_dir_all(&db).ok();
}

/// tk_d089f7cd step 1, end to end with the real watcher and no rescan in the window (the safety
/// net is minutes away): a new ticket, an edited card, a renamed ticket directory and a deleted
/// comment on A each reach B, reading only what changed.
#[tokio::test]
async fn watcher_driven_create_edit_rename_delete_sync_without_a_rescan() {
    let da = ticket_board("watched-run-a", 5);
    let db = dir("watched-run-b");
    let (watcher, mut rx_a) = watch(&da);
    let _watcher = watcher.expect("watcher starts");
    let (la, lb) = mock_pair();
    let (mut sink_a, mut source_a) = la.into_halves();
    let (mut sink_b, mut source_b) = lb.into_halves();
    let (_tx_b, mut rx_b) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let db_owned = db.to_path_buf();
    let b_task = tokio::spawn(async move {
        let mut pb = TreePeer::new();
        run(&mut pb, &mut rx_b, false, &mut sink_b, &mut source_b, &db_owned)
            .await
            .expect("B's session ends cleanly when A hangs up");
    });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let comment = "comments/1700000000000__a.md";
    let mut pa = TreePeer::new();
    {
        let run_a = run(&mut pa, &mut rx_a, false, &mut sink_a, &mut source_a, &da);
        tokio::pin!(run_a);
        macro_rules! pump_until {
            ($what:expr, $done:expr) => {
                loop {
                    assert!(tokio::time::Instant::now() < deadline, "{} never synced", $what);
                    tokio::select! {
                        r = &mut run_a => panic!("A's session ended early: {r:?}"),
                        _ = sleep(Duration::from_millis(20)) => if $done { break },
                    }
                }
            };
        }
        pump_until!("the seed", db.join("tickets/tk_4/card.md").is_file());

        std::fs::create_dir_all(da.join("tickets/tk_new/comments")).unwrap();
        std::fs::write(da.join("tickets/tk_new/card.md"), "# new\n").unwrap();
        std::fs::write(da.join("tickets/tk_new/row.toml"), "column = \"Todo\"\n").unwrap();
        pump_until!(
            "the new ticket",
            std::fs::read(db.join("tickets/tk_new/card.md")).ok().as_deref() == Some(b"# new\n".as_slice())
                && db.join("tickets/tk_new/row.toml").is_file()
        );

        std::fs::write(da.join("tickets/tk_0/card.md"), "# card 0 edited\n").unwrap();
        pump_until!(
            "the edit",
            std::fs::read_to_string(db.join("tickets/tk_0/card.md")).ok().as_deref() == Some("# card 0 edited\n")
        );

        std::fs::rename(da.join("tickets/tk_1"), da.join("tickets/tk_moved")).unwrap();
        pump_until!(
            "the rename",
            db.join("tickets/tk_moved").join(comment).is_file() && !db.join("tickets/tk_1").exists()
        );

        std::fs::remove_file(da.join("tickets/tk_2").join(comment)).unwrap();
        pump_until!("the delete", !db.join("tickets/tk_2").join(comment).exists());
    }
    drop(sink_a);
    b_task.await.unwrap();
    assert!(db.join("tickets/tk_2/card.md").is_file(), "the rest of tk_2 stays");
    assert!(pa.scanned_files() < 15, "no full rescan ({} files read)", pa.scanned_files());
    std::fs::remove_dir_all(&da).ok();
    std::fs::remove_dir_all(&db).ok();
}

/// Files that exist BEFORE the session starts — no watcher events, no poll
/// — must still transfer: `run` seeds the syncer from disk so the hello
/// handshake advertises them. (The bug this pins: a native mesh host whose
/// tree predates `connect --accept` broadcast an empty full_state.)
#[tokio::test]
async fn preexisting_files_sync_with_no_watcher_events() {
    let da = dir("seed-a");
    let db = dir("seed-b");
    std::fs::create_dir_all(da.join("tickets/tk_9")).unwrap();
    std::fs::write(da.join("tickets/tk_9/card.md"), "# was here first\n").unwrap();
    std::fs::write(da.join("tickets/tk_9/meta.toml"), "column = \"Done\"\n").unwrap();

    let (cb, mb) = (db.join("tickets/tk_9/card.md"), db.join("tickets/tk_9/meta.toml"));
    timeout(
        Duration::from_secs(15),
        converge(&da, &db, &[], || cb.is_file() && mb.is_file()), // NO fed events
    )
    .await
    .expect("pre-existing tree must sync via the seeded handshake");

    assert_eq!(std::fs::read(cb).unwrap(), b"# was here first\n");
    assert_eq!(std::fs::read(mb).unwrap(), b"column = \"Done\"\n");
    std::fs::remove_dir_all(&da).ok();
    std::fs::remove_dir_all(&db).ok();
}

#[tokio::test]
async fn dot_paths_never_sync() {
    let da = dir("dot-a");
    let db = dir("dot-b");
    std::fs::create_dir_all(da.join("tickets")).unwrap();
    std::fs::write(da.join(".site"), "site-a\n").unwrap();
    std::fs::write(da.join("tickets/.hidden"), "shh\n").unwrap();
    // riftpipe's own machine-local files, e.g. the peer lock and the auth state snapshot.
    let lock_name = crate::sync::control::PEER_LOCK_FILE;
    std::fs::write(da.join(lock_name), "A's local lock\n").unwrap();
    std::fs::write(da.join(crate::sync::control::STATE_FILE), "{}\n").unwrap();
    std::fs::write(da.join(crate::security::secrets::ENDPOINT_KEY_FILE), "00".repeat(32)).unwrap();
    std::fs::write(da.join(crate::sync::status::SYNC_FILE), "{}\n").unwrap();
    // A normal sentinel file: once it lands on B, A's whole batch (which
    // included the dot-paths) has been processed.
    std::fs::write(da.join("board.md"), "# Board\n\n- Todo\n").unwrap();

    let sentinel = db.join("board.md");
    timeout(
        Duration::from_secs(15),
        converge(
            &da,
            &db,
            &[".site", "tickets/.hidden", ".riftpipe-peer.lock", ".riftpipe-auth.json", ".riftpipe-endpoint", ".riftpipe-sync.json", "board.md"],
            || sentinel.is_file(),
        ),
    )
    .await
    .expect("tree sync timed out");

    assert!(!db.join(".site").exists(), "top-level .site must never sync");
    assert!(!db.join("tickets/.hidden").exists(), "nested dotfile must never sync");
    assert_eq!(std::fs::read(db.join(lock_name)).unwrap(), b"", "B creates its own lock without syncing A's");
    assert!(!db.join(".riftpipe-auth.json").exists(), "the auth snapshot must never sync");
    assert!(!db.join(".riftpipe-endpoint").exists(), "a joiner's endpoint key must never sync");
    assert!(!db.join(".riftpipe-sync.json").exists(), "the sync file must never sync");
    std::fs::remove_dir_all(&da).ok();
    std::fs::remove_dir_all(&db).ok();
}

/// A restarted peer's `seed` restores durable records before priming disk,
/// so history and LWW versions survive the restart instead of being
/// re-stamped as fresh (the bug step 2's `restore` fixes).
#[test]
fn restart_resumes_history_and_keeps_lww_versions() {
    let d = dir("restart-resume");
    std::fs::write(d.join("a.md"), "# one\n").unwrap();
    std::fs::write(d.join("m.toml"), "x = 1\n").unwrap();

    let mut p1 = TreePeer::new();
    p1.seed(&d);
    let rec_count = std::fs::read_dir(d.join(SYNC_DIR))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("rec"))
        .count();
    assert_eq!(rec_count, 2, "one durable record per path");

    let state1 = p1.full_state();
    let origin1 = text_origin(&state1, "a.md");
    let version1 = lww_version(&state1, "m.toml");
    drop(p1);

    let mut p2 = TreePeer::new();
    p2.seed(&d);
    let state2 = p2.full_state();
    assert_eq!(text_origin(&state2, "a.md"), origin1, "restart keeps the same CRDT origin");
    assert_eq!(lww_version(&state2, "m.toml"), version1, "restart keeps the same LWW version");

    assert!(
        p2.local_change(&d.join("a.md"), &d).is_none(),
        "unchanged file after seed is in `seen`, not re-pushed"
    );
    std::fs::remove_dir_all(&d).ok();
}

#[test]
fn single_file_target_syncs_md_and_ignores_siblings() {
    use crate::sync::layout::{ContentTarget, StateLayout};

    let parent_a = dir("sf-md-a");
    let state_a = dir("sf-md-state-a");
    let parent_b = dir("sf-md-b");
    let state_b = dir("sf-md-state-b");

    let target_a = ContentTarget::File(parent_a.join("notes.md")).validate_and_prepare().unwrap();
    let target_b = ContentTarget::File(parent_b.join("notes.md")).validate_and_prepare().unwrap();
    let root_a = target_a.content_root().to_path_buf();
    let root_b = target_b.content_root().to_path_buf();

    std::fs::write(root_a.join("notes.md"), "hello world\n").unwrap();
    std::fs::write(root_a.join("sibling.md"), "do not sync\n").unwrap();
    std::fs::write(root_b.join("untouched.txt"), "stay here\n").unwrap();

    let mut a = TreePeer::new();
    a.set_layout(StateLayout::external(target_a, state_a.clone()));
    a.seed(&root_a);

    let mut b = TreePeer::new();
    b.set_layout(StateLayout::external(target_b, state_b.clone()));
    b.seed(&root_b);

    // Full state from A contains only notes.md, never sibling.md.
    let state = a.full_state();
    assert!(
        state.iter().all(|m| m.path().is_none_or(|p| p == "notes.md")),
        "only notes.md should be emitted"
    );
    for msg in state {
        b.apply_and_persist(msg, &root_b);
    }

    assert_eq!(std::fs::read_to_string(root_b.join("notes.md")).unwrap(), "hello world\n");
    assert!(!root_b.join("sibling.md").exists());

    // Delete target file on A -> tombstone propagates to B, parent_b stays intact, no dotfiles!
    std::fs::remove_file(root_a.join("notes.md")).unwrap();
    assert!(a.detect_missing(&root_a).is_empty(), "first miss is grace window");
    let deletes = a.detect_missing(&root_a);
    assert!(!deletes.is_empty(), "second miss emits tombstone");
    for msg in deletes {
        b.apply_and_persist(msg, &root_b);
    }
    assert!(!root_b.join("notes.md").exists());
    assert!(root_b.is_dir(), "parent directory must not be pruned");

    // Verify strictly the expected entries (zero dotfiles) in both parent directories.
    let mut entries_a: Vec<String> = std::fs::read_dir(&root_a)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries_a.sort();
    assert_eq!(entries_a, vec!["sibling.md".to_string()]);

    let mut entries_b: Vec<String> = std::fs::read_dir(&root_b)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries_b.sort();
    assert_eq!(entries_b, vec!["untouched.txt".to_string()]);

    for d in [&parent_a, &state_a, &parent_b, &state_b] {
        std::fs::remove_dir_all(d).ok();
    }
}

#[test]
fn single_file_target_syncs_wal_and_binary_lww() {
    use crate::sync::layout::{ContentTarget, StateLayout};

    // 1. WAL single-file target.
    let parent_a = dir("sf-wal-a");
    let state_a = dir("sf-wal-sa");
    let parent_b = dir("sf-wal-b");
    let state_b = dir("sf-wal-sb");

    let target_a = ContentTarget::File(parent_a.join("events.wal")).validate_and_prepare().unwrap();
    let target_b = ContentTarget::File(parent_b.join("events.wal")).validate_and_prepare().unwrap();
    let root_a = target_a.content_root().to_path_buf();
    let root_b = target_b.content_root().to_path_buf();

    std::fs::write(root_a.join("events.wal"), "line-1\n").unwrap();
    std::fs::write(root_a.join("other.wal"), "ignored\n").unwrap();

    let mut a = TreePeer::new();
    a.set_layout(StateLayout::external(target_a, state_a.clone()));
    a.seed(&root_a);

    let mut b = TreePeer::new();
    b.set_layout(StateLayout::external(target_b, state_b.clone()));
    b.seed(&root_b);

    for msg in a.full_state() {
        b.apply_and_persist(msg, &root_b);
    }
    let b_wal = std::fs::read_to_string(root_b.join("events.wal")).unwrap();
    assert!(b_wal.contains("line-1"), "got {b_wal:?}");
    assert!(!root_b.join("other.wal").exists());

    // 2. Binary LWW single-file target.
    let bin_a = dir("sf-bin-a");
    let bin_sa = dir("sf-bin-sa");
    let bin_b = dir("sf-bin-b");
    let bin_sb = dir("sf-bin-sb");

    let t_ba = ContentTarget::File(bin_a.join("blob.bin")).validate_and_prepare().unwrap();
    let t_bb = ContentTarget::File(bin_b.join("blob.bin")).validate_and_prepare().unwrap();
    let r_ba = t_ba.content_root().to_path_buf();
    let r_bb = t_bb.content_root().to_path_buf();

    let payload = vec![0xde, 0xad, 0xbe, 0xef, 0x00, 0x42];
    std::fs::write(r_ba.join("blob.bin"), &payload).unwrap();
    std::fs::write(r_ba.join("extra.bin"), b"nope").unwrap();

    let mut pa = TreePeer::new();
    pa.set_layout(StateLayout::external(t_ba, bin_sa.clone()));
    pa.seed(&r_ba);

    let mut pb = TreePeer::new();
    pb.set_layout(StateLayout::external(t_bb, bin_sb.clone()));
    pb.seed(&r_bb);

    for msg in pa.full_state() {
        pb.apply_and_persist(msg, &r_bb);
    }
    assert_eq!(std::fs::read(r_bb.join("blob.bin")).unwrap(), payload);
    assert!(!r_bb.join("extra.bin").exists());

    for d in [&parent_a, &state_a, &parent_b, &state_b, &bin_a, &bin_sa, &bin_b, &bin_sb] {
        std::fs::remove_dir_all(d).ok();
    }
}

#[test]
fn single_file_target_rejects_foreign_remote_paths() {
    use crate::sync::layout::{ContentTarget, StateLayout};

    let parent = dir("sf-reject");
    let state = dir("sf-reject-state");
    let target = ContentTarget::File(parent.join("notes.md")).validate_and_prepare().unwrap();
    let root = target.content_root().to_path_buf();
    std::fs::write(root.join("notes.md"), "ok\n").unwrap();

    let mut peer = TreePeer::new();
    peer.set_layout(StateLayout::external(target, state.clone()));
    peer.seed(&root);

    let mut remote = Syncer::new("evil");
    let foreign_md = remote.local_text("other.md", "bad").unwrap();
    let foreign_lww = remote.local_lww("sub/evil.txt", b"bad".to_vec(), 100);
    let foreign_wal = remote.local_wal("evil.wal", &["bad"]).unwrap();

    assert!(peer.apply_and_persist(foreign_md, &root).is_empty());
    assert!(peer.apply_and_persist(foreign_lww, &root).is_empty());
    assert!(peer.apply_and_persist(foreign_wal, &root).is_empty());

    assert!(!root.join("other.md").exists());
    assert!(!root.join("sub").exists());
    assert!(!root.join("evil.wal").exists());
    assert_eq!(std::fs::read_to_string(root.join("notes.md")).unwrap(), "ok\n");

    std::fs::remove_dir_all(&parent).ok();
    std::fs::remove_dir_all(&state).ok();
}

#[tokio::test]
async fn single_file_target_atomic_rename_triggers_watch_target() {
    use crate::sync::layout::ContentTarget;
    use crate::sync::tree::watch_target;

    let parent = dir("sf-watch");
    let target = ContentTarget::File(parent.join("notes.md")).validate_and_prepare().unwrap();
    let root = target.content_root().to_path_buf();
    let exact = root.join("notes.md");
    std::fs::write(&exact, "v1\n").unwrap();

    let (watcher, mut rx) = watch_target(&target);
    let _watcher = watcher.expect("watcher should start on temp dir");

    // Touch an unrelated sibling first — must NOT trigger an event.
    std::fs::write(root.join("sibling.md"), "noise\n").unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    while let Ok(p) = rx.try_recv() {
        assert_eq!(p, exact, "sibling file must never be emitted by watch_target");
    }

    // Simulate an atomic editor save: write temp file in parent, then rename onto notes.md.
    let tmp = root.join(".notes.md.tmp");
    std::fs::write(&tmp, "v2 atomic\n").unwrap();
    std::fs::rename(&tmp, &exact).unwrap();

    let got = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
        .await
        .expect("watch_target should deliver event after atomic rename")
        .expect("watch channel open");
    assert_eq!(got, exact);

    std::fs::remove_dir_all(&parent).ok();
}

/// Regression test for the metadata-vs-read TOCTOU race in `local_changes`:
/// when a non-atomic `std::fs::write` grows a binary file past `large_file_threshold()`
/// between `std::fs::metadata()` and `std::fs::read()`, `TreePeer` must never emit an
/// over-threshold inline `SyncMsg::Lww` (nor poison `seen` with its hash so a subsequent
/// blob pass is skipped).
#[test]
fn large_file_concurrent_write_never_emits_over_threshold_lww_or_skips_blob() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    let d = dir("large-file-toctou");
    let path = d.join("payload.bin");
    let threshold: u64 = 64 * 1024;
    let payload_len = 512 * 1024;
    let make_payload = move |seed: u8| -> Vec<u8> {
        (0..payload_len)
            .map(|i| seed.wrapping_add((i as u8).wrapping_mul(31)))
            .collect()
    };

    let mut peer = TreePeer::new();
    peer.set_large_file_threshold(threshold);

    let stop = Arc::new(AtomicBool::new(false));
    let stop_w = Arc::clone(&stop);
    let path_w = path.clone();
    let writer = std::thread::spawn(move || {
        let mut last = Vec::new();
        for round in 1u8..=40 {
            last = make_payload(round);
            std::fs::write(&path_w, &last).unwrap();
        }
        stop_w.store(true, Ordering::Release);
        last
    });

    while !stop.load(Ordering::Acquire) {
        for msg in peer.local_changes(&path, &d) {
            if let SyncMsg::Lww { bytes, .. } = msg {
                assert!(
                    bytes.len() as u64 <= threshold,
                    "emitted over-threshold inline Lww ({} bytes > {threshold})",
                    bytes.len()
                );
            }
        }
    }
    let final_bytes = writer.join().unwrap();

    for msg in peer.local_changes(&path, &d) {
        if let SyncMsg::Lww { bytes, .. } = msg {
            assert!(
                bytes.len() as u64 <= threshold,
                "final pass emitted over-threshold inline Lww ({} bytes > {threshold})",
                bytes.len()
            );
        }
    }

    let expected_hash = *blake3::hash(&final_bytes).as_bytes();
    let (_, manifest) = peer
        .active_blob_manifests()
        .get("payload.bin")
        .expect("final over-threshold file must be tracked as a BlobManifest");
    assert_eq!(manifest.total_len, final_bytes.len() as u64);
    assert_eq!(manifest.file_hash, expected_hash);

    std::fs::remove_dir_all(&d).ok();
}
