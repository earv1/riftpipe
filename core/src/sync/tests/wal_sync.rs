use crate::sync::*;

fn dup(m: &SyncMsg) -> SyncMsg {
    postcard::from_bytes(&postcard::to_allocvec(m).unwrap()).unwrap()
}

fn wal_msgs(replies: &[SyncMsg]) -> Vec<&SyncMsg> {
    replies.iter().filter(|m| matches!(m, SyncMsg::WalFrames { .. })).collect()
}

fn frame_count(msgs: &[&SyncMsg]) -> usize {
    msgs.iter().map(|m| if let SyncMsg::WalFrames { frames, .. } = m { frames.len() } else { 0 }).sum()
}

fn at_lines(text: &str) -> usize {
    text.lines().filter(|l| l.starts_with('@')).count()
}

#[test]
fn local_append_reaches_a_peer_and_materializes() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    let m = a.local_wal("log.wal", &["x", "y"]).unwrap();
    let r = b.receive(m);
    match r.change {
        Some(Change::Write { path, bytes }) => {
            assert_eq!(path, "log.wal");
            assert_eq!(at_lines(&String::from_utf8(bytes).unwrap()), 2);
        }
        other => panic!("expected a Write, got {other:?}"),
    }
    assert!(r.save.is_none(), "a .wal file keeps no durable record");
    assert_eq!(b.wal_text("log.wal"), a.wal_text("log.wal"));
}

#[test]
fn hello_pulls_missing_frames_both_ways() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    a.local_wal("log.wal", &["a1"]).unwrap();
    a.local_wal("log.wal", &["a2"]).unwrap();
    b.local_wal("log.wal", &["b1"]).unwrap();

    let to_b = a.receive(b.hello()).replies;
    let to_b = wal_msgs(&to_b);
    assert_eq!(frame_count(&to_b), 2, "A answers with its 2 frames");
    for m in to_b {
        b.receive(dup(m));
    }
    let to_a = b.receive(a.hello()).replies;
    let to_a = wal_msgs(&to_a);
    assert_eq!(frame_count(&to_a), 1, "B answers with the frame A lacks");
    for m in to_a {
        a.receive(dup(m));
    }
    assert_eq!(a.wal_text("log.wal"), b.wal_text("log.wal"));
    assert!(a.compare_hello(&b.hello()).unwrap().consistent());
    assert!(b.compare_hello(&a.hello()).unwrap().consistent());
}

#[test]
fn compare_hello_wal_directions() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    a.local_wal("log.wal", &["x"]).unwrap();
    let c = b.compare_hello(&a.hello()).unwrap();
    assert!(c.they_ahead && !c.we_ahead);
    let c = a.compare_hello(&b.hello()).unwrap();
    assert!(c.we_ahead && !c.they_ahead);
    b.receive(a.full_state().remove(0));
    assert!(a.compare_hello(&b.hello()).unwrap().consistent());
    assert!(b.compare_hello(&a.hello()).unwrap().consistent());
}

#[test]
fn gapped_frames_wait_and_are_repaired_by_hello() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    a.local_wal("log.wal", &["1"]).unwrap();
    a.local_wal("log.wal", &["2"]).unwrap();
    let third = a.local_wal("log.wal", &["3"]).unwrap();
    let r = b.receive(third);
    assert!(r.change.is_none() && r.replies.is_empty() && r.save.is_none(), "a gapped frame waits");
    let SyncMsg::Hello { versions, .. } = b.hello() else { unreachable!() };
    assert!(versions.iter().all(|(p, _)| p != "log.wal"), "no contiguous prefix to advertise");

    let replies = a.receive(b.hello()).replies;
    let replies = wal_msgs(&replies);
    assert_eq!(frame_count(&replies), 3);
    for m in replies {
        b.receive(dup(m));
    }
    assert_eq!(b.wal_text("log.wal"), a.wal_text("log.wal"));
    assert_eq!(at_lines(&b.wal_text("log.wal").unwrap()), 3);
}

