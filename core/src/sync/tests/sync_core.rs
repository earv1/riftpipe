use std::collections::{BTreeMap, HashMap};

use crate::file_types::text::EgWalkerText;
use crate::sync::recovery::{DraftTextInput, TextDraft, VisibleBase};
use crate::sync::syncer::{MAX_RESYNC_REQUESTS, RESYNC_FAILURES_PER_RETRY};
use crate::sync::wire::Origin;
use crate::sync::*;

use super::{delete_ids, dup, msg_origin, sync};

/// Drive a message into `dst`, persisting + forwarding replies until quiescent.
/// Returns the last persisted bytes for `path`, if any.
fn deliver(dst: &mut Syncer, src_to_dst: SyncMsg) -> Vec<SyncMsg> {
    let (_, replies) = dst.apply(src_to_dst);
    replies
}

#[test]
fn first_edit_transfers_then_edits_are_small_deltas() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");

    // High-entropy content so the "full" encode doesn't just compress away
    // (the encoder compresses content, which would mask the delta size).
    let mut big = String::with_capacity(4000);
    let mut x: u32 = 0x9e3779b9;
    for _ in 0..4000 {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        big.push(char::from(33 + (x % 94) as u8));
    }

    // First edit: peer has nothing, so the delta carries the whole doc.
    let m1 = a.local_text("note.md", &big).unwrap();
    let first_len = match &m1 {
        SyncMsg::TextDelta { ops, .. } => ops.len(),
        _ => panic!("expected delta"),
    };
    assert_eq!(b.apply(m1).0.unwrap().1, big.as_bytes());

    // A second small edit AFTER the peer is caught up must ship a tiny delta,
    // not the whole 4000-char document again.
    let m2 = a.local_text("note.md", &(big.clone() + "Y")).unwrap();
    let second_len = match &m2 {
        SyncMsg::TextDelta { ops, .. } => ops.len(),
        _ => panic!("expected delta"),
    };
    assert!(
        second_len < first_len / 10,
        "steady-state edit should be a small delta: {second_len} vs first {first_len}",
    );
    assert_eq!(b.apply(m2).0.unwrap().1, (big + "Y").into_bytes());
}

#[test]
fn duplicate_delta_persists_nothing() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    let m = a.local_text("note.md", "hello").unwrap();
    let bytes = postcard::to_allocvec(&m).unwrap();
    let dup: SyncMsg = postcard::from_bytes(&bytes).unwrap();

    let (persisted, _) = b.apply(m);
    assert!(persisted.is_some());
    let g = b.generation();

    let (persisted, replies) = b.apply(dup);
    assert_eq!(persisted, None);
    assert!(replies.is_empty());
    assert_eq!(b.generation(), g, "a duplicate delta does not bump generation");
}

#[test]
fn concurrent_edits_converge() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    // Shared base.
    let m = a.local_text("index.md", "# B\n\n- Todo\n").unwrap();
    b.apply(m);

    // Concurrent edits from the same base.
    let ma = a.local_text("index.md", "# B\n\n- Todo\n- A\n").unwrap();
    let mb = b.local_text("index.md", "# B\n\n- Todo\n- Bee\n").unwrap();
    let on_b = b.apply(ma).0.unwrap().1;
    let on_a = a.apply(mb).0.unwrap().1;
    assert_eq!(on_a, on_b, "concurrent edits converge");
}

#[test]
fn hello_transfers_existing_tree_to_a_fresh_peer() {
    // A already has a tree; B connects fresh and must receive it via the
    // version-vector handshake (no edit needed).
    let mut a = Syncer::new("a");
    a.local_text("note.md", "# existing note\n");

    let mut b = Syncer::new("b");
    // B says hello (empty) → A replies with the deltas B lacks.
    let replies = deliver(&mut a, b.hello());
    assert_eq!(replies.len(), 1, "A offers its one doc");
    let (persisted, _) = b.apply(replies.into_iter().next().unwrap());
    assert_eq!(persisted.unwrap().1, b"# existing note\n");
}

#[test]
fn reconnect_replays_only_the_gap() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    b.apply(a.local_text("note.md", "line 1\n").unwrap()); // synced

    // "Disconnect": A makes several edits B never sees.
    a.local_text("note.md", "line 1\nline 2\n");
    a.local_text("note.md", "line 1\nline 2\nline 3\n");
    let full = a.docs.get("note.md").unwrap().encode_full().len();

    // Reconnect: B advertises its (stale) version vector; A replies with only
    // the ops since then — smaller than the whole history.
    let replies = deliver(&mut a, b.hello());
    let gap = match &replies[0] {
        SyncMsg::TextDelta { ops, .. } => ops.len(),
        _ => panic!(),
    };
    assert!(gap < full, "reconnect ships only the gap ({gap}) not full ({full})");
    b.apply(replies.into_iter().next().unwrap());
    assert_eq!(
        b.docs.get("note.md").unwrap().content(),
        "line 1\nline 2\nline 3\n",
        "B caught up to A after reconnect",
    );
}

#[test]
fn lww_newest_wins() {
    let mut b = Syncer::new("b");
    let mut a = Syncer::new("a");
    let newer = a.local_lww("state.bin", b"new".to_vec(), 1000);
    assert_eq!(b.apply(newer).0.unwrap().1, b"new");
    let stale = SyncMsg::Lww { path: "state.bin".into(), version: 1, bytes: b"old".to_vec() };
    assert!(b.apply(stale).0.is_none(), "stale LWW ignored");
}

