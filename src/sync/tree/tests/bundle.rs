use super::*;

#[test]
fn server_auth_holdback_refuses_link_editor_fallback() {
    let founder = DeviceKey::from_seed(&[0x11; 32]);
    let server = DeviceKey::from_seed(&[0x22; 32]);
    let board = riftpipe_core::security::crypto::BoardSecret::Legacy([0x33; 32]);
    let binding = BoardBinding::from_secret(&board);

    let mut peer = TreePeer::new();
    peer.set_board(binding);
    peer.set_identity(server, true);
    peer.set_auth_caught_up(false);
    assert!(!peer.is_auth_caught_up());

    assert!(peer.add_trust(founder.genesis()));
    assert!(peer.add_trust(founder.set_access(AccessMode::LinkEditor, 1, [1; 16])));
    assert_eq!(
        peer.mode(),
        AccessMode::Restricted,
        "claimed board must not fall back to LinkEditor while !server_auth_caught_up"
    );

    peer.set_auth_caught_up(true);
    assert!(peer.is_auth_caught_up());
    assert_eq!(peer.mode(), AccessMode::LinkEditor);
}

#[test]
fn ingest_request_limited_enforces_session_and_caller_caps_and_overflow() {
    let d = dir("request-limited");
    let mut peer = founder_peer();
    let mut by_caller = HashMap::new();
    let mut total = 0usize;

    let req = |seed: u8| {
        let k = DeviceKey::from_seed(&[seed; 32]);
        JoinRequest::create(&k, format!("dev{seed}"))
    };

    // Caller 1 gets 1 deposit; a second distinct device from caller 1 is rejected.
    peer.ingest_request_limited(req(10), [1; 32], &d, &mut by_caller, &mut total);
    peer.ingest_request_limited(req(11), [1; 32], &d, &mut by_caller, &mut total);
    assert_eq!(peer.pending_requests().len(), 1);
    assert_eq!(total, 1);

    // Callers 2..=4 bring total to 4; caller 5 hits the session cap of 4.
    peer.ingest_request_limited(req(12), [2; 32], &d, &mut by_caller, &mut total);
    peer.ingest_request_limited(req(13), [3; 32], &d, &mut by_caller, &mut total);
    peer.ingest_request_limited(req(14), [4; 32], &d, &mut by_caller, &mut total);
    peer.ingest_request_limited(req(15), [5; 32], &d, &mut by_caller, &mut total);
    assert_eq!(peer.pending_requests().len(), 4);
    assert_eq!(total, 4);

    // Fill inbox to 64 across subsequent wake sessions, then trigger overflow.
    for i in 4..REQUEST_INBOX_CAP {
        let mut c = HashMap::new();
        let mut t = 0usize;
        let mut seed = [0u8; 32];
        seed[0] = (i as u8).wrapping_add(50);
        seed[1] = (i >> 8) as u8;
        let k = DeviceKey::from_seed(&seed);
        peer.ingest_request_limited(
            JoinRequest::create(&k, format!("u{i}")),
            [i as u8; 32],
            &d,
            &mut c,
            &mut t,
        );
    }
    assert_eq!(peer.pending_requests().len(), REQUEST_INBOX_CAP);
    assert!(!peer.inbox_overflow());

    let mut c = HashMap::new();
    let mut t = 0usize;
    peer.ingest_request_limited(req(250), [0xFE; 32], &d, &mut c, &mut t);
    assert!(peer.inbox_overflow(), "65th request sets inbox_overflow");

    // Granting one device keeps inbox_overflow sticky; granting all clears it.
    let ids: Vec<[u8; 32]> = peer.pending_requests().iter().map(|r| r.request.device_id).collect();
    peer.approve_request(ids[0], &d);
    assert!(peer.inbox_overflow(), "sticky while requests remain");
    for id in &ids[1..] {
        peer.approve_request(*id, &d);
    }
    assert!(peer.pending_requests().is_empty());
    assert!(!peer.inbox_overflow(), "clears once inbox is drained empty");
    std::fs::remove_dir_all(&d).ok();
}

