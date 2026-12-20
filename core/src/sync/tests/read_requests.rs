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
    assert!(!SyncMsg::StratAdvert { path: "a.bin".into(), sv: vec![], reply: true }.is_read_request());
    assert!(SyncMsg::StratAdvert { path: "pic.png".into(), sv: vec![], reply: true }.is_read_request());
    assert!(SyncMsg::StratAdvert { path: "att/PIC.PNG".into(), sv: vec![], reply: false }.is_read_request());
    assert!(!SyncMsg::StratDelta { path: "pic.png".into(), bytes: vec![] }.is_read_request());
    assert!(!SyncMsg::StratDelete { path: "pic.png".into(), ids: vec![], seen: vec![] }.is_read_request());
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

#[test]
fn untrusted_image_strat_advert_replies_without_mutating_state() {
    use crate::file_types::binary::image::{encode_rgba, TileImage};

    let mut a = Syncer::new("member");
    let png = encode_rgba(64, 64, &[255, 0, 0, 255].repeat(64 * 64));
    a.local_image("att/pic.png", &png).expect("member seeds image");
    let before_images = a.images.len();
    let before_answered = a.image_answered.clone();

    // 1. Untrusted GridTo advert addressed to member returns StratDelta for missing tiles,
    //    without mutating images or image_answered.
    let blank = TileImage::new();
    let grid_req = SyncMsg::StratAdvert {
        path: "att/pic.png".into(),
        sv: blank.sv_grid_to("member", "viewer"),
        reply: true,
    };
    let out = a.receive_untrusted_read(grid_req);
    assert!(out.change.is_none());
    assert!(out.save.is_none());
    assert!(
        out.replies.iter().any(|m| matches!(m, SyncMsg::StratDelta { path, .. } if path == "att/pic.png")),
        "member must answer untrusted image GridTo with StratDelta"
    );
    assert_eq!(a.images.len(), before_images);
    assert_eq!(a.image_answered, before_answered);

    // 2. Untrusted DigestFrom advert does not poison image_answered deduplication for real members.
    let digest_req = || SyncMsg::StratAdvert {
        path: "att/pic.png".into(),
        sv: blank.sv_digest_from("viewer"),
        reply: true,
    };
    let out = a.receive_untrusted_read(digest_req());
    assert!(out.change.is_none());
    assert!(out.save.is_none());
    assert!(out.replies.iter().any(|m| matches!(m, SyncMsg::StratAdvert { path, .. } if path == "att/pic.png")));
    assert_eq!(a.image_answered, before_answered, "untrusted advert must not populate image_answered");
    // A real member's identical digest advert still gets answered because image_answered wasn't poisoned.
    let member_out = a.receive(digest_req());
    assert!(member_out.replies.iter().any(|m| matches!(m, SyncMsg::StratAdvert { path, .. } if path == "att/pic.png")));

    // 3. Untrusted non-image StratAdvert and image StratDelta are ignored.
    let non_img = a.receive_untrusted_read(SyncMsg::StratAdvert {
        path: "x.md".into(),
        sv: blank.sv_digest_from("viewer"),
        reply: true,
    });
    assert!(non_img.change.is_none() && non_img.replies.is_empty() && non_img.save.is_none());
    let delta = a.receive_untrusted_read(SyncMsg::StratDelta {
        path: "att/new.png".into(),
        bytes: vec![1, 2, 3],
    });
    assert!(delta.change.is_none() && delta.replies.is_empty() && delta.save.is_none());
    assert!(!a.images.contains_key("att/new.png"));

    // 4. Tombstoned image advert re-asserts Delete without mutating image_answered.
    a.local_delete("att/pic.png");
    a.image_answered.clear();
    let tomb_req = || SyncMsg::StratAdvert {
        path: "att/pic.png".into(),
        sv: blank.sv_digest_from("viewer"),
        reply: true,
    };
    let tomb_out = a.receive_untrusted_read(tomb_req());
    assert!(tomb_out.replies.iter().any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == "att/pic.png")));
    assert!(a.image_answered.is_empty(), "tombstone reassert for untrusted reader must not poison image_answered");
    let member_tomb = a.receive(tomb_req());
    assert!(member_tomb.replies.iter().any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == "att/pic.png")));
}

