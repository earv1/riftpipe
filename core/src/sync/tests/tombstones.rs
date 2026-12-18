use std::collections::BTreeMap;

use crate::file_types::text::EgWalkerText;
use crate::sync::recovery::{DraftTextInput, TextDraft, VisibleBase};
use crate::sync::syncer::{MAX_RESYNC_REQUESTS, RESYNC_FAILURES_PER_RETRY};
use crate::sync::*;

use super::{delete_ids, dup, msg_origin, sync};

// ---- tree deletes (tombstones) ----

fn text_of(s: &Syncer, path: &str) -> Option<String> {
    s.docs.get(path).map(|d| d.content())
}

/// Epidemic delivery: every message reaches every peer but its sender; every reply is
/// flooded the same way. Returns the number of messages delivered.
fn flood(peers: &mut [Syncer], from: usize, msgs: Vec<SyncMsg>) -> usize {
    let mut queue: std::collections::VecDeque<(usize, SyncMsg)> =
        msgs.into_iter().map(|m| (from, m)).collect();
    let mut n = 0;
    while let Some((src, m)) = queue.pop_front() {
        n += 1;
        assert!(n < 500, "message storm");
        for (i, peer) in peers.iter_mut().enumerate() {
            if i == src {
                continue;
            }
            for r in peer.receive(dup(&m)).replies {
                queue.push_back((i, r));
            }
        }
    }
    n
}

fn is_noop(a: &Applied) -> bool {
    a.change.is_none() && a.replies.is_empty() && a.save.is_none()
}

fn is_delete_of(m: &SyncMsg, p: &str) -> bool {
    matches!(m, SyncMsg::Delete { path, .. } if path == p)
}

fn three() -> Vec<Syncer> {
    vec![Syncer::new("p0"), Syncer::new("p1"), Syncer::new("p2")]
}

#[test]
fn local_delete_tombstones_and_reasserts() {
    let mut a = Syncer::new("a");
    a.local_text("x.md", "hello\n");
    a.local_lww("m.toml", b"col=Todo".to_vec(), 1000);

    let d = a.local_delete("x.md").unwrap();
    match &d {
        SyncMsg::Delete { path, ids, seen, origin, vv, version } => {
            assert_eq!(path, "x.md");
            assert_eq!(seen, &vec![fingerprint(b"hello\n")]);
            assert!(origin.is_some());
            assert!(!vv.is_empty());
            assert_eq!(*version, 0);
            assert_eq!(ids.len(), 1);
        }
        _ => panic!("expected a Delete"),
    }
    assert!(!a.docs.contains_key("x.md"));
    let again = a.local_delete("x.md").unwrap();
    assert_eq!(postcard::to_allocvec(&again).unwrap(), postcard::to_allocvec(&d).unwrap());

    match a.local_delete("m.toml").unwrap() {
        SyncMsg::Delete { version, origin, vv, seen, .. } => {
            assert_eq!(version, 1000);
            assert!(origin.is_none() && vv.is_empty());
            assert_eq!(seen, vec![fingerprint(b"col=Todo")]);
        }
        _ => panic!("expected a Delete"),
    }
    assert!(!a.lww.contains_key("m.toml"));

    assert!(a.local_delete("nope.md").is_none(), "nothing held");
    for p in [".site", "../x", "a/.h/b.md"] {
        a.local_text(p, "x\n");
        assert!(a.local_delete(p).is_none(), "{p} is not deletable");
        assert!(a.docs.contains_key(p));
    }
    a.local_text("b.md", "b\n");
    a.local_delete("b.md").unwrap();
    assert_eq!(a.tombstoned_paths(), vec!["b.md", "m.toml", "x.md"]);
}

#[test]
fn delete_propagates_to_three_peers() {
    let mut p = three();
    let t = p[0].local_text("card.md", "# card\n").unwrap();
    let l = p[0].local_lww("meta.toml", b"col=Todo".to_vec(), 1000);
    flood(&mut p, 0, vec![t, l]);
    for s in &p {
        assert_eq!(text_of(s, "card.md").as_deref(), Some("# card\n"));
        assert!(s.lww.contains_key("meta.toml"));
    }

    let d1 = p[0].local_delete("card.md").unwrap();
    let d2 = p[0].local_delete("meta.toml").unwrap();
    let a = p[1].receive(dup(&d1));
    assert_eq!(a.change, Some(Change::Remove { path: "card.md".into() }));
    assert_eq!(a.save.as_deref(), Some("card.md"));
    assert!(a.replies.is_empty());

    flood(&mut p, 0, vec![d1, d2]);
    for s in &p {
        assert!(s.is_tombstoned("card.md") && s.is_tombstoned("meta.toml"));
        assert!(!s.docs.contains_key("card.md") && !s.lww.contains_key("meta.toml"));
    }
}

