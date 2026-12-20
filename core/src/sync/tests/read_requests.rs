use crate::sync::*;

#[test]
fn a_readers_hello_is_never_ahead_of_a_member_but_escalates_a_view_only_peer() {
    let ahead = HelloCmp { we_ahead: false, they_ahead: true };
    assert!(ahead.from_reader(false).unwrap().consistent(), "a member settles with a reader");
    assert!(ahead.from_reader(true).is_none(), "a view-only peer doesn't count an ahead reader");
    let behind = HelloCmp { we_ahead: true, they_ahead: false };
    let c = behind.from_reader(true).unwrap();
    assert!(c.we_ahead && !c.they_ahead);
}

#[test]
fn only_hello_and_resync_are_read_requests() {
    assert!(SyncMsg::Hello { versions: vec![], lww_versions: vec![] }.is_read_request());
    assert!(SyncMsg::Resync { path: "x.md".into() }.is_read_request());
    assert!(!SyncMsg::Lww { path: "s.bin".into(), version: 1, bytes: vec![] }.is_read_request());
    assert!(!SyncMsg::TextDelta {
        path: "x.md".into(),
        ops: vec![],
        vv: vec![],
        origin: Default::default(),
    }
    .is_read_request());
    assert!(!SyncMsg::Delete {
        path: "x.md".into(),
        ids: vec![],
        seen: vec![],
        origin: Default::default(),
        vv: vec![],
        version: 0,
    }
    .is_read_request());
    assert!(!SyncMsg::Restore { path: "x.md".into(), ids: vec![] }.is_read_request());
    assert!(!SyncMsg::StratAdvert { path: "x.md".into(), sv: vec![], reply: true }.is_read_request());
    assert!(!SyncMsg::StateDigest { digest: [0u8; 32] }.is_read_request());
    assert!(!SyncMsg::ResyncRequest.is_read_request());
}

#[test]
fn recovery_hello_does_not_advance_blocked_peer_vectors() {
    let mut committed = Syncer::new("committed");
    let mut local = Syncer::new("local");
    for path in ["blocked.md", "missing-from-hello.md", "live.md"] {
        committed.local_text(path, "committed text").unwrap();
        local.import_committed_text(&committed.durable(path).unwrap()).unwrap();
    }
    let mut peer = Syncer::new("peer");
    peer.local_text("blocked.md", "unseen remote text").unwrap();
    peer.local_text("live.md", "unseen remote text").unwrap();

    let result = local.receive_with_blocked_paths(peer.hello(), |path| path != "live.md");
    assert!(!local.peer_vv.contains_key("blocked.md"), "do not learn a blocked path's advertised tip");
    assert!(!local.peer_vv.contains_key("missing-from-hello.md"), "do not optimistically advance for a blocked reply");
    assert!(local.peer_vv["live.md"].iter().any(|(agent, _)| agent == "peer"));
    assert!(result.replies.iter().any(|msg| msg.path() == Some("live.md")));
    assert!(result.replies.iter().all(|msg| msg.path() == Some("live.md")));
}

#[test]
fn untrusted_hello_is_answered_without_advancing_peer_vv() {
    let mut a = Syncer::new("a");
    a.local_text("x.md", "hello");

    let lie = || SyncMsg::Hello { versions: vec![("x.md".into(), vec![("liar".into(), 50)])], lww_versions: vec![] };

    let out = a.receive_untrusted_read(lie());
    assert!(out.change.is_none());
    assert!(out.save.is_none());
    assert!(!a.peer_vv.get("x.md").is_some_and(|vv| vv.contains(&("liar".to_string(), 50))));

    a.receive(lie());
    assert!(a.peer_vv.get("x.md").is_some_and(|vv| vv.contains(&("liar".to_string(), 50))));
}

#[test]
fn untrusted_hello_still_replies() {
    let mut a = Syncer::new("a");
    a.local_text("x.md", "hello");

    let out = a.receive_untrusted_read(SyncMsg::Hello { versions: vec![], lww_versions: vec![] });
    assert!(out.replies.iter().any(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == "x.md")));
}

#[test]
fn untrusted_read_ignores_writes() {
    let mut a = Syncer::new("a");
    let out = a.receive_untrusted_read(SyncMsg::Lww { path: "s.bin".into(), version: 5, bytes: b"x".to_vec() });
    assert!(out.change.is_none());
    assert!(out.replies.is_empty());
    assert!(out.save.is_none());
    let SyncMsg::Hello { lww_versions, .. } = a.hello() else { panic!("not a Hello") };
    assert!(!lww_versions.iter().any(|(p, _)| p == "s.bin"));
}

#[test]
fn defer_conflicts_adopts_the_remote_doc() {
    {
        let mut z = Syncer::new("zzz");
        let y = {
            let mut y = Syncer::new("aaa");
            y.local_text("board.md", "theirs");
            y
        };
        z.local_text("board.md", "mine");
        let delta = y.full_state().into_iter().find(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == "board.md")).unwrap();
        let out = z.receive(delta);
        assert!(out.change.is_none(), "zzz wins without deferral");
    }
    {
        let mut z = Syncer::new("zzz");
        let y = {
            let mut y = Syncer::new("aaa");
            y.local_text("board.md", "theirs");
            y
        };
        z.local_text("board.md", "mine");
        z.set_defer_conflicts(true);
        let delta = y.full_state().into_iter().find(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == "board.md")).unwrap();
        let out = z.receive(delta);
        match out.change {
            Some(Change::Write { bytes, .. }) => assert_eq!(bytes, b"theirs"),
            other => panic!("expected an adopted write, got {other:?}"),
        }
    }
}