#[test]
fn view_is_deterministic_across_arrival_orders() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    let mut c = Syncer::new("c");
    let mut sent = Vec::new();
    for i in 0..3 {
        sent.push(a.local_wal("log.wal", &[&format!("a{i}")]).unwrap());
        sent.push(b.local_wal("log.wal", &[&format!("b{i}")]).unwrap());
    }
    for m in sent.iter().rev() {
        c.receive(dup(m));
    }
    for m in &sent {
        a.receive(dup(m));
        b.receive(dup(m));
    }
    let ta = a.wal_text("log.wal").unwrap();
    assert_eq!(at_lines(&ta), 6);
    assert_eq!(b.wal_text("log.wal").unwrap(), ta);
    assert_eq!(c.wal_text("log.wal").unwrap(), ta);
    let last = |s: &Syncer| s.wal_entries("log.wal").last().map(|f| f.payload.clone());
    assert_eq!(last(&a), last(&b));
    assert_eq!(last(&a), last(&c));
}

#[test]
fn full_state_catches_up_a_fresh_peer() {
    let mut a = Syncer::new("a");
    a.local_wal("log.wal", &["x", "y", "z"]).unwrap();
    a.local_text("n.md", "hi");
    let mut fresh = Syncer::new("f");
    for m in a.full_state() {
        fresh.receive(m);
    }
    assert_eq!(fresh.wal_text("log.wal"), a.wal_text("log.wal"));
}

#[test]
fn observe_frames_raw_lines_and_keeps_the_tail() {
    let mut a = Syncer::new("a");
    let obs = a.wal_observe("log.wal", "@junk\nhello\n\\@at\npartial");
    let Some(SyncMsg::WalFrames { frames, .. }) = &obs.msg else { panic!("expected WalFrames") };
    let payloads: Vec<&[u8]> = frames.iter().map(|f| f.payload.as_slice()).collect();
    assert_eq!(payloads, vec![&b"hello"[..], &b"@at"[..]]);
    assert!(obs.rewrite);
    assert!(obs.text.ends_with("partial"));
    assert_eq!(at_lines(&obs.text), 2);
    assert_eq!(obs.rejected, 0);
    assert_eq!(obs.junk, 1, "the malformed @ line is reported, not dropped silently");

    let again = a.wal_observe("log.wal", &obs.text);
    assert!(again.msg.is_none());
    assert!(!again.rewrite);
}

#[test]
fn equivocation_is_detected_and_repaired_by_hello() {
    let frame = |payload: &[u8]| crate::file_types::wal::Frame { writer: "w".into(), seq: 0, deps: vec![], payload: payload.to_vec() };
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    a.receive(SyncMsg::WalFrames { path: "log.wal".into(), frames: vec![frame(b"a longer payload")] });
    b.receive(SyncMsg::WalFrames { path: "log.wal".into(), frames: vec![frame(b"q")] });
    let c = a.compare_hello(&b.hello()).unwrap();
    assert!(c.we_ahead && c.they_ahead, "same watermarks, different frames: both sides re-send");
    for m in wal_msgs(&b.receive(a.hello()).replies) {
        a.receive(dup(m));
    }
    for m in wal_msgs(&a.receive(b.hello()).replies) {
        b.receive(dup(m));
    }
    assert_eq!(a.wal_text("log.wal"), b.wal_text("log.wal"));
    assert_eq!(a.wal_entries("log.wal")[0].payload, b"q", "the smaller encoding wins");
    assert!(a.compare_hello(&b.hello()).unwrap().consistent());
    assert!(b.compare_hello(&a.hello()).unwrap().consistent());
}

#[test]
fn forged_future_frame_cant_freeze_our_appends() {
    let mut a = Syncer::new("a");
    let forged = crate::file_types::wal::Frame { writer: "a".into(), seq: 7, deps: vec![], payload: b"forged".to_vec() };
    a.receive(SyncMsg::WalFrames { path: "log.wal".into(), frames: vec![forged] });
    a.local_wal("log.wal", &["mine"]).unwrap();
    let entries = a.wal_entries("log.wal");
    assert_eq!(entries.len(), 1, "our append linearizes; the forged one waits on its gap");
    assert_eq!((entries[0].seq, entries[0].payload.as_slice()), (0, &b"mine"[..]));
}