#[test]
fn concurrent_text_edit_beats_delete() {
    let mut p = three();
    let base = p[0].local_text("x.md", "base\n").unwrap();
    flood(&mut p, 0, vec![base]);

    let d = p[0].local_delete("x.md").unwrap();
    let e = p[1].local_text("x.md", "base\nedit by b\n").unwrap(); // held back
    flood(&mut p, 0, vec![d]);
    flood(&mut p, 1, vec![e]);
    for s in &p {
        assert_eq!(text_of(s, "x.md").as_deref(), Some("base\nedit by b\n"));
        assert!(!s.is_tombstoned("x.md"));
    }
}

#[test]
fn concurrent_newer_lww_beats_delete() {
    let mut p = three();
    let l = p[0].local_lww("m.toml", b"col=Todo".to_vec(), 1000);
    flood(&mut p, 0, vec![l]);

    let d = p[0].local_delete("m.toml").unwrap();
    let w = p[1].local_lww("m.toml", b"col=Done".to_vec(), 2000); // held back
    flood(&mut p, 0, vec![d]);
    flood(&mut p, 1, vec![w]);
    for s in &p {
        assert_eq!(s.lww.get("m.toml"), Some(&(2000, b"col=Done".to_vec())));
        assert!(!s.is_tombstoned("m.toml"));
    }
}

#[test]
fn stale_lww_loses_to_delete() {
    let mut p = three();
    let old = SyncMsg::Lww { path: "m.toml".into(), version: 500, bytes: b"old".to_vec() };
    p[1].receive(dup(&old));
    let cur = SyncMsg::Lww { path: "m.toml".into(), version: 1000, bytes: b"cur".to_vec() };
    p[0].receive(dup(&cur));
    p[2].receive(dup(&cur));

    let d = p[0].local_delete("m.toml").unwrap();
    flood(&mut p, 0, vec![d]);
    assert!(p.iter().all(|s| s.is_tombstoned("m.toml")));

    flood(&mut p, 1, vec![old]);
    for s in &p {
        assert!(s.is_tombstoned("m.toml"), "a stale copy brings nothing back");
        assert!(!s.lww.contains_key("m.toml"));
    }
}

#[test]
fn hello_and_resync_answer_with_the_tombstone() {
    let mut a = Syncer::new("a");
    let mut c = Syncer::new("c");
    c.receive(a.local_text("x.md", "hi\n").unwrap());
    a.local_delete("x.md").unwrap();

    let r = a.receive(c.hello());
    assert!(r.replies.iter().any(|m| is_delete_of(m, "x.md")));
    for m in r.replies {
        c.receive(m);
    }
    assert!(c.is_tombstoned("x.md"));

    let r = a.receive(SyncMsg::Resync { path: "x.md".into() });
    assert!(matches!(r.replies.as_slice(), [SyncMsg::Delete { .. }]));
    assert!(r.save.is_none());
    assert!(a.full_state().iter().any(|m| is_delete_of(m, "x.md")));

    let mut j = Syncer::new("j");
    let r = a.receive(j.hello());
    assert!(!r.replies.iter().any(|m| matches!(m, SyncMsg::Delete { .. })));
    for m in a.full_state() {
        assert!(j.receive(m).change.is_none());
    }
    assert!(j.is_tombstoned("x.md"));
}

#[test]
fn reseeded_identical_copy_is_deleted() {
    let mut a = Syncer::new("a");
    a.local_text("x.md", "same\n");
    a.local_lww("m.toml", b"col=Todo".to_vec(), 1000);
    a.local_delete("x.md").unwrap();
    a.local_delete("m.toml").unwrap();

    let mut c2 = Syncer::new("c2");
    c2.local_text("x.md", "same\n");
    c2.local_lww("m.toml", b"col=Todo".to_vec(), 5000);
    let state = c2.full_state();
    let mut p = vec![a, c2];
    flood(&mut p, 1, state);
    for s in &p {
        assert!(s.is_tombstoned("x.md") && s.is_tombstoned("m.toml"));
    }
    assert!(!p[0].docs.contains_key("x.md"));
}

#[test]
fn recreation_survives_old_tombstone() {
    let mut p = vec![Syncer::new("a"), Syncer::new("b")];
    let t = p[0].local_text("x.md", "hi\n").unwrap();
    flood(&mut p, 0, vec![t]);
    let old = p[0].local_delete("x.md").unwrap();
    flood(&mut p, 0, vec![dup(&old)]);
    assert!(p.iter().all(|s| s.is_tombstoned("x.md")));

    let rec = p[0].local_text("x.md", "hi\n").unwrap();
    assert_ne!(msg_origin(&rec), msg_origin(&old), "a re-creation is a new doc");
    flood(&mut p, 0, vec![rec]);
    for s in &p {
        assert_eq!(text_of(s, "x.md").as_deref(), Some("hi\n"));
        assert!(!s.is_tombstoned("x.md"));
    }

    let r = p[0].receive(dup(&old));
    assert!(r.change.is_none());
    assert!(matches!(r.replies.first(), Some(SyncMsg::Restore { .. })));

    // A second delete, then a re-creation with different bytes.
    let d2 = p[0].local_delete("x.md").unwrap();
    assert_ne!(delete_ids(&d2), delete_ids(&old));
    flood(&mut p, 0, vec![d2]);
    assert!(p.iter().all(|s| s.is_tombstoned("x.md")));
    let rec2 = p[0].local_text("x.md", "different\n").unwrap();
    flood(&mut p, 0, vec![rec2]);
    for s in &p {
        assert_eq!(text_of(s, "x.md").as_deref(), Some("different\n"));
        assert!(!s.is_tombstoned("x.md"));
    }
}