#[test]
fn inbox_overflow_message_verifies_and_sets_flag() {
    let d = dir("inbox-overflow-msg");
    let founder_key = DeviceKey::from_seed(&[0x41; 32]);
    let server_key = DeviceKey::from_seed(&[0x42; 32]);
    let intruder_key = DeviceKey::from_seed(&[0x43; 32]);
    let board = riftpipe_core::security::crypto::BoardSecret::Legacy([0x44; 32]);
    let topic = board.topic();
    let binding = BoardBinding::from_secret(&board);

    let mut admin = TreePeer::new();
    admin.set_board(binding);
    admin.set_identity(DeviceKey::from_seed(&[0x41; 32]), true);
    let genesis = founder_key.genesis();
    let grant_srv = founder_key.grant(server_key.id(), Role::Member, [7; 16]);
    assert!(admin.add_trust(genesis.clone()));
    assert!(admin.add_trust(grant_srv.clone()));
    assert!(!admin.inbox_overflow());

    // Unauthorized signer is ignored.
    let forged = sign_inbox_overflow(&intruder_key, &topic);
    admin.authorize_and_apply(forged, &d);
    assert!(!admin.inbox_overflow());

    // Authorized server member sets inbox_overflow.
    let mut srv = TreePeer::new();
    srv.set_board(binding);
    srv.set_identity(server_key, true);
    assert!(srv.add_trust(genesis));
    assert!(srv.add_trust(grant_srv));
    assert!(srv.make_inbox_overflow(&topic).is_none());
    srv.auth.set_inbox_overflow(true);
    let msg = srv.make_inbox_overflow(&topic).expect("signed overflow");
    admin.authorize_and_apply(msg, &d);
    assert!(admin.inbox_overflow());
    std::fs::remove_dir_all(&d).ok();
}

#[test]
fn bundle_snapshot_export_and_restore_roundtrip() {
    let d = dir("bundle-roundtrip");
    let founder_key = DeviceKey::from_seed(&[0x51; 32]);
    let server_key = DeviceKey::from_seed(&[0x52; 32]);
    let joiner_key = DeviceKey::from_seed(&[0x53; 32]);
    let board = riftpipe_core::security::crypto::BoardSecret::Legacy([0x54; 32]);
    let binding = BoardBinding::from_secret(&board);

    let mut peer1 = TreePeer::new();
    peer1.set_board(binding);
    peer1.set_identity(DeviceKey::from_seed(&[0x52; 32]), true);
    peer1.set_auth_caught_up(true);
    assert!(peer1.add_trust(founder_key.genesis()));
    let mut remote = Syncer::new("remote");
    peer1.apply_and_persist(remote.local_text("note.md", "hello\n").unwrap(), &d);
    let req = JoinRequest::create(&joiner_key, "Joiner");
    let mut by_c = HashMap::new();
    let mut tot = 0usize;
    peer1.ingest_request_limited(req.clone(), [9; 32], &d, &mut by_c, &mut tot);

    let snap = peer1.export_bundle_state();
    let bundle = crate::server::bundle::BoardBundleV1 {
        format: crate::server::bundle::FORMAT_V1,
        topic: board.topic(),
        bundle_gen: 1,
        board,
        claimed: snap.claimed,
        auth_caught_up: snap.auth_caught_up,
        inbox_overflow: snap.inbox_overflow,
        durable_paths: snap.durable_paths,
        files: snap.files,
        trust: snap.trust,
        epochs: snap.epochs,
        pending_requests: snap.pending_requests,
        peers: Vec::new(),
    };

    let mut peer2 = TreePeer::new();
    peer2.set_board(binding);
    peer2.set_identity(server_key, true);
    peer2.restore_bundle_state(&bundle);
    assert_eq!(peer2.trust_entries().len(), 1);
    assert_eq!(peer2.pending_requests().len(), 1);
    assert_eq!(peer2.pending_requests()[0].request.device_id, joiner_key.id());
    assert!(peer2.is_auth_caught_up());
    assert_eq!(peer2.export_bundle_state().durable_paths.len(), 1);
    // Materializing into a fresh scratch dir lets subsequent TextDeltas apply cleanly
    // without tripping text recovery ("committed text record disappeared").
    let d2 = dir("bundle-roundtrip-scratch");
    peer2.materialize_bundle_dir(&d2).unwrap();
    assert_eq!(std::fs::read_to_string(d2.join("note.md")).unwrap(), "hello\n");
    peer2.apply_and_persist(remote.local_text("note.md", "hello world\n").unwrap(), &d2);
    assert!(peer2.text.blocked.is_empty(), "restored text path must not be blocked");
    assert_eq!(std::fs::read_to_string(d2.join("note.md")).unwrap(), "hello world\n");
    std::fs::remove_dir_all(&d2).ok();
    std::fs::remove_dir_all(&d).ok();
}