#[test]
fn hello_transfers_existing_lww_to_a_fresh_peer() {
    // A already holds a structural file; B joins fresh over the point-to-point
    // handshake and must receive it through hello/apply alone — no re-touch.
    let mut a = Syncer::new("a");
    a.local_lww("tickets/tk_1/meta.toml", b"column = \"Doing\"\n".to_vec(), 1000);

    let mut b = Syncer::new("b");
    let replies = deliver(&mut a, b.hello());
    assert_eq!(replies.len(), 1, "A offers its one LWW file");
    let (persisted, more) = b.apply(replies.into_iter().next().unwrap());
    assert_eq!(persisted.unwrap().1, b"column = \"Doing\"\n");
    assert!(more.is_empty(), "applying an Lww never produces replies (no storm)");
}

#[test]
fn hello_updates_stale_lww_peer() {
    // B holds an old version of meta.toml; A's is newer. B's hello advertises
    // its version, so A ships only the fresher payload and B adopts it.
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    b.apply(a.local_lww("meta.toml", b"column = \"Todo\"\n".to_vec(), 1000));
    a.local_lww("meta.toml", b"column = \"Done\"\n".to_vec(), 2000); // B never sees this

    let replies = deliver(&mut a, b.hello());
    assert_eq!(replies.len(), 1, "A ships the newer LWW payload");
    let (persisted, _) = b.apply(replies.into_iter().next().unwrap());
    assert_eq!(persisted.unwrap().1, b"column = \"Done\"\n", "stale peer caught up");
}

#[test]
fn hello_never_clobbers_newer_local_lww() {
    // B's local meta.toml is NEWER than A's. Neither direction of the
    // handshake may regress it — and A must end up adopting B's.
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    b.apply(a.local_lww("meta.toml", b"old\n".to_vec(), 1000)); // shared base
    b.local_lww("meta.toml", b"newer on B\n".to_vec(), 2000);

    // B hello → A: A's copy is not newer than B's advertised version, so A
    // sends nothing for it.
    let from_a = deliver(&mut a, b.hello());
    assert!(from_a.is_empty(), "A must not ship an LWW the peer already beats");

    // A hello → B: B ships its newer copy back; A adopts it. Even if an older
    // payload did arrive, apply(Lww) drops it — assert that too.
    let from_b = deliver(&mut b, a.hello());
    assert_eq!(from_b.len(), 1, "B offers its newer copy");
    let (persisted, _) = a.apply(from_b.into_iter().next().unwrap());
    assert_eq!(persisted.unwrap().1, b"newer on B\n", "A converges to B's newer file");
    let stale = SyncMsg::Lww { path: "meta.toml".into(), version: 1500, bytes: b"stale\n".to_vec() };
    assert!(b.apply(stale).0.is_none(), "an older payload never regresses B");
    assert_eq!(b.lww["meta.toml"].1, b"newer on B\n");
}

#[test]
fn full_state_catches_up_text_and_lww() {
    // A fresh mesh neighbor is caught up with both the text docs AND the LWW
    // structural (LWW) files via full_state.
    let mut a = Syncer::new("a");
    a.local_text("notes/x/doc.md", "# hi\n");
    a.local_lww("notes/x/state.bin", b"state=doing\n".to_vec(), 1000);

    let mut b = Syncer::new("b");
    for m in a.full_state() {
        b.apply(m);
    }
    assert_eq!(b.docs["notes/x/doc.md"].content(), "# hi\n");
    assert_eq!(
        b.lww.get("notes/x/state.bin").map(|(_, by)| by.as_slice()),
        Some(&b"state=doing\n"[..]),
        "neighbor caught up the LWW meta too",
    );
}

#[test]
fn gapped_delta_triggers_resync_and_recovers() {
    use crate::file_types::text::EgWalkerText;

    // Craft a delta that skips an ancestor (as a lost message would): edit 2's
    // ops without edit 1. `src` (a full syncer) will answer the resync.
    let mut probe = EgWalkerText::new("s");
    probe.edit_to("one\n");
    let v1 = probe.version();
    probe.edit_to("one\ntwo\n");
    let gapped = SyncMsg::TextDelta {
        path: "note.md".into(),
        ops: probe.encode_delta(&v1), // parent (edit 1) is missing
        vv: probe.version_vector(),
        origin: probe.origin(),
    };

    let mut src = Syncer::new("s");
    src.local_text("note.md", "one\n");
    src.local_text("note.md", "one\ntwo\n");

    // A fresh peer can't apply the gapped delta → asks for a resync.
    let mut dst = Syncer::new("d");
    let (persist, replies) = dst.apply(gapped);
    assert!(persist.is_none());
    assert!(
        matches!(replies.as_slice(), [SyncMsg::Resync { .. }]),
        "a gapped delta must trigger a resync request",
    );

    // A second un-appliable delta while awaiting the resync must NOT ask again.
    let (_, again) = dst.apply(SyncMsg::TextDelta {
        path: "note.md".into(),
        ops: probe.encode_delta(&v1),
        vv: probe.version_vector(),
        origin: probe.origin(),
    });
    assert!(again.is_empty(), "repeated gapped deltas are suppressed");

    // The source answers with full state → the peer recovers.
    let (_, full) = src.apply(replies.into_iter().next().unwrap());
    let (persist, _) = dst.apply(full.into_iter().next().unwrap());
    assert_eq!(persist.unwrap().1, b"one\ntwo\n", "peer recovered via full resync");
}