#[test]
fn behind_holder_converges() {
    let mut p = vec![Syncer::new("a"), Syncer::new("b")];
    let t = p[0].local_text("x.md", "v0\n").unwrap();
    flood(&mut p, 0, vec![t]);
    for i in 1..=20 {
        p[0].local_text("x.md", &format!("v0\n{}", "e\n".repeat(i))); // never delivered
    }
    let d = p[0].local_delete("x.md").unwrap();
    let n = flood(&mut p, 0, vec![d]);
    assert!(p.iter().all(|s| s.is_tombstoned("x.md")));
    assert!(n < 50, "converged in {n} messages");
}

#[test]
fn independent_deletes_then_recreate() {
    let mut p = vec![Syncer::new("a"), Syncer::new("b")];
    let t = p[0].local_text("x.md", "hi\n").unwrap();
    flood(&mut p, 0, vec![t]);
    let da = p[0].local_delete("x.md").unwrap();
    let db = p[1].local_delete("x.md").unwrap();
    assert_eq!(delete_ids(&da), delete_ids(&db), "same content + history mint the same id");
    flood(&mut p, 0, vec![da]);
    flood(&mut p, 1, vec![db]);
    assert!(p.iter().all(|s| s.is_tombstoned("x.md")));

    let rec = p[0].local_text("x.md", "again\n").unwrap();
    flood(&mut p, 0, vec![rec]);
    for s in &p {
        assert_eq!(text_of(s, "x.md").as_deref(), Some("again\n"));
        assert!(!s.is_tombstoned("x.md"));
    }
}

#[test]
fn unknown_path_delete_is_remembered() {
    let mut a = Syncer::new("a");
    a.local_text("p.md", "same\n");
    let d = a.local_delete("p.md").unwrap();

    let mut c = Syncer::new("c");
    let r = c.receive(dup(&d));
    assert!(r.change.is_none());
    assert_eq!(r.save.as_deref(), Some("p.md"));
    assert!(c.is_tombstoned("p.md"));

    let mut z = Syncer::new("z");
    let m = z.local_text("p.md", "same\n").unwrap();
    let r = c.receive(m);
    assert!(r.change.is_none());
    assert!(matches!(r.replies.as_slice(), [SyncMsg::Delete { .. }]));
    assert!(r.save.is_none());
    assert!(c.is_tombstoned("p.md"));
}

#[test]
fn deletes_refuse_dot_and_escaping_paths() {
    let mut s = Syncer::new("s");
    s.local_lww(".site", b"x".to_vec(), 1);
    for p in [".site", "../x", "a//b", ""] {
        let r = s.receive(SyncMsg::Delete {
            path: p.into(),
            ids: vec![1],
            seen: vec![],
            origin: None,
            vv: vec![],
            version: u64::MAX,
        });
        assert!(is_noop(&r), "{p:?}");
        assert!(!s.is_tombstoned(p));
    }
    assert!(s.lww.contains_key(".site"));
}

#[test]
fn compare_hello_sees_tombstones() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    let mut c = Syncer::new("c");
    a.local_text("x.md", "hi\n");
    a.local_lww("m.toml", b"v".to_vec(), 1000);
    sync(&mut a, &mut b);
    sync(&mut a, &mut c); // c: synced pre-delete
    let dx = a.local_delete("x.md").unwrap();
    let dm = a.local_delete("m.toml").unwrap();

    let ahead = Some(HelloCmp { we_ahead: true, they_ahead: false });
    assert_eq!(a.compare_hello(&b.hello()), ahead, "we hold deletes b lacks");
    assert_eq!(b.compare_hello(&a.hello()), ahead, "b holds copies a lacks");

    b.receive(dup(&dx));
    b.receive(dup(&dm));
    assert!(a.compare_hello(&b.hello()).unwrap().consistent());
    assert!(b.compare_hello(&a.hello()).unwrap().consistent());

    c.local_text("x.md", "hi\nmore\n");
    assert!(a.compare_hello(&c.hello()).unwrap().they_ahead, "a new op may overrule the delete");

    let mut d = Syncer::new("d");
    d.receive(SyncMsg::Lww { path: "m.toml".into(), version: 2000, bytes: b"w".to_vec() });
    assert!(a.compare_hello(&d.hello()).unwrap().they_ahead, "a newer version may overrule it");
}

