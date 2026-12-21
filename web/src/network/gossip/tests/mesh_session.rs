use super::{sleep_ms, Collected};
use crate::network::gossip::auth::Auth;
use crate::network::gossip::loop_driver::{
    neighbor_up_catchup, status_json, AuthCompletes, CatchUpSource, LaneResults, LaneTag, Out,
    WindowListener, IDLE_STATUS,
};
use crate::network::gossip::node::{Mesh, Node};
use crate::network::gossip::session::{
    clear_active, gossip_agent, mesh_status, set_active, GossipTreeSync,
};
use crate::network::gossip::store::{
    hex32, load_peer_book, peers_store_key, persist_peer_book, store_hex_postcard, LateLease,
    LateLockGrant, LATE_LOCK_REQUESTED,
};
use crate::network::gossip::text_recovery::{MeshText, Publish};
use crate::sync::recovery::SessionRebirths;
use futures_util::FutureExt;
use iroh::SecretKey;
use iroh_gossip::Event;
use riftpipe_core::network::reconnect::{LinkState, PeerBook};
use riftpipe_core::security::identity::{BoardBinding, DeviceKey};
use riftpipe_core::sync::antientropy::AntiEntropy;
use riftpipe_core::sync::outqueue::{OutQueue, Scope};
use riftpipe_core::sync::session::{MeshEffect, MeshInput, MeshSession, MeshSessionConfig};
use riftpipe_core::sync::{Change, MeshMsg, SyncMsg};
use std::cell::RefCell;
use std::rc::Rc;
use wasm_bindgen_test::*;

/// A lane with no session behind it: enough for [`LaneResults::settle`]'s loss and queue paths.
fn idle_lane() -> Rc<MeshText> {
    let topic = riftpipe_core::security::crypto::generate_secret();
    let (wake, _) = futures_channel::mpsc::unbounded();
    let mesh = Rc::new(RefCell::new(MeshSession::new(
        MeshSessionConfig {
            my_id: [73; 32],
            bootstrap: None,
            seed: 1,
            now_ms: 0,
            online: true,
            rejoin_max_ms: None,
        },
        PeerBook::new(topic),
    )));
    Rc::new(MeshText::new(
        topic,
        Rc::new(RefCell::new(riftpipe_core::sync::Syncer::new("idle"))),
        Rc::new(RefCell::new(Auth::new(DeviceKey::from_seed(&[72; 32]), BoardBinding::legacy(topic)))),
        mesh,
        std::rc::Weak::new(),
        Rc::new(std::cell::Cell::new(false)),
        Out { q: Rc::new(RefCell::new(OutQueue::new())), wake },
        Rc::new(|_| {}),
        SessionRebirths::default(),
        false,
        [73; 32],
    ))
}

#[wasm_bindgen_test]
fn lane_results_count_a_lock_failure_as_a_loss() {
    let lane = idle_lane();
    let mut ae = AntiEntropy::new(0, 1);
    let mut results = LaneResults::default();
    let mut auth_completes = AuthCompletes::default();
    for catch_up in [None, Some(CatchUpSource::Host)] {
        let losses = auth_completes.losses;
        results.settle(&lane, &mut ae, &mut auth_completes, 0, LaneTag::Message { from: [3; 32], catch_up, losses }, Err(()));
    }
    assert_eq!(ae.stats().losses, 2, "a message batch that can't take the lock drops its messages");
    assert_eq!(auth_completes.losses, 2, "a trust entry among them too: the claim wait counts it");
    results.settle(&lane, &mut ae, &mut auth_completes, 0, LaneTag::Publication(Publish::Hello(Scope::Neighbors)), Err(()));
    assert_eq!(ae.stats().losses, 3, "a Hello that can't take the lock is lost");
    results.settle(&lane, &mut ae, &mut auth_completes, 0, LaneTag::Publication(Publish::Neighbor([3; 32])), Err(()));
    results.settle(&lane, &mut ae, &mut auth_completes, 0, LaneTag::Message { from: [3; 32], catch_up: None, losses: 2 }, Ok(Vec::new()));
    assert_eq!(ae.stats().losses, 3, "a neighbor catch-up failure or a landed message is not a loss");
}