#[test]
fn corrupt_full_state_parks_after_bounded_retries() {
    use crate::file_types::text::EgWalkerText;

    // A delta stream that never merges (a corrupt full state behaves the
    // same: merge returns false every time).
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

    let mut dst = Syncer::new("d");
    let (_, first) = dst.apply(bad(&probe));
    assert!(matches!(first.as_slice(), [SyncMsg::Resync { .. }]), "initial request");

    // Keep failing: the syncer re-asks a bounded number of times, then parks.
    let mut requests = 1;
    let mut fed = 0;
    while dst.parked_paths().is_empty() {
        let (_, r) = dst.apply(bad(&probe));
        if matches!(r.as_slice(), [SyncMsg::Resync { .. }]) {
            requests += 1;
        }
        fed += 1;
        assert!(fed < 32, "must park after the cap, not loop forever");
    }
    assert_eq!(requests, 3, "1 initial + 2 bounded retries, no more");
    assert_eq!(dst.parked_paths(), vec!["note.md".to_string()]);

    // Parked paths stay quiet — no further requests, still reported parked.
    let (_, after) = dst.apply(bad(&probe));
    assert!(after.is_empty(), "a parked path never re-requests");
    assert_eq!(dst.parked_paths(), vec!["note.md".to_string()]);
}

#[test]
fn detached_text_drafts_park_after_bounded_resync_retries() {
    const PATH: &str = "note.md";
    let mut source = EgWalkerText::new("sender");
    source.edit_to("one\n");
    let first = source.version();
    source.edit_to("one\ntwo\n");
    let missing_parent = || SyncMsg::TextDelta {
        path: PATH.into(),
        ops: source.encode_delta(&first),
        vv: source.version_vector(),
        origin: source.origin(),
    };
    let mut receiver = Syncer::new("receiver");
    let mut rebirths = recovery::RebirthCounter::default();
    let cuts = BTreeMap::new();
    let park_at = MAX_RESYNC_REQUESTS * RESYNC_FAILURES_PER_RETRY;

    for attempt in 0..=park_at + 1 {
        let draft = receiver
            .draft_text_with_resync(
                PATH,
                VisibleBase::Missing,
                DraftTextInput::Admitted(missing_parent()),
                &cuts,
                false,
                [attempt; 16],
                &mut rebirths,
            )
            .unwrap();
        let TextDraft::Unchanged { replies } = draft else { panic!("unmergeable delta must not be planned") };
        if attempt < park_at && attempt % RESYNC_FAILURES_PER_RETRY == 0 {
            assert!(matches!(replies.as_slice(), [SyncMsg::Resync { path }] if path == PATH));
        } else {
            assert!(replies.is_empty(), "attempt {attempt} must not re-ask");
        }
        assert_eq!(receiver.parked_paths().iter().any(|path| path == PATH), attempt >= park_at);
        assert!(receiver.durable(PATH).is_none(), "a detached draft cannot install text");
    }
}

#[test]
fn copy_text_resync_transfers_only_the_requested_paths_budget() {
    const PATH: &str = "note.md";
    const OTHER: &str = "other.md";
    let mut cache = Syncer::new("cache");
    cache.local_text(PATH, "committed\n");
    let record = cache.durable(PATH).unwrap();
    let mut scratch = Syncer::new("scratch");
    scratch.import_committed_text(&record).unwrap();
    assert!(cache.merge_failed_should_request(OTHER));
    assert!(cache.merge_failed_should_request(PATH));
    assert!(!cache.merge_failed_should_request(PATH));

    scratch.copy_text_resync(PATH, &cache);
    assert!(!scratch.resync.contains_key(OTHER));
    assert!(scratch.merge_failed_should_request(PATH), "pending failure count carries over");
    assert_eq!(cache.resync[PATH].requests, 1, "copying does not change the source");

    for _ in 0..MAX_RESYNC_REQUESTS * RESYNC_FAILURES_PER_RETRY {
        scratch.merge_failed_should_request(PATH);
    }
    cache.copy_text_resync(PATH, &scratch);
    assert!(cache.parked.contains(PATH));
    assert!(!cache.resync.contains_key(PATH));
    assert!(!cache.merge_failed_should_request(PATH), "a copied parked path stays quiet");
    assert!(cache.resync.contains_key(OTHER));

    cache.copy_text_resync(PATH, &Syncer::new("fresh"));
    assert!(!cache.parked.contains(PATH), "an absent source budget clears the destination");
    assert!(cache.merge_failed_should_request(PATH));
    assert_eq!(cache.durable(PATH).as_ref(), Some(&record));
}

#[test]
fn successful_resync_retry_never_parks() {
    use crate::file_types::text::EgWalkerText;

    // Same gapped-delta setup as `gapped_delta_triggers_resync_and_recovers`,
    // but the FIRST resync answer is "lost" and only the bounded retry's
    // answer arrives — the doc recovers and is never parked.
    let mut probe = EgWalkerText::new("s");
    probe.edit_to("one\n");
    let v1 = probe.version();
    probe.edit_to("one\ntwo\n");
    let gapped = |probe: &EgWalkerText| SyncMsg::TextDelta {
        path: "note.md".into(),
        ops: probe.encode_delta(&v1),
        vv: probe.version_vector(),
        origin: probe.origin(),
    };

    let mut src = Syncer::new("s");
    src.local_text("note.md", "one\n");
    src.local_text("note.md", "one\ntwo\n");

    let mut dst = Syncer::new("d");
    let (_, first) = dst.apply(gapped(&probe));
    assert!(matches!(first.as_slice(), [SyncMsg::Resync { .. }])); // lost
    let (_, sup) = dst.apply(gapped(&probe));
    assert!(sup.is_empty(), "first repeat is suppressed");
    let (_, retry) = dst.apply(gapped(&probe));
    assert!(matches!(retry.as_slice(), [SyncMsg::Resync { .. }]), "bounded re-request");

    // The retry's answer lands and merges → recovered, never parked.
    let (_, full) = src.apply(retry.into_iter().next().unwrap());
    let (persist, _) = dst.apply(full.into_iter().next().unwrap());
    assert_eq!(persist.unwrap().1, b"one\ntwo\n", "recovered via the retry");
    assert!(dst.parked_paths().is_empty(), "a successful retry never parks");
}