#[test]
fn generation_moves_only_on_tombstone_changes() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    b.receive(a.local_text("x.md", "hi\n").unwrap());
    let stale = b.full_state();

    let g = a.generation();
    let d = a.local_delete("x.md").unwrap();
    assert!(a.generation() > g, "a local delete bumps");
    let g = a.generation();
    a.local_delete("x.md").unwrap();
    assert_eq!(a.generation(), g, "re-asking for the Delete does not bump");

    let gb = b.generation();
    assert!(b.receive(dup(&d)).save.is_some());
    assert_eq!(b.generation(), gb + 1, "the first Delete bumps once");
    let gb = b.generation();
    assert!(is_noop(&b.receive(dup(&d))), "a duplicate Delete is a no-op");
    assert_eq!(b.generation(), gb);

    b.receive(SyncMsg::Resync { path: "x.md".into() });
    let hello = SyncMsg::Hello { versions: vec![("x.md".into(), vec![])], lww_versions: vec![] };
    assert!(b.receive(hello).replies.iter().any(|m| is_delete_of(m, "x.md")));
    for m in stale {
        let r = b.receive(m);
        assert!(r.save.is_none() && matches!(r.replies.as_slice(), [SyncMsg::Delete { .. }]));
    }
    assert_eq!(b.generation(), gb, "Resync / Hello / a stale copy only re-assert");

    let restore = SyncMsg::Restore { path: "x.md".into(), ids: delete_ids(&d) };
    assert!(b.receive(restore).save.is_some());
    assert!(b.generation() > gb, "a Restore dropping the tombstone bumps");
    assert!(!b.is_tombstoned("x.md"));

    let g = a.generation();
    a.local_text("x.md", "back\n").unwrap();
    assert!(a.generation() > g, "a re-creation bumps");
}

#[test]
fn no_ping_pong_between_tombstone_and_stale_copy() {
    let mut p = vec![Syncer::new("a"), Syncer::new("b")];
    let t = p[0].local_text("x.md", "hi\n").unwrap();
    let l = p[0].local_lww("m.toml", b"v".to_vec(), 1000);
    flood(&mut p, 0, vec![t, l]);
    p[0].local_delete("x.md").unwrap(); // b never sees these
    p[0].local_delete("m.toml").unwrap();

    let copy = p[1].full_state();
    let n = flood(&mut p, 1, copy);
    assert!(n <= 4, "{n} messages");
    for s in &p {
        assert!(s.is_tombstoned("x.md") && s.is_tombstoned("m.toml"));
    }

    let deletes = p[1].full_state();
    assert!(deletes.iter().all(|m| matches!(m, SyncMsg::Delete { .. })));
    let sent = deletes.len();
    let n = flood(&mut p, 1, deletes);
    assert!(n <= 2, "{n} messages");
    assert_eq!(n, sent, "converged tombstones draw no reply");
}

#[test]
fn unmergeable_content_for_a_tombstone_parks() {
    let mut probe = EgWalkerText::new("s");
    probe.edit_to("one\n");
    let v1 = probe.version();
    probe.edit_to("one\ntwo\n");
    let bad = |probe: &EgWalkerText| SyncMsg::TextDelta {
        path: "note.md".into(),
        ops: probe.encode_delta(&v1),
        vv: probe.version_vector(),
        origin: probe.origin(),
    };

    let mut a = Syncer::new("a");
    a.local_text("note.md", "x\n");
    a.local_delete("note.md").unwrap();
    let mut deletes = 0;
    let mut fed = 0;
    while a.parked_paths().is_empty() {
        let r = a.receive(bad(&probe));
        deletes += r.replies.iter().filter(|m| is_delete_of(m, "note.md")).count();
        fed += 1;
        assert!(fed < 32, "must park after the cap, not loop forever");
    }
    assert_eq!(deletes, MAX_RESYNC_REQUESTS as usize, "bounded re-asserts");
    assert_eq!(a.parked_paths(), vec!["note.md".to_string()]);
    assert!(is_noop(&a.receive(bad(&probe))), "a parked tombstone stays quiet");
    assert!(a.is_tombstoned("note.md"));

    let mut src = Syncer::new("s");
    src.local_text("note.md", "one\n");
    src.local_text("note.md", "one\ntwo\n");
    assert!(a.compare_hello(&src.hello()).unwrap().consistent(), "anti-entropy ignores it");
}

#[test]
fn same_tomb_delete_import_preserves_resync_budget() {
    let path = "note.md";
    let mut peer = Syncer::new("receiver");
    peer.local_text(path, "old text\n");
    let SyncMsg::Delete { ids, seen, origin, vv, version, .. } = peer.local_delete(path).unwrap() else {
        panic!("expected tombstone");
    };
    let mut probe = EgWalkerText::new("different-author");
    probe.edit_to("one\n");
    let first = probe.version();
    probe.edit_to("one\ntwo\n");
    let bad = || SyncMsg::TextDelta {
        path: path.into(),
        ops: probe.encode_delta(&first),
        vv: probe.version_vector(),
        origin: probe.origin(),
    };
    let mut rebirths = recovery::RebirthCounter::default();
    let mut draft = |peer: &mut Syncer, msg| {
        peer.draft_text_with_resync(
            path,
            VisibleBase::Missing,
            DraftTextInput::Admitted(msg),
            &BTreeMap::new(),
            false,
            [0; 16],
            &mut rebirths,
        )
        .unwrap()
    };
    for _ in 0..32 {
        draft(&mut peer, bad());
    }
    assert!(peer.parked.contains(path));

    let update =
        SyncMsg::Delete { path: path.into(), ids: vec![ids[0].wrapping_add(1)], seen, origin, vv, version };
    let TextDraft::Planned(intent) = draft(&mut peer, update) else { panic!("expected a tombstone update") };
    let mut ordinary = Syncer::new("ordinary");
    ordinary.import_committed_text(&peer.durable(path).unwrap()).unwrap();
    for _ in 0..32 {
        ordinary.receive(bad());
    }
    ordinary.receive(SyncMsg::Delete {
        path: path.into(),
        ids: vec![ids[0].wrapping_add(1)],
        seen: Vec::new(),
        origin: None,
        vv: Vec::new(),
        version,
    });
    assert!(ordinary.parked.contains(path));
    peer.import_committed_text(intent.initial()).unwrap();
    assert!(peer.parked.contains(path), "same-tomb metadata import must not reset the budget");
    assert!(matches!(draft(&mut peer, bad()), TextDraft::Unchanged { replies } if replies.is_empty()));
}