#[wasm_bindgen_test]
fn lane_results_queue_each_publication_once() {
    let lane = idle_lane();
    let mut ae = AntiEntropy::new(0, 1);
    let mut results = LaneResults::default();
    let mut auth_completes = AuthCompletes::default();
    let hello = Publish::Hello(Scope::Neighbors);
    let neighbor = Publish::Neighbor([3; 32]);
    assert!(results.queue(hello) && results.queue(neighbor));
    assert!(results.queue(Publish::Hello(Scope::Swarm)), "a Hello of another scope is another publication");
    assert!(!results.queue(hello) && !results.queue(neighbor), "a queued copy coalesces the next");
    results.settle(&lane, &mut ae, &mut auth_completes, 0, LaneTag::Publication(hello), Ok(Vec::new()));
    assert!(results.queue(hello), "a returned publication can queue again");
    assert!(!results.queue(neighbor), "returning one publication leaves the others queued");
    results.settle(&lane, &mut ae, &mut auth_completes, 0, LaneTag::Publication(neighbor), Err(()));
    assert!(results.queue(neighbor), "a failed publication can queue again");
}

/// The NeighborUp `Hello` goes swarm-wide (a neighbors-only one is lost on an
/// edge both ends hold lazy); the full-state catch-up stays neighbors-only.
#[wasm_bindgen_test]
fn neighbor_up_hello_goes_swarm_wide() {
    let au = Auth::load(DeviceKey::from_seed(&[71; 32]), BoardBinding::legacy(riftpipe_core::security::crypto::generate_secret()));
    let mut sy = riftpipe_core::sync::Syncer::new("nu");
    sy.local_text("a.md", "alpha\n").expect("a local edit");
    let batch = neighbor_up_catchup(&au, &sy, [7; 32], |_| false, false);
    let is_hello = |m: &MeshMsg| match m {
        MeshMsg::Sync(s) => matches!(s, SyncMsg::Hello { .. }),
        MeshMsg::SignedSync(w) => matches!(postcard::from_bytes(&w.payload), Ok(SyncMsg::Hello { .. })),
        _ => false,
    };
    let hellos: Vec<Scope> = batch.iter().filter(|(_, _, m)| is_hello(m)).map(|(s, _, _)| *s).collect();
    assert_eq!(hellos, vec![Scope::Swarm], "exactly one Hello, swarm-wide");
    let content: Vec<Scope> = batch
        .iter()
        .filter(|(_, _, m)| matches!(m, MeshMsg::Sync(_) | MeshMsg::SignedSync(_)) && !is_hello(m))
        .map(|(s, _, _)| *s)
        .collect();
    assert!(content.is_empty(), "Hello-first NeighborUp sends no blind full_state");
    assert!(matches!(batch[0], (Scope::Swarm, None, MeshMsg::Version { .. })), "Version first");
}