#[test]
fn independent_trees_merge_union_docs_and_resolve_same_path() {
    // Two trees created independently (disjoint histories) — as two friends
    // who each already had a folder would.
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    a.local_text("index.md", "# A's index\n");
    a.local_text("notes/aaa/doc.md", "doc A\n");
    b.local_text("index.md", "# B's index\n");
    b.local_text("notes/bbb/doc.md", "doc B\n");

    // Handshake: each answers the other's hello with the docs it lacks.
    let (_, a_gives) = a.apply(b.hello());
    let (_, b_gives) = b.apply(a.hello());
    for m in b_gives {
        let _ = a.apply(m);
    }
    for m in a_gives {
        let _ = b.apply(m);
    }

    // Distinct docs union — both sides hold both.
    for s in [&a, &b] {
        assert!(s.docs.contains_key("notes/aaa/doc.md"), "has doc A");
        assert!(s.docs.contains_key("notes/bbb/doc.md"), "has doc B");
    }
    // The same-path index.md converges to the higher agent id ("b") on both —
    // deterministic, no interleaving of the two texts.
    assert_eq!(a.docs["index.md"].content(), "# B's index\n");
    assert_eq!(b.docs["index.md"].content(), "# B's index\n");
}

#[test]
fn three_independent_trees_converge() {
    // Three peers each independently create index.md. A same-path conflict
    // resolves by a *total order* on origin agent id, so all converge to the
    // single highest ("c") — even as an adopted version has to propagate onward
    // (A adopts B, then must still learn C). Union of distinct docs too.
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    let mut c = Syncer::new("c");
    a.local_text("index.md", "# A\n");
    a.local_text("notes/a/doc.md", "a\n");
    b.local_text("index.md", "# B\n");
    c.local_text("index.md", "# C\n");
    c.local_text("notes/c/doc.md", "c\n");

    // Two rounds over all pairs so an adoption propagates to everyone.
    for _ in 0..2 {
        sync(&mut a, &mut b);
        sync(&mut b, &mut c);
        sync(&mut a, &mut c);
    }

    for s in [&a, &b, &c] {
        assert_eq!(s.docs["index.md"].content(), "# C\n", "all converge to highest origin");
        assert!(s.docs.contains_key("notes/a/doc.md"), "doc a everywhere");
        assert!(s.docs.contains_key("notes/c/doc.md"), "doc c everywhere");
    }
}

/// Apply each message to `s`; the last bytes it persisted for `path`, if any.
fn content_after(s: &mut Syncer, msgs: Vec<SyncMsg>, path: &str) -> Option<Vec<u8>> {
    let mut out = None;
    for m in msgs {
        if let (Some((p, bytes)), _) = s.apply(m) {
            if p == path {
                out = Some(bytes);
            }
        }
    }
    out
}

/// The origin carried by `path`'s `TextDelta` in `msgs`.
fn text_origin(msgs: &[SyncMsg], path: &str) -> Origin {
    msgs.iter()
        .find_map(|m| match m {
            SyncMsg::TextDelta { path: p, origin, .. } if p == path => Some(origin.clone()),
            _ => None,
        })
        .expect("a TextDelta for the path")
}

/// The version carried by `path`'s `Lww` in `msgs`.
fn lww_version(msgs: &[SyncMsg], path: &str) -> u64 {
    msgs.iter()
        .find_map(|m| match m {
            SyncMsg::Lww { path: p, version, .. } if p == path => Some(*version),
            _ => None,
        })
        .expect("an Lww for the path")
}

#[test]
fn restored_text_keeps_its_origin_and_merges_cleanly() {
    let mut a = Syncer::new("a");
    let mut c = Syncer::new("c");
    let m = a.local_text("x.md", "hello\n").unwrap();
    assert_eq!(content_after(&mut c, vec![m], "x.md").as_deref(), Some(&b"hello\n"[..]));
    let rec = a.durable("x.md").unwrap();

    let mut b = Syncer::new("b");
    assert!(matches!(b.restore(rec, Some(b"hello\n"), 0), Restored::Clean));
    let origin = text_origin(&a.full_state(), "x.md");
    assert!(origin.is_some());
    assert_eq!(text_origin(&b.full_state(), "x.md"), origin);

    // A peer's concurrent edit on the shared history merges cleanly — not an
    // origin-conflict adoption (b's origin is unchanged).
    let edit = c.local_text("x.md", "hello world\n").unwrap();
    assert_eq!(
        content_after(&mut b, vec![edit], "x.md").as_deref(),
        Some(&b"hello world\n"[..])
    );
    assert_eq!(b.docs["x.md"].origin(), origin);
}