#[test]
fn overruled_delete_import_keeps_live_resync_parked() {
    const PATH: &str = "note.md";
    let mut peer = Syncer::new("receiver");
    let SyncMsg::TextDelta { ops, .. } = peer.local_text(PATH, "locally held\n").unwrap() else {
        panic!("expected text seed");
    };
    let live = peer.durable(PATH).unwrap();
    let DurableKind::Text { ops: live_ops } = &live.kind else { panic!("expected plain live text") };
    let mut probe = EgWalkerText::new("remote editor");
    assert!(probe.merge(&ops));
    probe.edit_to("locally held\nmissing edit\n");
    let missing = probe.version();
    probe.edit_to("locally held\nmissing edit\nlater edit\n");
    let bad = || SyncMsg::TextDelta {
        path: PATH.into(),
        ops: probe.encode_delta(&missing),
        vv: probe.version_vector(),
        origin: probe.origin(),
    };
    let mut rebirths = recovery::RebirthCounter::default();
    let cuts = BTreeMap::new();
    let mut draft = |peer: &mut Syncer, msg| {
        peer.draft_text_with_resync(
            PATH,
            peer.committed_text_base(PATH),
            DraftTextInput::Admitted(msg),
            &cuts,
            false,
            [0; 16],
            &mut rebirths,
        )
        .unwrap()
    };
    for _ in 0..=MAX_RESYNC_REQUESTS * RESYNC_FAILURES_PER_RETRY {
        assert!(matches!(draft(&mut peer, bad()), TextDraft::Unchanged { .. }));
    }
    assert!(peer.parked.contains(PATH), "the live path starts parked");

    let mut foreign = Syncer::new("foreign");
    for (i, content) in ["different text", "different rebirth"].into_iter().enumerate() {
        foreign.local_text(PATH, content).unwrap();
        let delete = foreign.local_delete(PATH).unwrap();
        let TextDraft::Planned(intent) = draft(&mut peer, delete) else { panic!("expected overruled Delete") };
        let record = intent.initial();
        let DurableKind::TextReborn { ops, past, .. } = &record.kind else {
            panic!("expected live text with deletion metadata")
        };
        assert_eq!(ops, live_ops);
        assert_eq!(record.disk, live.disk);
        assert_eq!(past.len(), i + 1);
        peer.import_committed_text(record).unwrap();
        assert_eq!(peer.durable(PATH).as_ref(), Some(record));
        assert!(
            matches!(draft(&mut peer, bad()), TextDraft::Unchanged { replies } if replies.is_empty()),
            "a failed merge after an overruled Delete must stay quiet"
        );
    }
}

/// `flood` restricted to the `online` peers (the rest are offline: they get nothing).
fn flood_among(peers: &mut [Syncer], online: &[usize], from: usize, msgs: Vec<SyncMsg>) -> usize {
    let mut queue: std::collections::VecDeque<(usize, SyncMsg)> =
        msgs.into_iter().map(|m| (from, m)).collect();
    let mut n = 0;
    while let Some((src, m)) = queue.pop_front() {
        n += 1;
        assert!(n < 500, "message storm");
        for &i in online {
            if i == src {
                continue;
            }
            for r in peers[i].receive(dup(&m)).replies {
                queue.push_back((i, r));
            }
        }
    }
    n
}