#[wasm_bindgen_test]
fn pace_tick_drains_bulk_and_state_digest_triggers_paced_resend() {
    let topic = riftpipe_core::security::crypto::generate_secret();
    let mut session = MeshSession::new(
        MeshSessionConfig {
            my_id: [1; 32],
            bootstrap: None,
            seed: 1,
            now_ms: 0,
            online: true,
            rejoin_max_ms: None,
        },
        PeerBook::new(topic),
    );
    let (wake, _) = futures_channel::mpsc::unbounded();
    let out = Out { q: Rc::new(RefCell::new(OutQueue::new())), wake };
    let mut sy = riftpipe_core::sync::Syncer::new("pacer");
    sy.local_lww("blob.bin", vec![0xAB; 200 * 1024], 1);
    session.enqueue_bulk(Scope::Swarm, sy.full_state());
    assert!(session.has_pending_bulk());

    let mut sent = 0usize;
    for _ in 0..10 {
        if !session.has_pending_bulk() {
            break;
        }
        for eff in session.handle(MeshInput::PaceTick { out_queued_bytes: out.queued_bytes() }) {
            if let MeshEffect::SendBulk { items } = eff {
                for (scope, key, msg) in items {
                    out.push_bulk(scope, key, &MeshMsg::Sync(msg));
                    sent += 1;
                }
            }
        }
    }
    assert!(!session.has_pending_bulk());
    assert!(sent >= 1);

    // StateDigest mismatch -> PublishHello, then after confirmation window -> SendResyncRequest + TriggerPacedFullResend.
    let peer = [2; 32];
    let _ = session.handle(MeshInput::NeighborUp {
        peer,
        neighbors: vec![peer],
        now_ms: 1_000,
        unix_now_secs: 1,
    });
    let local_digest = sy.sync_digest();
    let peer_digest = [0x99; 32];
    let fx1 = session.handle(MeshInput::PeerStateDigest {
        from: peer,
        remote_digest: peer_digest,
        local_digest,
        now_ms: 31_000,
    });
    assert!(fx1.iter().any(|e| matches!(e, MeshEffect::PublishHello { scope: Scope::Neighbors })));
    let fx2 = session.handle(MeshInput::PeerStateDigest {
        from: peer,
        remote_digest: peer_digest,
        local_digest,
        now_ms: 42_000,
    });
    assert!(fx2.iter().any(|e| matches!(e, MeshEffect::SendResyncRequest)));
    assert!(fx2.iter().any(|e| matches!(e, MeshEffect::TriggerPacedFullResend)));

    // catch_up_held suppresses StateDigest and FullResend publication on MeshText.
    let lane = idle_lane();
    lane.set_catch_up_held(true);
    assert!(lane.catch_up_held());
}