#[test]
fn link_viewer_hello_first_image_convergence() {
    use crate::file_types::binary::image::encode_rgba;
    use crate::security::auth_session::{AuthConfig, AuthSession};
    use crate::security::epoch::AccessMode;
    use crate::security::identity::{BoardBinding, DeviceKey};

    let binding = BoardBinding::legacy([0x42; 32]);
    let mut member_auth = AuthSession::with_identity(DeviceKey::from_seed(&[1; 32]), binding, AuthConfig::native());
    let mut viewer_auth = AuthSession::with_identity(DeviceKey::from_seed(&[2; 32]), binding, AuthConfig::native());
    let claim = member_auth.claim(None).expect("member claims");
    let access = member_auth.set_access(AccessMode::LinkViewer, [7; 16]).expect("set LinkViewer");
    for (_, m) in claim.send.into_iter().chain(access.send) {
        let _ = viewer_auth.accept(m, 100);
    }
    assert!(viewer_auth.view_only());

    let mut member = Syncer::new("member");
    let mut viewer = Syncer::new("viewer");
    let png = encode_rgba(64, 64, &[10, 120, 220, 255].repeat(64 * 64));
    member.local_image("att/pic.png", &png).expect("member seeds image");

    // Hello-first exchange (no full_state()):
    // 1. Viewer sends Hello -> member answers with StratAdvert(DigestFrom).
    let hello = viewer_auth.sign_mesh(viewer.hello()).expect("viewer signs Hello");
    let fx = member_auth.accept(hello, 200);
    assert!(fx.admitted_sync.is_empty());
    assert_eq!(fx.read_only_sync.len(), 1);
    let digest_adverts: Vec<MeshMsg> = fx
        .read_only_sync
        .into_iter()
        .flat_map(|(m, _)| member.receive_untrusted_read(m).replies)
        .filter_map(|r| member_auth.sign_mesh(r))
        .collect();
    assert!(!digest_adverts.is_empty(), "member must answer Hello with image StratAdvert");

    // 2. Viewer receives StratAdvert(DigestFrom) -> replies with StratAdvert(GridTo).
    let viewer_replies: Vec<SyncMsg> = digest_adverts
        .into_iter()
        .flat_map(|m| viewer_auth.accept(m, 300).admitted_sync)
        .flat_map(|(m, _)| viewer.receive(m).replies)
        .collect();
    let grid_adverts: Vec<MeshMsg> = viewer_replies
        .into_iter()
        .filter_map(|r| viewer_auth.sign_mesh(r))
        .collect();
    assert!(!grid_adverts.is_empty(), "view_only viewer must sign image StratAdvert(GridTo)");

    // 3. Member admits viewer's StratAdvert(GridTo) as read-only -> replies with StratDelta.
    let member_replies: Vec<SyncMsg> = grid_adverts
        .into_iter()
        .flat_map(|m| {
            let fx = member_auth.accept(m, 400);
            assert!(fx.admitted_sync.is_empty(), "viewer StratAdvert must never be admitted as a write");
            fx.read_only_sync
        })
        .flat_map(|(m, _)| member.receive_untrusted_read(m).replies)
        .collect();
    let deltas: Vec<MeshMsg> = member_replies
        .into_iter()
        .filter_map(|r| member_auth.sign_mesh(r))
        .collect();
    assert!(!deltas.is_empty(), "member must answer viewer StratAdvert(GridTo) with StratDelta");

    // 4. Viewer receives StratDelta -> reconstructs the exact PNG.
    let mut reconstructed = None;
    for m in deltas {
        for (sync_msg, _) in viewer_auth.accept(m, 500).admitted_sync {
            if let Some(Change::Write { path, bytes }) = viewer.receive(sync_msg).change {
                if path == "att/pic.png" {
                    reconstructed = Some(bytes);
                }
            }
        }
    }
    assert_eq!(reconstructed.as_deref(), Some(png.as_slice()), "viewer must reconstruct full PNG");
}