/// A delta the deleter had already seen, arriving AFTER the (small) `Delete` at a peer that
/// was behind — a chunked delta overtaken by its delete — must not revive the file; a
/// genuinely newer edit still does.
#[test]
fn late_delta_the_deleter_saw_never_revives() {
    let mut p = vec![Syncer::new("a"), Syncer::new("b")];
    let mut c = Syncer::new("c");
    let t = p[0].local_text("x.md", "v1\n").unwrap();
    c.receive(dup(&t));
    flood(&mut p, 0, vec![t]);
    let d2 = p[0].local_text("x.md", "v1\nv2\n").unwrap(); // overtaken by the delete
    c.receive(dup(&d2));
    let d = p[0].local_delete("x.md").unwrap();
    flood(&mut p, 0, vec![d]);
    assert!(p[1].is_tombstoned("x.md"), "b was behind, proved stale, deleted");

    let r = p[1].receive(dup(&d2));
    assert!(r.change.is_none(), "the deleter saw this delta: no revival");
    assert!(p[1].is_tombstoned("x.md"));
    assert!(matches!(r.replies.as_slice(), [SyncMsg::Delete { .. }]), "re-asserts the delete");
    assert!(r.save.is_some(), "the kept doc grew: its record changes");

    let e = c.local_text("x.md", "v1\nv2\nv3 by c\n").unwrap();
    let r = p[1].receive(dup(&e));
    assert!(matches!(r.change, Some(Change::Write { .. })), "a newer edit beats the delete");
    assert_eq!(text_of(&p[1], "x.md").as_deref(), Some("v1\nv2\nv3 by c\n"));
}

/// Delete (id1) → re-create → delete (id2), with one peer offline holding the id1 tombstone
/// and another offline holding the re-created copy. When both come back, the old id1 must
/// not let the re-creator's `Restore` cancel id2: everyone ends deleted.
#[test]
fn stale_peers_from_different_delete_rounds_never_undo_the_latest_delete() {
    let mut p: Vec<Syncer> = ["a", "b", "c", "d", "e"].into_iter().map(Syncer::new).collect();
    let all = [0, 1, 2, 3, 4];
    let t = p[0].local_text("x.md", "v1\n").unwrap();
    flood_among(&mut p, &all, 0, vec![t]);
    let d1 = p[0].local_delete("x.md").unwrap();
    flood_among(&mut p, &all, 0, vec![d1]);
    assert!(p.iter().all(|s| s.is_tombstoned("x.md")));

    // d goes offline holding the id1 tombstone; b re-creates.
    let rec = p[1].local_text("x.md", "v2\n").unwrap();
    flood_among(&mut p, &[0, 1, 2, 4], 1, vec![rec]);
    for i in [0, 1, 2, 4] {
        assert_eq!(text_of(&p[i], "x.md").as_deref(), Some("v2\n"));
    }

    // e goes offline holding the re-created copy; c deletes it (id2).
    let d2 = p[2].local_delete("x.md").unwrap();
    flood_among(&mut p, &[0, 1, 2], 2, vec![d2]);
    assert!([0, 1, 2].iter().all(|&i| p[i].is_tombstoned("x.md")));

    // d returns (catch-up both ways), then e does.
    let live = [0, 1, 2, 3];
    let s = p[3].full_state();
    flood_among(&mut p, &live, 3, s);
    let s = p[0].full_state();
    flood_among(&mut p, &live, 0, s);
    let s = p[4].full_state();
    flood_among(&mut p, &all, 4, s);
    let s = p[0].full_state();
    flood_among(&mut p, &all, 0, s);
    for (i, s) in p.iter().enumerate() {
        assert!(s.is_tombstoned("x.md"), "peer {i} brought the deleted file back");
        assert!(text_of(s, "x.md").is_none());
    }
}

/// A peer away since BEFORE the first of two delete rounds comes back holding an OLDER copy
/// of the round-1 doc. The latest tombstone (round 2, a different doc) can't judge it, so the
/// round-1 tombstone each peer remembers (`past`, persisted) answers it: everyone ends deleted.
#[test]
fn returning_copy_older_than_an_earlier_round_delete_is_deleted() {
    let mut p: Vec<Syncer> = ["a", "b", "c", "f"].into_iter().map(Syncer::new).collect();
    let (all, live) = ([0, 1, 2, 3], [0, 1, 2]);
    let t = p[0].local_text("x.md", "v1\n").unwrap();
    flood_among(&mut p, &all, 0, vec![t]);
    // f goes away holding v1; a edits on, deletes (round 1); b re-creates; c deletes (round 2).
    let e = p[0].local_text("x.md", "v1\nv2\n").unwrap();
    flood_among(&mut p, &live, 0, vec![e]);
    let d1 = p[0].local_delete("x.md").unwrap();
    flood_among(&mut p, &live, 0, vec![dup(&d1)]);
    let rec = p[1].local_text("x.md", "new\n").unwrap();
    flood_among(&mut p, &live, 1, vec![rec]);
    let d2 = p[2].local_delete("x.md").unwrap();
    flood_among(&mut p, &live, 2, vec![d2]);
    assert!(live.iter().all(|&i| p[i].is_tombstoned("x.md")));

    let old_copy = p[3].full_state();
    flood_among(&mut p, &all, 3, old_copy.iter().map(dup).collect());
    let s = p[0].full_state();
    flood_among(&mut p, &all, 0, s);
    for (i, s) in p.iter().enumerate() {
        assert!(s.is_tombstoned("x.md"), "peer {i} brought round-1 content back");
    }

    // The round-1 tombstone survives a restart.
    let rec = p[2].durable("x.md").unwrap();
    assert!(matches!(&rec.kind, DurableKind::Deleted { past, .. } if !past.is_empty()));
    let mut c2 = Syncer::new("c2");
    assert!(matches!(c2.restore(rec, None, 0), Restored::Clean));
    let r = c2.receive(dup(&old_copy[0]));
    assert!(r.change.is_none());
    assert!(
        r.replies.iter().any(|m| matches!(m, SyncMsg::Delete { ids, .. } if *ids == delete_ids(&d1))),
        "answers with the round-1 Delete"
    );
}