#[wasm_bindgen_test]
async fn view_only_lane_ignores_read_only_resync_and_suppresses_digest_publish() {
    use crate::network::gossip::store::TrustAction;
    use crate::network::gossip::text_recovery::LaneRequest;
    use riftpipe_core::security::epoch::AccessMode;

    let topic = riftpipe_core::security::crypto::generate_secret();
    let mut owner = Auth::load(DeviceKey::from_seed(&[201; 32]), BoardBinding::legacy(topic));
    let _ = owner.lock_as_author().expect("claim");
    let _ = owner.set_access(AccessMode::LinkViewer).expect("viewer mode");

    let (owner_wake, _) = futures_channel::mpsc::unbounded();
    let owner_q = Rc::new(RefCell::new(OutQueue::new()));
    let owner_mesh = Rc::new(RefCell::new(MeshSession::new(
        MeshSessionConfig {
            my_id: [201; 32],
            bootstrap: None,
            seed: 1,
            now_ms: 0,
            online: true,
            rejoin_max_ms: None,
        },
        PeerBook::new(topic),
    )));
    let owner_session = Rc::new(());
    let owner_lane = Rc::new(MeshText::new(
        topic,
        Rc::new(RefCell::new(riftpipe_core::sync::Syncer::new("owner"))),
        Rc::new(RefCell::new(owner)),
        owner_mesh,
        Rc::downgrade(&owner_session),
        Rc::new(std::cell::Cell::new(false)),
        Out { q: owner_q, wake: owner_wake },
        Rc::new(|_| {}),
        SessionRebirths::default(),
        false,
        [201; 32],
    ));

    // 1. Authorized owner lane ignores forged signed StateDigest / ResyncRequest from viewer.
    let viewer_key = DeviceKey::from_seed(&[202; 32]);
    let forged_digest = MeshMsg::SignedSync(
        viewer_key.sign_write(postcard::to_allocvec(&SyncMsg::StateDigest { digest: [0xCC; 32] }).unwrap()),
    );
    let forged_req = MeshMsg::SignedSync(
        viewer_key.sign_write(postcard::to_allocvec(&SyncMsg::ResyncRequest).unwrap()),
    );
    let mut pending = vec![
        LaneRequest {
            action: TrustAction::Refresh,
            incoming: Some(forged_digest),
            direct: Some([202; 32]),
            publish: Publish::None,
        },
        LaneRequest {
            action: TrustAction::Refresh,
            incoming: Some(forged_req),
            direct: Some([202; 32]),
            publish: Publish::None,
        },
    ];
    let mut res = Vec::new();
    while !pending.is_empty() {
        let (batch_res, rem) = owner_lane.clone().process_batch(pending).await;
        res.extend(batch_res);
        pending = rem;
    }
    assert!(res.len() == 2 && res.iter().all(|r| r.is_ok()));
    assert!(
        owner_lane.take_resync_signals().is_empty(),
        "unauthorized StateDigest/ResyncRequest must not emit ResyncSignal"
    );

    // Separate board topic in the same browser origin so viewer's device-bound recovery
    // ledger does not collide with owner_lane's persisted ledger above.
    let viewer_topic = riftpipe_core::security::crypto::generate_secret();
    let mut viewer_owner =
        Auth::load(DeviceKey::from_seed(&[201; 32]), BoardBinding::legacy(viewer_topic));
    let mut viewer =
        Auth::load(DeviceKey::from_seed(&[202; 32]), BoardBinding::legacy(viewer_topic));
    let claim = viewer_owner.lock_as_author().expect("claim");
    for m in &claim.send {
        let _ = viewer.accept(postcard::from_bytes(&postcard::to_allocvec(m).unwrap()).unwrap());
    }
    let access = viewer_owner.set_access(AccessMode::LinkViewer).expect("viewer mode");
    for m in &access.send {
        let _ = viewer.accept(postcard::from_bytes(&postcard::to_allocvec(m).unwrap()).unwrap());
    }
    assert!(viewer.view_only());

    let (wake, _) = futures_channel::mpsc::unbounded();
    let q = Rc::new(RefCell::new(OutQueue::new()));
    let mesh = Rc::new(RefCell::new(MeshSession::new(
        MeshSessionConfig {
            my_id: [202; 32],
            bootstrap: None,
            seed: 1,
            now_ms: 0,
            online: true,
            rejoin_max_ms: None,
        },
        PeerBook::new(viewer_topic),
    )));
    let sy = Rc::new(RefCell::new(riftpipe_core::sync::Syncer::new("viewer")));
    sy.borrow_mut().local_lww("local.bin", vec![1, 2, 3], 1);
    let viewer_session = Rc::new(());
    let lane = Rc::new(MeshText::new(
        viewer_topic,
        sy,
        Rc::new(RefCell::new(viewer)),
        mesh.clone(),
        Rc::downgrade(&viewer_session),
        Rc::new(std::cell::Cell::new(false)),
        Out { q: q.clone(), wake },
        Rc::new(|_| {}),
        SessionRebirths::default(),
        false,
        [202; 32],
    ));

    // 2. Publish::StateDigest and Publish::FullResend are suppressed when view_only().
    let mut pub_pending = vec![
        LaneRequest {
            action: TrustAction::Refresh,
            incoming: None,
            direct: None,
            publish: Publish::StateDigest,
        },
        LaneRequest {
            action: TrustAction::Refresh,
            incoming: None,
            direct: None,
            publish: Publish::FullResend,
        },
    ];
    let mut res2 = Vec::new();
    while !pub_pending.is_empty() {
        let (batch_res, rem) = lane.clone().process_batch(pub_pending).await;
        res2.extend(batch_res);
        pub_pending = rem;
    }
    assert!(res2.len() == 2 && res2.iter().all(|r| r.is_ok()));
    assert_eq!(q.borrow().queued_bytes(), 0, "view_only lane must not queue StateDigest");
    assert!(!mesh.borrow().has_pending_bulk(), "view_only lane must not enqueue FullResend");

    // 3. Publish::ResyncRequest on a view_only lane falls back to Hello (never ResyncRequest).
    let req_hello = LaneRequest {
        action: TrustAction::Refresh,
        incoming: None,
        direct: None,
        publish: Publish::ResyncRequest,
    };
    let (res3, rem3) = lane.clone().process_batch(vec![req_hello]).await;
    assert!(rem3.is_empty() && res3.len() == 1 && res3[0].is_ok());
    let (scope, frames) = q.borrow_mut().pop().expect("view_only ResyncRequest falls back to Hello");
    assert_eq!(scope, Scope::Swarm);
    assert_eq!(frames.len(), 1);
    let decoded: MeshMsg = postcard::from_bytes(&frames[0]).unwrap();
    let inner = match decoded {
        MeshMsg::SignedSync(sw) => postcard::from_bytes::<SyncMsg>(&sw.payload).unwrap(),
        _ => panic!("expected SignedSync(Hello)"),
    };
    assert!(matches!(inner, SyncMsg::Hello { .. }), "expected Hello fallback");
}