#[test]
fn restore_turns_an_offline_file_change_into_a_local_edit() {
    let mut a = Syncer::new("a");
    let mut c = Syncer::new("c");
    let m = a.local_text("x.md", "hello\n").unwrap();
    content_after(&mut c, vec![m], "x.md");
    let rec = a.durable("x.md").unwrap();

    let mut b = Syncer::new("b");
    let Restored::Changed(msg) = b.restore(rec, Some(b"hello again\n"), 0) else {
        panic!("an offline change restores as Changed");
    };
    assert!(matches!(msg, SyncMsg::TextDelta { .. }));
    assert_eq!(
        content_after(&mut c, vec![msg], "x.md").as_deref(),
        Some(&b"hello again\n"[..])
    );
    assert_eq!(c.docs["x.md"].origin(), a.docs["x.md"].origin());
}

#[test]
fn restored_lww_keeps_its_version() {
    let mut a = Syncer::new("a");
    a.local_lww("m.toml", b"x".to_vec(), 100);
    let rec = a.durable("m.toml").unwrap();
    let mut b = Syncer::new("b");
    assert!(matches!(b.restore(rec, Some(b"x"), 9_999), Restored::Clean));
    assert_eq!(lww_version(&b.full_state(), "m.toml"), 100);
}

#[test]
fn restored_lww_bumps_on_an_offline_change() {
    let mut a = Syncer::new("a");
    a.local_lww("m.toml", b"x".to_vec(), 100);
    let rec = a.durable("m.toml").unwrap();
    let mut b = Syncer::new("b");
    let Restored::Changed(SyncMsg::Lww { path, version, bytes }) = b.restore(rec, Some(b"y"), 50)
    else {
        panic!("an offline LWW change restores as Changed(Lww)");
    };
    assert_eq!((path.as_str(), version, bytes.as_slice()), ("m.toml", 101, &b"y"[..]));
    assert_eq!(lww_version(&b.full_state(), "m.toml"), 101);
}

#[test]
fn restore_refuses_mismatched_kinds_and_corrupt_records() {
    let mut a = Syncer::new("a");
    a.local_text("x.md", "hello\n");
    let rec = a.durable("x.md").unwrap();
    let mut b = Syncer::new("b");

    let text_for_toml = DurablePath {
        path: "m.toml".into(),
        kind: DurableKind::Text { ops: a.docs["x.md"].encode_full() },
        disk: [0; 32],
    };
    assert!(matches!(b.restore(text_for_toml, Some(b"x"), 0), Restored::Unusable));

    let corrupt = DurablePath {
        path: "y.md".into(),
        kind: DurableKind::Text { ops: vec![1, 2, 3] },
        disk: [0; 32],
    };
    assert!(matches!(b.restore(corrupt, Some(b"y"), 0), Restored::Unusable));
    assert!(b.durable("y.md").is_none(), "a corrupt record leaves no state");

    let hidden = DurablePath {
        path: ".hidden.md".into(),
        kind: DurableKind::Text { ops: a.docs["x.md"].encode_full() },
        disk: [0; 32],
    };
    assert!(matches!(b.restore(hidden, Some(b"x"), 0), Restored::Unusable));

    assert!(matches!(b.restore(rec.clone(), Some(b"hello\n"), 0), Restored::Clean));
    assert!(matches!(b.restore(rec, Some(b"hello\n"), 0), Restored::Unusable));
}

#[test]
fn host_restart_then_hello_pulls_a_joiners_gap_edits() {
    let mut h = Syncer::new("h1");
    let mut j = Syncer::new("j");
    let t = h.local_text("card.md", "# one\n").unwrap();
    let l = h.local_lww("meta.toml", b"col=Todo".to_vec(), 1_000);
    content_after(&mut j, vec![t, l], "card.md");
    let rt = h.durable("card.md").unwrap();
    let rl = h.durable("meta.toml").unwrap();
    drop(h);

    // The joiner edits while the host is down.
    j.local_text("card.md", "# one\ngap\n");
    j.local_lww("meta.toml", b"col=Done".to_vec(), 2_000);

    let mut h2 = Syncer::new("h2");
    assert!(matches!(h2.restore(rt, Some(b"# one\n"), 3_000), Restored::Clean));
    assert!(matches!(h2.restore(rl, Some(b"col=Todo"), 3_000), Restored::Clean));

    let (_, replies) = j.apply(h2.hello());
    let mut persisted: HashMap<String, Vec<u8>> = HashMap::new();
    for m in replies {
        if let (Some((p, bytes)), _) = h2.apply(m) {
            persisted.insert(p, bytes);
        }
    }
    assert_eq!(persisted.get("card.md").map(Vec::as_slice), Some(&b"# one\ngap\n"[..]));
    assert_eq!(persisted.get("meta.toml").map(Vec::as_slice), Some(&b"col=Done"[..]));

    // The host's catch-up never regresses the joiner.
    for m in h2.full_state() {
        if let (Some((p, bytes)), _) = j.apply(m) {
            let current = match j.docs.get(&p) {
                Some(doc) => doc.content().into_bytes(),
                None => j.lww[&p].1.clone(),
            };
            assert_eq!(bytes, current, "{p} persisted something other than its content");
        }
    }
    assert_eq!(j.docs["card.md"].content(), "# one\ngap\n");
    assert_eq!(j.lww["meta.toml"].1, b"col=Done");
}