#[test]
fn bulk_raw_appends_are_linear() {
    // `cat big >> log.wal`: framing k raw lines must not re-linearize the log per line.
    let mut a = Syncer::new("a");
    let text: String = (0..20_000).map(|i| format!("line {i}\n")).collect();
    let t = std::time::Instant::now();
    let obs = a.wal_observe("log.wal", &text);
    let took = t.elapsed();
    let Some(SyncMsg::WalFrames { frames, .. }) = obs.msg else { panic!("expected frames") };
    assert_eq!(frames.len(), 20_000);
    assert_eq!(a.wal_entries("log.wal").len(), 20_000);
    assert!(frames[1..].iter().all(|f| f.deps == vec![(f.writer.clone(), f.seq - 1)]));
    assert!(took < std::time::Duration::from_secs(10), "framing 20k raw lines took {took:?}");
}

#[test]
fn observe_never_replaces_a_held_frame() {
    let mut a = Syncer::new("a");
    a.local_wal("log.wal", &["a long payload"]).unwrap();
    let held = a.wal_text("log.wal").unwrap();
    // An edit of the held line to a payload with a SMALLER encoding (equivocation would let
    // it win): a local snapshot must never rewrite history.
    let edited = held.replace("a long payload", "x");
    let obs = a.wal_observe("log.wal", &edited);
    assert!(obs.msg.is_none(), "nothing new to broadcast");
    assert!(obs.rewrite, "the file is restored from the held frame");
    assert_eq!(obs.text, held);
    assert_eq!(a.wal_text("log.wal").unwrap(), held);
}

#[test]
fn observe_rejects_oversized_raw_lines() {
    let mut a = Syncer::new("a");
    let big = "x".repeat(crate::file_types::wal::WAL_MAX_PAYLOAD + 1) + "\n";
    let obs = a.wal_observe("log.wal", &big);
    assert_eq!(obs.rejected, 1);
    assert!(obs.msg.is_none());
    assert!(a.wal_text("log.wal").is_none());
}

#[test]
fn local_wal_refuses_bad_input() {
    let mut a = Syncer::new("a");
    assert!(a.local_wal("a.md", &["x"]).is_none());
    assert!(a.local_wal(".x/log.wal", &["x"]).is_none());
    assert!(a.local_wal("log.wal", &["a\nb"]).is_none());
    assert!(a.local_wal("log.wal", &[]).is_none());

    let mut spaced = Syncer::new("a b");
    let Some(SyncMsg::WalFrames { frames, .. }) = spaced.local_wal("log.wal", &["x"]) else {
        panic!("expected WalFrames")
    };
    assert!(crate::file_types::wal::valid_writer(&frames[0].writer));
}

#[test]
fn wal_paths_never_tombstone() {
    let mut a = Syncer::new("a");
    a.local_wal("log.wal", &["x"]).unwrap();
    let before = a.wal_text("log.wal");
    assert!(a.local_delete("log.wal").is_none());
    let del = SyncMsg::Delete {
        path: "log.wal".into(),
        ids: vec![1],
        seen: vec![],
        origin: None,
        vv: vec![],
        version: 0,
    };
    let r = a.receive(del);
    assert!(r.change.is_none() && r.replies.is_empty() && r.save.is_none());
    let r = a.receive(SyncMsg::Restore { path: "log.wal".into(), ids: vec![1] });
    assert!(r.change.is_none() && r.replies.is_empty() && r.save.is_none());
    assert!(!a.is_tombstoned("log.wal"));
    assert!(a.tombstoned_paths().is_empty());
    assert_eq!(a.wal_text("log.wal"), before);
    assert!(a.durable("log.wal").is_none());
    let rec = DurablePath { path: "log.wal".into(), kind: DurableKind::Lww { version: 1 }, disk: [0; 32] };
    assert!(matches!(a.restore(rec, Some(b"x"), 0), Restored::Unusable));
}

#[test]
fn v6_lww_copy_of_a_wal_path_is_ignored() {
    let mut a = Syncer::new("a");
    let r = a.receive(SyncMsg::Lww { path: "log.wal".into(), version: 5, bytes: b"x".to_vec() });
    assert!(r.change.is_none());
    let SyncMsg::Hello { lww_versions, .. } = a.hello() else { unreachable!() };
    assert!(lww_versions.is_empty());
    let empty = Syncer::new("e");
    let cmp = empty.compare_hello(&SyncMsg::Hello { versions: vec![], lww_versions: vec![("log.wal".into(), 5)] });
    assert!(cmp.unwrap().consistent());
}