/// Offline: remembered peers are stored per board — another board's book is
/// never dialed, and a book stored under the wrong board's key is ignored.
#[wasm_bindgen_test]
fn peer_book_persists_per_board() {
    let topic_a = riftpipe_core::security::crypto::generate_secret();
    let topic_b = riftpipe_core::security::crypto::generate_secret();
    let peer = [7u8; 32];
    let mut book = PeerBook::new(topic_a);
    assert!(book.note(peer, [1; 32]));
    persist_peer_book(&book);
    assert_eq!(load_peer_book(&topic_a).ids(), &[peer], "board A remembers its peer");
    assert!(load_peer_book(&topic_b).ids().is_empty(), "board B remembers nothing");

    store_hex_postcard(&peers_store_key(&topic_b), &book);
    let b = load_peer_book(&topic_b);
    assert!(b.ids().is_empty() && b.topic() == topic_b, "a foreign book under B's key is ignored");
}

/// Two browser peers join the same gossip topic (one bootstraps off the other)
/// and a broadcast reaches the other — proves the mesh transport works in-browser
/// over n0's relay. Needs network.
#[wasm_bindgen_test]
async fn gossip_roundtrip_two_peers() {
    // A shared board secret (would ride the share link) derives the topic +
    // frame cipher for both peers.
    let secret = riftpipe_core::security::crypto::generate_secret();
    let host_sk = SecretKey::generate();
    let mut host = Mesh::join(host_sk, riftpipe_core::security::crypto::BoardSecret::Legacy(secret), None).await.expect("host join");
    for _ in 0..200 {
        if !host.addr().addrs.is_empty() {
            break;
        }
        sleep_ms(50).await;
    }

    let join_sk = SecretKey::generate();
    let mut joiner = Mesh::join(join_sk, riftpipe_core::security::crypto::BoardSecret::Legacy(secret), Some(host.addr()))
        .await
        .expect("joiner join");

    // Joiner broadcasts once it sees a neighbor; host must receive it.
    wasm_bindgen_futures::spawn_local(async move {
        while let Some(ev) = joiner.next().await {
            if let Event::NeighborUp(_) = ev {
                let _ = joiner.broadcast(b"ping-over-gossip".to_vec()).await;
            }
        }
    });

    let mut got = None;
    for _ in 0..400 {
        if let Some(Event::Received(m)) = host.next().await {
            got = Some(m.content.to_vec());
            break;
        }
    }
    assert_eq!(
        got.as_deref(),
        Some(&b"ping-over-gossip"[..]),
        "host received the gossip broadcast",
    );
}

/// A file pushed on one peer syncs to another over the gossip mesh — proves
/// tree sync (not just raw bytes) works over gossip.
#[wasm_bindgen_test]
async fn tree_syncs_over_gossip_mesh() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let secret = riftpipe_core::security::crypto::generate_secret();
    let host_sk = SecretKey::generate();
    let host_mesh = Mesh::join(host_sk, riftpipe_core::security::crypto::BoardSecret::Legacy(secret), None).await.expect("host");
    for _ in 0..200 {
        if !host_mesh.addr().addrs.is_empty() {
            break;
        }
        sleep_ms(50).await;
    }
    let host_addr = host_mesh.addr();
    let host_bs = GossipTreeSync::new(host_mesh, riftpipe_core::sync::Syncer::new(gossip_agent()), Rc::new(|_| {}), crate::network::gossip::Auth::load(riftpipe_core::security::identity::DeviceKey::from_seed(&[0u8; 32]), BoardBinding::legacy(riftpipe_core::security::crypto::topic_from_secret(&secret))));

    let join_sk = SecretKey::generate();
    let joiner_mesh = Mesh::join(join_sk, riftpipe_core::security::crypto::BoardSecret::Legacy(secret), Some(host_addr)).await.expect("joiner");
    let got: Collected = Rc::new(RefCell::new(Vec::new()));
    let g = got.clone();
    let _joiner_bs =
        GossipTreeSync::new(joiner_mesh, riftpipe_core::sync::Syncer::new(gossip_agent()), Rc::new(move |c| if let Change::Write { path, bytes } = c { g.borrow_mut().push((path, bytes)) }), crate::network::gossip::Auth::load(riftpipe_core::security::identity::DeviceKey::from_seed(&[0u8; 32]), BoardBinding::legacy(riftpipe_core::security::crypto::topic_from_secret(&secret))));

    // Let the swarm form, then the host pushes a file.
    sleep_ms(2500).await;
    host_bs.push_text("notes/x/doc.md", "# gossip doc\n");

    for _ in 0..300 {
        if got.borrow().iter().any(|(p, _)| p == "notes/x/doc.md") {
            break;
        }
        sleep_ms(50).await;
    }
    assert!(
        got.borrow()
            .iter()
            .any(|(p, b)| p == "notes/x/doc.md" && b == b"# gossip doc\n"),
        "joiner received the file over the gossip mesh: {:?}",
        got.borrow(),
    );
}