#[test]
fn durable_record_layout_is_pinned() {
    assert_eq!(PROTOCOL_VERSION, 10);
    let lww = DurablePath { path: "a".into(), kind: DurableKind::Lww { version: 1 }, disk: [0; 32] };
    let bytes = postcard::to_allocvec(&lww).unwrap();
    let mut expected = vec![1u8, 97, 1, 1];
    expected.extend_from_slice(&[0u8; 32]);
    assert_eq!(bytes, expected);

    let text = DurablePath { path: "a".into(), kind: DurableKind::Text { ops: vec![7] }, disk: [0; 32] };
    let bytes = postcard::to_allocvec(&text).unwrap();
    let mut expected = vec![1u8, 97, 0, 1, 7];
    expected.extend_from_slice(&[0u8; 32]);
    assert_eq!(bytes, expected);
    assert_eq!(postcard::from_bytes::<DurablePath>(&bytes).unwrap(), text);

    let tomb = TreeTombstone { ids: vec![], seen: vec![], origin: None, vv: vec![], version: 0, prior: vec![] };
    let past = vec![PastTomb { tomb: tomb.clone(), ops: vec![9] }];
    let deleted = DurablePath {
        path: "a".into(),
        kind: DurableKind::Deleted { tomb, ops: vec![], past },
        disk: [0; 32],
    };
    let bytes = postcard::to_allocvec(&deleted).unwrap();
    // path, variant 2, tomb (6 empty fields), ops [], past [{empty tomb, ops [9]}], disk.
    let mut expected = vec![1u8, 97, 2, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 1, 9];
    expected.extend_from_slice(&[0u8; 32]);
    assert_eq!(bytes, expected);
    assert_eq!(postcard::from_bytes::<DurablePath>(&bytes).unwrap(), deleted);

    let reborn = DurablePath {
        path: "a".into(),
        kind: DurableKind::TextReborn { ops: vec![7], superseded: vec![1], past: vec![] },
        disk: [0; 32],
    };
    let bytes = postcard::to_allocvec(&reborn).unwrap();
    // path, variant 3, ops [7], superseded [1], past [], disk.
    let mut expected = vec![1u8, 97, 3, 1, 7, 1, 1, 0];
    expected.extend_from_slice(&[0u8; 32]);
    assert_eq!(bytes, expected);
    assert_eq!(postcard::from_bytes::<DurablePath>(&bytes).unwrap(), reborn);

    let lww_reborn = DurablePath {
        path: "a".into(),
        kind: DurableKind::LwwReborn { version: 1, superseded: vec![1] },
        disk: [0; 32],
    };
    let bytes = postcard::to_allocvec(&lww_reborn).unwrap();
    assert_eq!(&bytes[..3], [1, 97, 4]);
    assert_eq!(postcard::from_bytes::<DurablePath>(&bytes).unwrap(), lww_reborn);

    let image = DurablePath {
        path: "a".into(),
        kind: DurableKind::Image { state: vec![7], superseded: vec![1] },
        disk: [0; 32],
    };
    let bytes = postcard::to_allocvec(&image).unwrap();
    // path, variant 5, state [7], superseded [1], disk.
    let mut expected = vec![1u8, 97, 5, 1, 7, 1, 1];
    expected.extend_from_slice(&[0u8; 32]);
    assert_eq!(bytes, expected);
    assert_eq!(postcard::from_bytes::<DurablePath>(&bytes).unwrap(), image);

    let rec = DurablePath { path: "a".into(), kind: DurableKind::Record { fields: vec![] }, disk: [0; 32] };
    let bytes = postcard::to_allocvec(&rec).unwrap();
    // path, variant 6 (after Image = 5), no fields, disk.
    let mut expected = vec![1u8, 97, 6, 0];
    expected.extend_from_slice(&[0u8; 32]);
    assert_eq!(bytes, expected);
    assert_eq!(postcard::from_bytes::<DurablePath>(&bytes).unwrap(), rec);

    let rec_reborn = DurablePath {
        path: "a".into(),
        kind: DurableKind::RecordReborn { fields: vec![], superseded: vec![] },
        disk: [0; 32],
    };
    let bytes = postcard::to_allocvec(&rec_reborn).unwrap();
    // path, variant 7, no fields, no superseded, disk.
    let mut expected = vec![1u8, 97, 7, 0, 0];
    expected.extend_from_slice(&[0u8; 32]);
    assert_eq!(bytes, expected);
    assert_eq!(postcard::from_bytes::<DurablePath>(&bytes).unwrap(), rec_reborn);
}