/// While the path is live again (re-created), a returning copy of the doc deleted earlier must
/// not win the origin conflict against the re-creation, whatever the agent ids.
#[test]
fn live_recreation_beats_a_returning_copy_of_the_deleted_doc() {
    // "z" (the original author) outranks "b~1" (the re-creation) in the origin rule.
    let mut p: Vec<Syncer> = ["z", "b", "f"].into_iter().map(Syncer::new).collect();
    let (all, live) = ([0, 1, 2], [0, 1]);
    let t = p[0].local_text("x.md", "old\n").unwrap();
    flood_among(&mut p, &all, 0, vec![t]);
    let d1 = p[0].local_delete("x.md").unwrap();
    flood_among(&mut p, &live, 0, vec![d1]);
    let rec = p[1].local_text("x.md", "new\n").unwrap();
    flood_among(&mut p, &live, 1, vec![rec]);

    let old_copy = p[2].full_state();
    flood_among(&mut p, &all, 2, old_copy);
    let s = p[1].full_state();
    flood_among(&mut p, &all, 1, s);
    for (i, s) in p.iter().enumerate() {
        assert_eq!(text_of(s, "x.md").as_deref(), Some("new\n"), "peer {i}");
        assert!(!s.is_tombstoned("x.md"));
    }
}

/// A peer that took a re-creation through the origin rule (never seeing the first delete)
/// refuses that delete, since its doc is a different one, then accepts the delete of the
/// re-creation. A returning copy of the FIRST doc must meet the first round's `Delete` there,
/// not revive as new content against the second tombstone (which knows only the re-creation):
/// such a revival's `Restore` dropped other peers' tombstones while the round-1 `past` they
/// remember kept refusing its content, a stuck state with no record at all. Everyone ends
/// deleted.
#[test]
fn refused_delete_of_another_doc_still_judges_its_returning_copy() {
    // "a" (the original author) is outranked by "r~1" (the re-creation) in the origin rule.
    let mut p: Vec<Syncer> = ["a", "b", "c", "r"].into_iter().map(Syncer::new).collect();
    let all = [0, 1, 2, 3];
    let t = p[0].local_text("x.md", "v1\n").unwrap();
    flood_among(&mut p, &all, 0, vec![t]);
    // a deletes (round 1); only r hears it, re-creates, and only b hears the re-creation.
    let d1 = p[0].local_delete("x.md").unwrap();
    flood_among(&mut p, &[0, 3], 0, vec![dup(&d1)]);
    let rec = p[3].local_text("x.md", "v2\n").unwrap();
    flood_among(&mut p, &[1, 3], 3, vec![rec]);
    assert_eq!(text_of(&p[1], "x.md").as_deref(), Some("v2\n"), "b took the re-creation");

    // The round-1 delete reaches b late: b's doc is another doc, which b keeps.
    let r = p[1].receive(dup(&d1));
    assert!(r.change.is_none() && !p[1].is_tombstoned("x.md"));
    assert!(matches!(r.replies.as_slice(), [SyncMsg::TextDelta { .. }]), "answers with its doc");
    // r deletes the re-creation (round 2); b accepts.
    let d2 = p[3].local_delete("x.md").unwrap();
    p[1].receive(dup(&d2));
    assert!(p[1].is_tombstoned("x.md"));

    // c, away since before round 1, comes back holding the round-1 doc.
    let old_copy = p[2].full_state();
    let r = p[1].receive(dup(&old_copy[0]));
    assert!(r.change.is_none(), "the round-1 doc never revives at b");
    assert!(p[1].is_tombstoned("x.md"));
    assert!(
        r.replies.iter().any(|m| matches!(m, SyncMsg::Delete { ids, .. } if *ids == delete_ids(&d1))),
        "b answers with the round-1 Delete"
    );

    flood_among(&mut p, &all, 2, old_copy);
    for i in all {
        let s = p[i].full_state();
        flood_among(&mut p, &all, i, s);
    }
    for (i, s) in p.iter().enumerate() {
        assert!(s.is_tombstoned("x.md"), "peer {i} brought x.md back");
        assert!(text_of(s, "x.md").is_none());
    }
}