/// A file deleted on one peer is removed on another over the gossip mesh: the
/// joiner's handler gets `Change::Remove`. Needs network.
#[wasm_bindgen_test]
async fn gossip_delete_reaches_a_peer() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let secret = riftpipe_core::security::crypto::generate_secret();
    let host_sk = SecretKey::generate();
    let host_mesh = Mesh::join(host_sk, riftpipe_core::security::crypto::BoardSecret::Legacy(secret), None).await.expect("host");
    for _ in 0..200 {
        if !host_mesh.addr().addrs.is_empty() {
            break;
        }
        sleep_ms(50).await;
    }
    let host_addr = host_mesh.addr();
    let auth = || crate::network::gossip::Auth::load(riftpipe_core::security::identity::DeviceKey::from_seed(&[0u8; 32]), BoardBinding::legacy(riftpipe_core::security::crypto::topic_from_secret(&secret)));
    let host_bs = GossipTreeSync::new(host_mesh, riftpipe_core::sync::Syncer::new(gossip_agent()), Rc::new(|_| {}), auth());

    let join_sk = SecretKey::generate();
    let joiner_mesh = Mesh::join(join_sk, riftpipe_core::security::crypto::BoardSecret::Legacy(secret), Some(host_addr)).await.expect("joiner");
    let got: Rc<RefCell<Vec<Change>>> = Rc::new(RefCell::new(Vec::new()));
    let g = got.clone();
    let _joiner_bs =
        GossipTreeSync::new(joiner_mesh, riftpipe_core::sync::Syncer::new(gossip_agent()), Rc::new(move |c| g.borrow_mut().push(c)), auth());

    sleep_ms(2500).await;
    host_bs.push_text("d.md", "# d\n");
    let wrote = |c: &Change| matches!(c, Change::Write { path, .. } if path == "d.md");
    for _ in 0..300 {
        if got.borrow().iter().any(wrote) {
            break;
        }
        sleep_ms(50).await;
    }
    assert!(got.borrow().iter().any(wrote), "joiner received d.md: {:?}", got.borrow());

    host_bs.push_delete("d.md");
    let removed = Change::Remove { path: "d.md".into() };
    for _ in 0..300 {
        if got.borrow().contains(&removed) {
            break;
        }
        sleep_ms(50).await;
    }
    assert!(got.borrow().contains(&removed), "joiner removed d.md within 15 s: {:?}", got.borrow());
}