#[test]
fn record_name_is_fixed_length_hex() {
    let n = record_name("tickets/tk_1/card.md");
    assert_eq!(n.len(), 32);
    assert!(n.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    assert_eq!(n, record_name("tickets/tk_1/card.md"));
    assert_ne!(record_name("a"), record_name("b"));
}

#[test]
fn durable_tombstone_never_resurrects() {
    let mut a = Syncer::new("a");
    let t = a.local_text("x.md", "hello\n").unwrap();
    let l = a.local_lww("m.toml", b"col=Todo".to_vec(), 1000);
    let mut c = Syncer::new("c");
    c.apply(t);
    c.apply(l);

    a.local_delete("x.md").unwrap();
    a.local_delete("m.toml").unwrap();

    let rx = a.durable("x.md").unwrap();
    let rm = a.durable("m.toml").unwrap();
    assert!(matches!(&rx.kind, DurableKind::Deleted { ops, .. } if !ops.is_empty()));
    assert!(matches!(&rm.kind, DurableKind::Deleted { ops, .. } if ops.is_empty()));

    let mut a2 = Syncer::new("a");
    assert!(matches!(a2.restore(rx, None, 0), Restored::Clean));
    assert!(matches!(a2.restore(rm, None, 0), Restored::Clean));
    assert!(a2.is_tombstoned("x.md") && a2.is_tombstoned("m.toml"));

    for m in c.full_state() {
        let applied = a2.receive(m);
        assert!(applied.change.is_none());
        assert!(matches!(applied.replies.as_slice(), [SyncMsg::Delete { .. }]));
    }
}

#[test]
fn restore_of_a_missing_file_is_an_offline_delete() {
    let mut s1 = Syncer::new("s1");
    s1.local_text("x.md", "hi\n");
    s1.local_lww("m.toml", b"col=Todo".to_vec(), 100);
    let rx = s1.durable("x.md").unwrap();
    let rm = s1.durable("m.toml").unwrap();

    let live_x = s1.local_delete("x.md").unwrap();
    let live_m = s1.local_delete("m.toml").unwrap();

    let mut s2 = Syncer::new("s2");
    let Restored::Deleted(dx) = s2.restore(rx, None, 0) else { panic!("expected Deleted") };
    match (&dx, &live_x) {
        (SyncMsg::Delete { ids: a, version: 0, origin, .. }, SyncMsg::Delete { ids: b, .. }) => {
            assert_eq!(a, b);
            assert!(origin.is_some());
        }
        _ => panic!("expected matching Delete messages"),
    }
    assert!(matches!(s2.durable("x.md").unwrap().kind, DurableKind::Deleted { .. }));

    let Restored::Deleted(dm) = s2.restore(rm, None, 0) else { panic!("expected Deleted") };
    match (&dm, &live_m) {
        (SyncMsg::Delete { ids: a, version: 100, .. }, SyncMsg::Delete { ids: b, .. }) => {
            assert_eq!(a, b);
        }
        _ => panic!("expected matching Delete messages"),
    }
    assert!(matches!(s2.durable("m.toml").unwrap().kind, DurableKind::Deleted { .. }));
}

#[test]
fn restore_of_a_tombstone_with_a_file_is_a_recreation() {
    let mut s1 = Syncer::new("s1");
    s1.local_text("x.md", "gone\n");
    let old = s1.local_delete("x.md").unwrap();
    let old_origin = msg_origin(&old);
    let old_ids = delete_ids(&old);
    let rec = s1.durable("x.md").unwrap();
    assert!(matches!(rec.kind, DurableKind::Deleted { .. }));

    let mut s2 = Syncer::new("s2");
    let Restored::Changed(m) = s2.restore(rec, Some(b"# back\n"), 0) else { panic!("expected Changed") };
    match &m {
        SyncMsg::TextDelta { origin, .. } => assert_ne!(*origin, old_origin),
        _ => panic!("expected a TextDelta"),
    }
    assert!(!s2.is_tombstoned("x.md"));
    match s2.durable("x.md").unwrap().kind {
        DurableKind::TextReborn { superseded, .. } => assert_eq!(superseded, old_ids),
        other => panic!("expected TextReborn, got {other:?}"),
    }

    let a = s2.receive(dup(&old));
    assert!(a.change.is_none());
    match a.replies.as_slice() {
        [SyncMsg::Restore { ids, .. }, SyncMsg::TextDelta { .. }] => assert_eq!(ids, &old_ids),
        _ => panic!("expected [Restore, TextDelta]"),
    }

    let mut s3 = Syncer::new("s3");
    assert!(matches!(s3.restore(s2.durable("x.md").unwrap(), Some(b"# back\n"), 0), Restored::Clean));
    let a3 = s3.receive(dup(&old));
    assert!(matches!(a3.replies.first(), Some(SyncMsg::Restore { .. })));

    // Same for LWW.
    let mut l1 = Syncer::new("l1");
    l1.local_lww("m.toml", b"col=Todo".to_vec(), 1000);
    let old_l = l1.local_delete("m.toml").unwrap();
    let old_l_version = match &old_l {
        SyncMsg::Delete { version, .. } => *version,
        _ => panic!("expected a Delete"),
    };
    let rec_l = l1.durable("m.toml").unwrap();
    let mut l2 = Syncer::new("l2");
    let Restored::Changed(ml) = l2.restore(rec_l, Some(b"col=Done"), 0) else { panic!("expected Changed") };
    match &ml {
        SyncMsg::Lww { version, .. } => assert!(*version > old_l_version),
        _ => panic!("expected an Lww"),
    }
    assert!(matches!(l2.durable("m.toml").unwrap().kind, DurableKind::LwwReborn { .. }));
}

#[test]
fn compare_hello_detects_each_direction() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    sync(&mut a, &mut b);
    assert!(a.compare_hello(&b.hello()).unwrap().consistent());
    assert!(b.compare_hello(&a.hello()).unwrap().consistent());

    a.local_text("n.md", "x\ny");
    assert_eq!(
        b.compare_hello(&a.hello()),
        Some(HelloCmp { we_ahead: false, they_ahead: true })
    );
    assert_eq!(
        a.compare_hello(&b.hello()),
        Some(HelloCmp { we_ahead: true, they_ahead: false })
    );

    a.local_lww("m.toml", b"x".to_vec(), 100);
    assert_eq!(
        b.compare_hello(&a.hello()),
        Some(HelloCmp { we_ahead: false, they_ahead: true })
    );
    assert_eq!(
        a.compare_hello(&b.hello()),
        Some(HelloCmp { we_ahead: true, they_ahead: false })
    );

    sync(&mut a, &mut b);
    assert!(a.compare_hello(&b.hello()).unwrap().consistent());
    assert!(b.compare_hello(&a.hello()).unwrap().consistent());

    assert!(a.compare_hello(&SyncMsg::Resync { path: "x".into() }).is_none());
}