/// A peer that joined after round 1 knows only the re-creation and its delete (round 2), so it
/// takes a returning copy of the round-1 doc as new content and revives it. Peers that
/// remember round 1 drop their tombstone on its `Restore`, then refuse its content with the
/// round-1 `Delete`, which the reviver accepts. They hold nothing by then: one that answered
/// that `Delete` with a `Restore` (its ids are ones it overruled) would cancel it everywhere,
/// leaving no copy and no tombstone anywhere. Holding nothing, they keep it: everyone ends
/// deleted.
#[test]
fn peer_holding_nothing_keeps_a_delete_it_once_overruled() {
    let mut p: Vec<Syncer> = ["a", "r", "c", "n"].into_iter().map(Syncer::new).collect();
    let all = [0, 1, 2, 3];
    let t = p[0].local_text("x.md", "v1\n").unwrap();
    flood_among(&mut p, &[0, 1, 2], 0, vec![t]);
    // c goes away holding v1; a deletes (round 1); r re-creates; n joins and catches up.
    let d1 = p[0].local_delete("x.md").unwrap();
    flood_among(&mut p, &[0, 1], 0, vec![dup(&d1)]);
    let rec = p[1].local_text("x.md", "v2\n").unwrap();
    flood_among(&mut p, &[0, 1], 1, vec![rec]);
    let s = p[1].full_state();
    flood_among(&mut p, &[0, 1, 3], 1, s);
    assert_eq!(text_of(&p[3], "x.md").as_deref(), Some("v2\n"));
    // r deletes the re-creation (round 2).
    let d2 = p[1].local_delete("x.md").unwrap();
    flood_among(&mut p, &[0, 1, 3], 1, vec![d2]);
    assert!([0, 1, 3].iter().all(|&i| p[i].is_tombstoned("x.md")));

    // c's round-1 copy reaches n first: n can't tell it from new content.
    let old_copy = p[2].full_state();
    let r = p[3].receive(dup(&old_copy[0]));
    assert!(matches!(r.change, Some(Change::Write { .. })), "n revives it");

    // A peer the revival's Restore left holding nothing keeps the round-1 Delete.
    let restore = SyncMsg::Restore { path: "x.md".into(), ids: p[3].superseded["x.md"].clone() };
    assert!(p[0].receive(dup(&restore)).save.is_some());
    assert!(!p[0].is_tombstoned("x.md") && text_of(&p[0], "x.md").is_none(), "a holds no live content");
    assert!(matches!(p[0].durable("x.md").unwrap().kind, DurableKind::TextReborn { ops, .. } if ops.is_empty()));
    assert!(p[0].current_path_reply("x.md").is_empty(), "no content-less Restore");
    let r = p[0].receive(dup(&d1));
    assert!(r.replies.is_empty(), "no content-less Restore");
    assert!(p[0].is_tombstoned("x.md"));

    flood_among(&mut p, &all, 3, vec![restore]);
    flood_among(&mut p, &all, 2, old_copy);
    for i in all {
        let s = p[i].full_state();
        flood_among(&mut p, &all, i, s);
    }
    for (i, s) in p.iter().enumerate() {
        assert!(s.is_tombstoned("x.md"), "peer {i} holds no tombstone for x.md");
        assert!(text_of(s, "x.md").is_none(), "peer {i} brought x.md back");
    }
}

/// Several deltas overtaken by their (small) `Delete`: a peer that is behind accepts the
/// delete at once (its tips are dominated per agent by the deleter's frontier), and a late
/// delta that is NOT the deleter's last one — so its tip isn't named in `t.vv` — still keeps
/// the path deleted; a genuinely newer edit still revives it.
#[test]
fn late_deltas_short_of_the_deleters_frontier_never_revive() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    let mut c = Syncer::new("c");
    let t = a.local_text("x.md", "v1\n").unwrap();
    b.receive(dup(&t));
    c.receive(dup(&t));
    let d2 = a.local_text("x.md", "v1\nv2\n").unwrap(); // overtaken
    c.receive(dup(&d2));
    let d3 = a.local_text("x.md", "v1\nv2\nv3\n").unwrap(); // overtaken
    c.receive(dup(&d3));
    let d = a.local_delete("x.md").unwrap();

    let r = b.receive(dup(&d));
    assert_eq!(r.change, Some(Change::Remove { path: "x.md".into() }), "behind, but seen by the deleter");
    let r = b.receive(dup(&d2));
    assert!(r.change.is_none(), "d2 is short of the deleter's frontier: no revival");
    assert!(b.is_tombstoned("x.md"));
    assert!(matches!(r.replies.as_slice(), [SyncMsg::Delete { .. }]));
    let r = b.receive(dup(&d3));
    assert!(r.change.is_none() && b.is_tombstoned("x.md"), "nor d3");

    // The same after a re-assert round (the tombstone's vv also names the behind peer's tip,
    // which `ops_since` CAN map — and so maps d2 as ahead of it).
    let mut q = Syncer::new("q");
    q.receive(dup(&t));
    let mut p = vec![a, q];
    flood(&mut p, 0, vec![dup(&d)]);
    assert!(p[1].is_tombstoned("x.md"));
    assert!(p[1].receive(dup(&d2)).change.is_none(), "d2 after a re-assert round: no revival");
    assert!(p[1].is_tombstoned("x.md"));

    let e = c.local_text("x.md", "v1\nv2\nv3\nv4 by c\n").unwrap();
    let r = b.receive(dup(&e));
    assert!(matches!(r.change, Some(Change::Write { .. })), "a newer edit beats the delete");
    assert_eq!(text_of(&b, "x.md").as_deref(), Some("v1\nv2\nv3\nv4 by c\n"));
}