/// One `Node` serves a board, is torn down, then serves another board — the
/// in-tab switch path: the endpoint is never rebound, and the second topic
/// syncs to a peer that joins it. Needs network.
#[wasm_bindgen_test]
async fn reused_node_switches_topics_without_rebinding() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let a = Node::bind(SecretKey::generate()).await.expect("bind a");
    let s1 = riftpipe_core::security::crypto::generate_secret();
    let m1 = a.join(riftpipe_core::security::crypto::BoardSecret::Legacy(s1), None, &[]).await.expect("a joins board 1");
    let first = GossipTreeSync::new(
        m1,
        riftpipe_core::sync::Syncer::new(gossip_agent()),
        Rc::new(|_| {}),
        Auth::load(DeviceKey::from_seed(&[81; 32]), BoardBinding::legacy(riftpipe_core::security::crypto::topic_from_secret(&s1))),
    );
    drop(first);

    let s2 = riftpipe_core::security::crypto::generate_secret();
    let m2 = a.join(riftpipe_core::security::crypto::BoardSecret::Legacy(s2), None, &[]).await.expect("a joins board 2 on the same endpoint");
    let host = GossipTreeSync::new(
        m2,
        riftpipe_core::sync::Syncer::new(gossip_agent()),
        Rc::new(|_| {}),
        Auth::load(DeviceKey::from_seed(&[82; 32]), BoardBinding::legacy(riftpipe_core::security::crypto::topic_from_secret(&s2))),
    );
    let addr = a.wait_for_addr().await;

    let b = Node::bind(SecretKey::generate()).await.expect("bind b");
    let mb = b.join(riftpipe_core::security::crypto::BoardSecret::Legacy(s2), Some(addr), &[]).await.expect("b joins board 2");
    let got: Collected = Rc::new(RefCell::new(Vec::new()));
    let g = got.clone();
    let _joiner = GossipTreeSync::new(
        mb,
        riftpipe_core::sync::Syncer::new(gossip_agent()),
        Rc::new(move |c| if let Change::Write { path, bytes } = c { g.borrow_mut().push((path, bytes)) }),
        Auth::load(DeviceKey::from_seed(&[82; 32]), BoardBinding::legacy(riftpipe_core::security::crypto::topic_from_secret(&s2))),
    );

    sleep_ms(2500).await;
    host.push_text("switch.md", "# switched\n");
    for _ in 0..300 {
        if got.borrow().iter().any(|(p, _)| p == "switch.md") {
            break;
        }
        sleep_ms(50).await;
    }
    assert!(
        got.borrow().iter().any(|(p, b)| p == "switch.md" && b == b"# switched\n"),
        "the peer on the re-used endpoint's second board got the file: {:?}",
        got.borrow(),
    );
}

/// Dropping a session leaves its topic: a peer on that board sees the
/// re-used endpoint go (NeighborDown) instead of keeping a zombie neighbor
/// that would never answer again.
#[wasm_bindgen_test]
async fn dropped_session_leaves_its_topic() {
    use std::rc::Rc;
    let a = Node::bind(SecretKey::generate()).await.expect("bind a");
    let s1 = riftpipe_core::security::crypto::generate_secret();
    let m1 = a.join(riftpipe_core::security::crypto::BoardSecret::Legacy(s1), None, &[]).await.expect("a joins board 1");
    let first = GossipTreeSync::new(
        m1,
        riftpipe_core::sync::Syncer::new(gossip_agent()),
        Rc::new(|_| {}),
        Auth::load(DeviceKey::from_seed(&[85; 32]), BoardBinding::legacy(riftpipe_core::security::crypto::topic_from_secret(&s1))),
    );
    let addr = a.wait_for_addr().await;
    let b = Node::bind(SecretKey::generate()).await.expect("bind b");
    let mut mb = b.join(riftpipe_core::security::crypto::BoardSecret::Legacy(s1), Some(addr), &[]).await.expect("b joins board 1");

    async fn next_event(m: &mut Mesh, want_up: bool, secs: u32) -> bool {
        let deadline = js_sys::Date::now() + f64::from(secs) * 1000.0;
        while js_sys::Date::now() < deadline {
            let ev = futures_util::select! {
                ev = m.next().fuse() => ev,
                _ = gloo_timers::future::TimeoutFuture::new(500).fuse() => continue,
            };
            match ev {
                Some(Event::NeighborUp(_)) if want_up => return true,
                Some(Event::NeighborDown(_)) if !want_up => return true,
                Some(_) => {}
                None => return false,
            }
        }
        false
    }
    assert!(next_event(&mut mb, true, 20).await, "b meets a on board 1");
    drop(first);
    assert!(next_event(&mut mb, false, 20).await, "a left board 1: b sees it go");
}