#[test]
fn compare_hello_excluding_leaves_a_path_out_on_both_sides() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    a.local_text("held.md", "x\n");
    sync(&mut a, &mut b);
    // Both hold held.md in sync; a's Hello leaves it out, as a held path is.
    let held = |p: &str| p == "held.md";
    let theirs = b.hello().without_blocked_paths(held).unwrap();
    assert!(!a.compare_hello(&theirs).unwrap().consistent(), "plain: only we hold it");
    assert!(a.compare_hello_excluding(&theirs, held).unwrap().consistent());
    // Their full Hello names it: still consistent, and a real difference elsewhere shows.
    assert!(a.compare_hello_excluding(&b.hello(), held).unwrap().consistent());
    b.local_text("held.md", "x\ny\n");
    assert!(a.compare_hello_excluding(&b.hello(), held).unwrap().consistent());
    b.local_text("other.md", "z\n");
    assert_eq!(
        a.compare_hello_excluding(&b.hello(), held),
        Some(HelloCmp { we_ahead: false, they_ahead: true })
    );
}

#[test]
fn compare_hello_ignores_parked_paths() {
    let mut probe = EgWalkerText::new("s");
    probe.edit_to("one\n");
    let v1 = probe.version();
    probe.edit_to("one\ntwo\n");
    let bad = |path: &str, probe: &EgWalkerText| SyncMsg::TextDelta {
        path: path.into(),
        ops: probe.encode_delta(&v1),
        vv: probe.version_vector(),
        origin: probe.origin(),
    };

    for (path, can_confirm) in [("note.md", true), ("board.md", false)] {
        let mut dst = Syncer::new("d");
        let (_, first) = dst.apply(bad(path, &probe));
        assert!(matches!(first.as_slice(), [SyncMsg::Resync { .. }]));
        let mut fed = 0;
        while dst.parked_paths().is_empty() {
            dst.apply(bad(path, &probe));
            fed += 1;
            assert!(fed < 32, "must park after the cap, not loop forever");
        }
        assert_eq!(dst.parked_paths(), vec![path.to_string()]);

        let mut src = Syncer::new("s");
        src.local_text(path, "one\n");
        src.local_text(path, "one\ntwo\n");

        let cmp = dst.compare_hello(&src.hello()).unwrap();
        assert!(!cmp.they_ahead, "a parked path is ignored by compare_hello");
        assert_eq!(dst.has_caught_up_to(cmp), can_confirm, "parked {path}");
        assert!(src.has_caught_up_to(src.compare_hello(&src.hello()).unwrap()));
    }
}

#[test]
fn independent_same_path_docs_are_inconsistent_both_ways() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    a.local_text("index.md", "# A\n");
    b.local_text("index.md", "# B\n");
    let ab = a.compare_hello(&b.hello()).unwrap();
    assert!(ab.we_ahead && ab.they_ahead);
    let ba = b.compare_hello(&a.hello()).unwrap();
    assert!(ba.we_ahead && ba.they_ahead);
}

#[test]
fn generation_moves_only_on_real_change() {
    let mut a = Syncer::new("a");
    let g0 = a.generation();
    a.local_text("n.md", "hello");
    assert!(a.generation() > g0, "new content bumps generation");
    let g1 = a.generation();
    a.local_text("n.md", "hello");
    assert_eq!(a.generation(), g1, "same content does not bump");

    let mut b = Syncer::new("b");
    let gb0 = b.generation();
    b.local_lww("m.toml", b"x".to_vec(), 100);
    assert!(b.generation() > gb0, "local_lww always bumps");

    let lww = || SyncMsg::Lww { path: "m.toml".into(), version: 100, bytes: b"x".to_vec() };
    let mut c = Syncer::new("c");
    let gc0 = c.generation();
    c.apply(lww());
    assert!(c.generation() > gc0, "a newer Lww bumps on apply");
    let gc1 = c.generation();
    c.apply(lww());
    assert_eq!(c.generation(), gc1, "applying the same Lww twice bumps only once");
    let stale = SyncMsg::Lww { path: "m.toml".into(), version: 1, bytes: b"y".to_vec() };
    c.apply(stale);
    assert_eq!(c.generation(), gc1, "a stale Lww does not bump");

    let mut src = Syncer::new("s");
    let mut dst = Syncer::new("t");
    src.local_text("doc.md", "one").unwrap();
    let ops = src.docs["doc.md"].encode_full();
    let delta = |ops: &[u8]| SyncMsg::TextDelta {
        path: "doc.md".into(),
        ops: ops.to_vec(),
        vv: Vec::new(),
        origin: None,
    };
    let gd0 = dst.generation();
    dst.apply(delta(&ops));
    assert!(dst.generation() > gd0, "a TextDelta with new ops bumps");
    let gd1 = dst.generation();
    dst.apply(delta(&ops));
    assert_eq!(dst.generation(), gd1, "applying it a second time does not bump");

    let g_before_hello = dst.generation();
    let _ = dst.hello();
    assert_eq!(dst.generation(), g_before_hello, "hello() never bumps");
    dst.apply(src.hello());
    assert_eq!(dst.generation(), g_before_hello, "apply(Hello) never bumps");
}