#[test]
fn invalid_frames_are_dropped() {
    let mut a = Syncer::new("a");
    let bad = vec![
        crate::file_types::wal::Frame { writer: "w".into(), seq: 0, deps: vec![], payload: b"a\nb".to_vec() },
        crate::file_types::wal::Frame { writer: "a b".into(), seq: 0, deps: vec![], payload: b"x".to_vec() },
    ];
    let r = a.receive(SyncMsg::WalFrames { path: "log.wal".into(), frames: bad });
    assert!(r.change.is_none() && r.replies.is_empty() && r.save.is_none());
    assert!(a.wal_text("log.wal").is_none());
}

#[test]
fn frames_past_the_per_message_cap_are_dropped() {
    let mut a = Syncer::new("a");
    let frames: Vec<crate::file_types::wal::Frame> = (0..WAL_MAX_FRAMES_PER_MSG as u64 + 10)
        .map(|seq| crate::file_types::wal::Frame { writer: "w".into(), seq, deps: vec![], payload: b"x".to_vec() })
        .collect();
    a.receive(SyncMsg::WalFrames { path: "log.wal".into(), frames });
    assert_eq!(a.wal_entries("log.wal").len(), WAL_MAX_FRAMES_PER_MSG);
}

#[test]
fn duplicate_frames_move_nothing() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    let m = a.local_wal("log.wal", &["x"]).unwrap();
    assert!(b.receive(dup(&m)).change.is_some());
    let g = b.generation();
    let r = b.receive(m);
    assert!(r.change.is_none() && r.replies.is_empty() && r.save.is_none());
    assert_eq!(b.generation(), g);
}

#[test]
fn duplicate_wal_frames_returns_no_change() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    let m0 = a.local_wal("log.wal", &["first"]).unwrap();
    let m1 = a.local_wal("log.wal", &["second"]).unwrap();
    assert!(matches!(b.receive(dup(&m0)).change, Some(Change::Write { .. })));
    assert!(matches!(b.receive(dup(&m1)).change, Some(Change::WalAppend { .. })));
    assert!(b.receive(m0).change.is_none());
    assert!(b.receive(m1).change.is_none());
}

#[test]
fn monotonic_tail_append_returns_wal_append_delta_only() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    let m0 = a.local_wal("log.wal", &["first"]).unwrap();
    let m1 = a.local_wal("log.wal", &["second"]).unwrap();

    let Some(Change::Write { path, bytes: mut disk }) = b.receive(m0).change else {
        panic!("first batch must be Change::Write");
    };
    assert_eq!(path, "log.wal");

    let Some(Change::WalAppend { path, bytes: delta }) = b.receive(m1).change else {
        panic!("monotonic tail batch must be Change::WalAppend");
    };
    assert_eq!(path, "log.wal");
    let full = b.wal_canonical_bytes("log.wal").unwrap();
    assert!(delta.len() < full.len(), "delta must be strictly smaller than full file");
    disk.extend_from_slice(&delta);
    assert_eq!(disk, full);
}

#[test]
fn out_of_order_concurrent_backfill_returns_full_write() {
    let mut a = Syncer::new("a");
    let mut b = Syncer::new("b");
    let mut c = Syncer::new("c");
    // Writer "b" lands first on c, then concurrent writer "a" (no dep on "b") lands -> must FullRewrite.
    let mb = b.local_wal("log.wal", &["from-b"]).unwrap();
    let ma = a.local_wal("log.wal", &["from-a"]).unwrap();

    assert!(matches!(c.receive(mb).change, Some(Change::Write { .. })));
    let Some(Change::Write { path, bytes }) = c.receive(ma).change else {
        panic!("concurrent backfill must emit Change::Write");
    };
    assert_eq!(path, "log.wal");
    assert_eq!(bytes, c.wal_canonical_bytes("log.wal").unwrap());
}