/// With no active session, `meshStatus()` reports a safe idle default —
/// not whatever the last session's status happened to be.
/// `dht` mode binds with no n0 address lookup, and with no pkarr relays the
/// board-record task is skipped (nothing to publish to) — the join still works.
#[wasm_bindgen_test]
async fn node_binds_in_dht_mode_without_relays() {
    use crate::network::rendezvous::{DiscoveryMode, WebDiscovery};
    let cfg = WebDiscovery { mode: DiscoveryMode::Dht, pkarr_relays: Some(vec![]), ..Default::default() };
    let node = Node::bind_with(SecretKey::generate(), &cfg).await.expect("bind in dht mode");
    let mesh = node.join(riftpipe_core::security::crypto::BoardSecret::Legacy(riftpipe_core::security::crypto::generate_secret()), None, &[]).await.expect("join");
    assert!(mesh.rendezvous.is_none());
}

#[wasm_bindgen_test]
fn mesh_status_is_idle_without_a_session() {
    clear_active();
    assert_eq!(mesh_status(), r#"{"state":"idle","peers":0}"#);
}

/// Every session start announces its status even when it equals the cell's
/// initial `(Waiting, 0)`, and teardown announces `idle` — so a pill never
/// keeps showing the previous board's "connected" after an in-tab switch.
#[wasm_bindgen_test]
async fn status_events_mark_session_start_and_teardown() {
    use std::cell::RefCell;
    use std::rc::Rc;
    clear_active();
    let seen: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let log = seen.clone();
    let _listen = WindowListener::add("riftpipe:mesh-status", move |e| {
        use wasm_bindgen::JsCast;
        if let Some(d) = e.dyn_ref::<web_sys::CustomEvent>().and_then(|c| c.detail().as_string()) {
            log.borrow_mut().push(d);
        }
    });
    let node = Node::bind(SecretKey::generate()).await.expect("bind");
    let secret = riftpipe_core::security::crypto::generate_secret();
    let mesh = node.join(riftpipe_core::security::crypto::BoardSecret::Legacy(secret), None, &[]).await.expect("join");
    set_active(GossipTreeSync::new(
        mesh,
        riftpipe_core::sync::Syncer::new(gossip_agent()),
        Rc::new(|_| {}),
        Auth::load(DeviceKey::from_seed(&[84; 32]), BoardBinding::legacy(riftpipe_core::security::crypto::topic_from_secret(&secret))),
    ));
    for _ in 0..100 {
        if !seen.borrow().is_empty() {
            break;
        }
        sleep_ms(20).await;
    }
    assert_eq!(seen.borrow().first().map(String::as_str), Some(r#"{"state":"waiting","peers":0}"#));
    clear_active();
    assert_eq!(seen.borrow().last().map(String::as_str), Some(IDLE_STATUS));
}

#[wasm_bindgen_test]
fn status_json_shape() {
    assert_eq!(status_json(LinkState::Connected, 3), r#"{"state":"connected","peers":3}"#);
    assert_eq!(status_json(LinkState::Offline, 0), r#"{"state":"offline","peers":0}"#);
}

#[wasm_bindgen_test]
async fn the_late_lock_cancels_a_departed_waiter_and_hands_over() {
    use std::cell::Cell;
    let topic = riftpipe_core::security::crypto::generate_secret();
    let name = format!("riftpipe-late-{}", hex32(&topic));
    let (holder, grant) = LateLease::start(topic, Rc::new(Cell::new(false)));
    assert_eq!(grant.await, Some(LateLockGrant::Free));
    let (departed, grant) = LateLease::start(topic, Rc::new(Cell::new(false)));
    let (requested, queued) = futures_channel::oneshot::channel();
    LATE_LOCK_REQUESTED.with(|hook| hook.replace(Some((name.clone(), requested))));
    let close = async { queued.await.unwrap(); drop(departed); };
    let (grant, ()) = futures_util::join!(grant, close);
    assert_eq!(grant, None, "the queued request is aborted on teardown");

    let (waiting, grant) = LateLease::start(topic, Rc::new(Cell::new(false)));
    let (requested, queued) = futures_channel::oneshot::channel();
    LATE_LOCK_REQUESTED.with(|hook| hook.replace(Some((name, requested))));
    let release = async { queued.await.unwrap(); drop(holder); };
    let (grant, ()) = futures_util::join!(grant, release);
    assert_eq!(grant, Some(LateLockGrant::AfterWait));
    assert!(waiting.held.get());
}
