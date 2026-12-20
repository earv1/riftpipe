//! REAL integration test for the gossip-mesh driver: two native peers on one
//! machine form the same iroh-gossip swarm a browser board uses (peer A in the
//! browser-host role — subscribed to its OWN topic, no bootstrap — peer B
//! joining via A's EndpointAddr, exactly like `riftpipe connect <browser-link>`),
//! and files converge in BOTH directions through `sync::mesh::run`.
//!
//! Mirrors `tests/networking.rs` structure: multi-thread runtime (iroh's actors
//! need real workers), `online()` + a hard BUDGET so a connectivity stall fails
//! loudly rather than hanging.

use std::path::PathBuf;
use std::time::Duration;

use riftpipe::net::pkarr_relay::LocalPkarrRelay;
use riftpipe::net::rendezvous::{board_key, open_packet, DiscoveryConfig, DiscoveryMode};
use riftpipe::sync::mesh::{load_or_create_host, load_peer_book, JoinOpts, MeshConn};
use riftpipe::sync::status::read_sync_status;
use riftpipe::sync::tree::TreePeer;
use riftpipe_core::network::reconnect::PeerBook;
use riftpipe_core::security::crypto::{topic_from_secret, BoardSecret};
use riftpipe_core::security::identity::BoardBinding;

const BUDGET: Duration = Duration::from_secs(60);

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("riftpipe-mesh-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::canonicalize(&d).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn native_peers_converge_over_gossip_mesh() {
    let da = dir("a");
    let db = dir("b");

    // A shared board secret: it derives the topic (H(secret)) and the frame
    // cipher, so both peers must hold the same one — exactly what the share
    // ticket carries. Peer A = host role (no bootstrap); B joins with the same
    // secret + A's address.
    let secret = riftpipe_core::security::crypto::generate_secret();
    let host = MeshConn::join(BoardSecret::Legacy(secret), None).await.expect("host join");
    // Acquire a relay home + direct addresses so the addr is dialable, like the
    // browser's wait_for_addr / networking.rs's online() preamble.
    let _ = tokio::time::timeout(Duration::from_secs(10), host.endpoint().online()).await;
    let host_addr = {
        let mut addr = host.endpoint().addr();
        for _ in 0..100 {
            if !addr.addrs.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            addr = host.endpoint().addr();
        }
        addr
    };
    assert!(!host_addr.addrs.is_empty(), "host never got a dialable address");
    let ep_a = host.endpoint().clone();

    // A has a file before B arrives (NeighborUp catch-up must ship it) …
    std::fs::create_dir_all(da.join("tickets/tk_1")).unwrap();
    std::fs::write(da.join("tickets/tk_1/card.md"), "# from A\n").unwrap();
    let (tx_a, mut rx_a) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    tx_a.send(da.join("tickets/tk_1/card.md")).unwrap();

    // … and B has one of its own (its NeighborUp catch-up ships it back).
    std::fs::write(db.join("meta.toml"), "column = \"Todo\"\n").unwrap();
    let (tx_b, mut rx_b) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    tx_b.send(db.join("meta.toml")).unwrap();

    let da_task = da.clone();
    let a_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::run(host, &da_task, &mut peer, &mut rx_a, false).await;
    });
    let (db_task, addr) = (db.clone(), host_addr.clone());
    let b_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr, &db_task, &mut peer, &mut rx_b, false).await;
    });

    // Converged when A's file is on B's disk and B's file on A's.
    let (want_b, want_a) = (db.join("tickets/tk_1/card.md"), da.join("meta.toml"));
    tokio::time::timeout(BUDGET, async {
        while !(want_b.is_file() && want_a.is_file()) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("mesh convergence timed out");

    assert_eq!(
        std::fs::read(&want_b).unwrap(),
        b"# from A\n",
        "A's text file arrives on B byte-identical via the CRDT path",
    );
    assert_eq!(
        std::fs::read(&want_a).unwrap(),
        b"column = \"Todo\"\n",
        "B's structural file arrives on A via LWW",
    );

    // Both sessions record their neighbor in `.riftpipe-sync.json` …
    fn connected(d: &std::path::Path) -> bool {
        read_sync_status(d).is_some_and(|s| {
            s.state == "connected" && s.peers >= 1 && s.connected_since.is_some() && s.blocked.is_none()
        })
    }
    tokio::time::timeout(BUDGET, async {
        while !(connected(&da) && connected(&db)) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("both .riftpipe-sync.json say connected");

    // … and leave it alone while nothing changes: the once-a-second control tick doesn't rewrite it.
    let snapshot = |d: &std::path::Path| {
        let f = d.join(riftpipe::sync::status::SYNC_FILE);
        (std::fs::metadata(&f).and_then(|m| m.modified()).unwrap(), std::fs::read(&f).unwrap())
    };
    let (idle_a, idle_b) = (snapshot(&da), snapshot(&db));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(snapshot(&da) == idle_a && snapshot(&db) == idle_b, "an idle session rewrote .riftpipe-sync.json");

    // A session that ends says so, with when it last had a peer …
    a_task.abort();
    let _ = a_task.await;
    ep_a.close().await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !read_sync_status(&da).is_some_and(|s| s.state == "stopped" && s.peers == 0 && s.last_peer_at.is_some()) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("A's .riftpipe-sync.json says stopped once its session ended");

    // … and the peer it left behind is reconnecting, since when it last had one.
    tokio::time::timeout(BUDGET, async {
        while !read_sync_status(&db).is_some_and(|s| {
            s.state == "reconnecting" && s.peers == 0 && s.connected_since.is_none() && s.last_peer_at.is_some()
        }) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("B's .riftpipe-sync.json says reconnecting once A left");

    b_task.abort();
    std::fs::remove_dir_all(&da).ok();
    std::fs::remove_dir_all(&db).ok();
}

/// Wait for a mesh host to acquire a dialable (relay) address.
async fn dialable_addr(conn: &MeshConn) -> iroh::EndpointAddr {
    let _ = tokio::time::timeout(Duration::from_secs(10), conn.endpoint().online()).await;
    let mut addr = conn.endpoint().addr();
    for _ in 0..100 {
        if !addr.addrs.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        addr = conn.endpoint().addr();
    }
    assert!(!addr.addrs.is_empty(), "host never got a dialable address");
    addr
}

/// Feed one file path to a peer's watcher channel so it's pushed on connect.
fn push_file(dir: &std::path::Path, rel: &str, bytes: &[u8]) -> (
    tokio::sync::mpsc::UnboundedSender<PathBuf>,
    tokio::sync::mpsc::UnboundedReceiver<PathBuf>,
) {
    std::fs::write(dir.join(rel), bytes).unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    tx.send(dir.join(rel)).unwrap();
    (tx, rx)
}

/// Device-linking auth END-TO-END over the real gossip mesh: a founder hosts a
/// **restricted** board and grants an authorized device — that device's signed
/// write is accepted and lands on the founder's disk.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restricted_mesh_accepts_an_authorized_writer() {
    use riftpipe_core::security::identity::{DeviceKey, Role};

    let df = dir("ra-founder");
    let db = dir("ra-member");
    let secret = riftpipe_core::security::crypto::generate_secret();

    let host = MeshConn::join(BoardSecret::Legacy(secret), None).await.expect("host join");
    let host_addr = dialable_addr(&host).await;

    // The member's device id (same seed reconstructs the same key on both ends).
    let member_id = DeviceKey::from_seed(&[42u8; 32]).id();

    // Member writes a file that — because it's authorized — must reach the founder.
    let (_tx_b, mut rx_b) = push_file(&db, "member.bin", b"authorized write");
    // The founder has no local file to push — an idle watcher channel.
    let (_tx_a, mut rx_a) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();

    let df_task = df.clone();
    let a_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let founder = DeviceKey::from_seed(&[41u8; 32]);
        peer.set_identity(DeviceKey::from_seed(&[41u8; 32]), true); // restricted
        peer.set_board(BoardBinding::legacy(topic_from_secret(&secret)));
        peer.add_trust(founder.genesis()); // founder = Admin
        peer.add_trust(founder.grant(member_id, Role::Member, [1u8; 16])); // grant the member
        let _ = riftpipe::sync::mesh::run(host, &df_task, &mut peer, &mut rx_a, false).await;
    });
    let (db_task, addr) = (db.clone(), host_addr.clone());
    let b_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        peer.set_identity(DeviceKey::from_seed(&[42u8; 32]), true); // the granted member
        let _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr, &db_task, &mut peer, &mut rx_b, false).await;
    });

    let want = df.join("member.bin");
    tokio::time::timeout(BUDGET, async {
        while !want.is_file() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("an authorized member's signed write should reach the founder");
    assert_eq!(std::fs::read(&want).unwrap(), b"authorized write");

    a_task.abort();
    b_task.abort();
    std::fs::remove_dir_all(&df).ok();
    std::fs::remove_dir_all(&db).ok();
}

/// The security proof, END-TO-END over the real mesh: on a restricted board an
/// UNGRANTED device is connected (it learns the founder's epoch 1 from the
/// catch-up) but is never wrapped in — so it can't READ the founder's sealed
/// file, and its own writes never land on the founder (it holds no key to seal
/// them, and the founder would reject them as unauthorized anyway).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restricted_mesh_rejects_an_unauthorized_writer() {
    use riftpipe_core::security::identity::DeviceKey;

    let df = dir("rr-founder");
    let dc = dir("rr-outsider");
    let secret = riftpipe_core::security::crypto::generate_secret();

    let host = MeshConn::join(BoardSecret::Legacy(secret), None).await.expect("host join");
    let host_addr = dialable_addr(&host).await;

    // Founder writes a file that must NOT reach the outsider (read is gated).
    let (_tx_a, mut rx_a) = push_file(&df, "from_founder.bin", b"members only");
    // Outsider writes a file that must never reach the founder.
    let (_tx_c, mut rx_c) = push_file(&dc, "from_outsider.bin", b"should be dropped");

    let df_task = df.clone();
    let a_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let founder = DeviceKey::from_seed(&[51u8; 32]);
        peer.set_identity(DeviceKey::from_seed(&[51u8; 32]), true); // restricted
        peer.set_board(BoardBinding::legacy(topic_from_secret(&secret)));
        peer.add_trust(founder.genesis()); // founder = Admin; the outsider is NOT granted
        let _ = riftpipe::sync::mesh::run(host, &df_task, &mut peer, &mut rx_a, false).await;
    });
    let (dc_task, addr) = (dc.clone(), host_addr.clone());
    let (stop_c, stop_c_rx) = tokio::sync::oneshot::channel::<()>();
    let c_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        peer.set_identity(DeviceKey::from_seed(&[52u8; 32]), true); // signs, but ungranted
        tokio::select! {
            _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr, &dc_task, &mut peer, &mut rx_c, false) => {}
            _ = stop_c_rx => {}
        }
        peer
    });

    // Ample time to connect, catch up, and (wrongly) exchange content.
    tokio::time::sleep(Duration::from_secs(10)).await;
    let _ = stop_c.send(());
    let c_peer = c_task.await.unwrap();

    assert_eq!(c_peer.epoch_known(), Some(1), "the outsider is connected: it learned the founder's epoch");
    assert_eq!(c_peer.epoch_held(), None, "an ungranted device is never wrapped into the epoch");
    assert!(
        !dc.join("from_founder.bin").exists(),
        "an ungranted device must not READ the restricted founder's content",
    );
    assert!(
        !df.join("from_outsider.bin").exists(),
        "an unauthorized device's write must never land on the restricted founder",
    );

    a_task.abort();
    std::fs::remove_dir_all(&df).ok();
    std::fs::remove_dir_all(&dc).ok();
}

fn hex(b: &[u8; 32]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

async fn wait_for(paths: &[PathBuf], what: &str) {
    tokio::time::timeout(BUDGET, async {
        while !paths.iter().all(|p| p.is_file()) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out: {what}"));
}

/// READ REVOCATION end-to-end over the real mesh: founder grants B and C, both are
/// wrapped into epoch 1 and read the founder's file. The founder revokes C on the
/// LIVE board (the same control file `riftpipe revoke` writes) → rotation to epoch 2
/// wrapped to {founder, B}. New content from the founder and from B reaches the other;
/// C — still connected, still holding epoch 1 — decrypts none of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restricted_mesh_revoked_device_loses_read_after_rotation() {
    use riftpipe_core::security::identity::{DeviceKey, Role};
    let (df, db, dc) = (dir("rv-founder"), dir("rv-member"), dir("rv-revoked"));
    let secret = riftpipe_core::security::crypto::generate_secret();
    let host = MeshConn::join(BoardSecret::Legacy(secret), None).await.expect("host join");
    let host_addr = dialable_addr(&host).await;
    let b_id = DeviceKey::from_seed(&[62u8; 32]).id();
    let c_id = DeviceKey::from_seed(&[63u8; 32]).id();

    let (tx_a, mut rx_a) = push_file(&df, "before.bin", b"epoch one");
    let (tx_b, mut rx_b) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (_tx_c, mut rx_c) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();

    let df_task = df.clone();
    let a_task = tokio::spawn(async move {
        let founder = DeviceKey::from_seed(&[61u8; 32]);
        let mut peer = TreePeer::new();
        peer.set_identity(DeviceKey::from_seed(&[61u8; 32]), true);
        peer.set_board(BoardBinding::legacy(topic_from_secret(&secret)));
        peer.add_trust(founder.genesis());
        peer.add_trust(founder.grant(b_id, Role::Member, [1u8; 16]));
        peer.add_trust(founder.grant(c_id, Role::Member, [2u8; 16]));
        let _ = riftpipe::sync::mesh::run(host, &df_task, &mut peer, &mut rx_a, false).await;
    });
    let (db_task, addr_b) = (db.clone(), host_addr.clone());
    let b_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        peer.set_identity(DeviceKey::from_seed(&[62u8; 32]), true);
        let _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr_b, &db_task, &mut peer, &mut rx_b, false).await;
    });
    let (stop_c, stop_c_rx) = tokio::sync::oneshot::channel::<()>();
    let (dc_task, addr_c) = (dc.clone(), host_addr.clone());
    let c_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        peer.set_identity(DeviceKey::from_seed(&[63u8; 32]), true);
        tokio::select! {
            _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr_c, &dc_task, &mut peer, &mut rx_c, false) => {}
            _ = stop_c_rx => {}
        }
        peer
    });

    wait_for(&[db.join("before.bin"), dc.join("before.bin")], "B and C read epoch-1 content").await;

    riftpipe::sync::control::append(&df, "revoke", &hex(&c_id)).unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;

    std::fs::write(df.join("after.bin"), b"epoch two").unwrap();
    tx_a.send(df.join("after.bin")).unwrap();
    std::fs::write(db.join("after_b.bin"), b"member, epoch two").unwrap();
    tx_b.send(db.join("after_b.bin")).unwrap();
    wait_for(&[db.join("after.bin"), df.join("after_b.bin")], "remaining members keep syncing").await;

    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(!dc.join("after.bin").exists(), "revoked C must not decrypt the founder's post-rotation write");
    assert!(!dc.join("after_b.bin").exists(), "revoked C must not decrypt B's post-rotation write");

    let _ = stop_c.send(());
    let c_peer = c_task.await.unwrap();
    assert_eq!(c_peer.epoch_held(), Some(1), "C kept only the epoch it was wrapped into");
    assert_eq!(c_peer.epoch_known(), Some(2), "C saw the rotation but holds no key for it");

    a_task.abort();
    b_task.abort();
    for d in [&df, &db, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// CLI request-to-join, END-TO-END over the real mesh: a keyless `--restricted`
/// joiner broadcasts a signed [`riftpipe_core::security::onboard::JoinRequest`], the founder's
/// inbox and `.riftpipe-auth.json` snapshot surface it, `riftpipe approve <dir>
/// <id>` (the control-file path exercised by the CLI's `approve` verb) grants it,
/// and the joiner reads the founder's content and gets wrapped into the epoch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restricted_mesh_request_then_approve_via_control_file() {
    use riftpipe_core::security::identity::DeviceKey;
    use riftpipe_core::security::onboard::JoinRequest;

    let (df, dj) = (dir("rq-founder"), dir("rq-joiner"));
    let secret = riftpipe_core::security::crypto::generate_secret();
    let host = MeshConn::join(BoardSecret::Legacy(secret), None).await.expect("host join");
    let host_addr = dialable_addr(&host).await;

    let (_tx_a, mut rx_a) = push_file(&df, "secret.bin", b"members only");
    let (tx_j, mut rx_j) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();

    let df_task = df.clone();
    let a_task = tokio::spawn(async move {
        let founder = DeviceKey::from_seed(&[71u8; 32]);
        let mut peer = TreePeer::new();
        peer.set_identity(DeviceKey::from_seed(&[71u8; 32]), true);
        peer.set_board(BoardBinding::legacy(topic_from_secret(&secret)));
        peer.add_trust(founder.genesis()); // founder = Admin; no grants yet
        let _ = riftpipe::sync::mesh::run(host, &df_task, &mut peer, &mut rx_a, false).await;
    });
    let (dj_task, addr) = (dj.clone(), host_addr.clone());
    let j_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        peer.set_identity(DeviceKey::from_seed(&[72u8; 32]), true);
        peer.set_request_name("Bob");
        let _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr, &dj_task, &mut peer, &mut rx_j, false).await;
    });

    let j_id = DeviceKey::from_seed(&[72u8; 32]).id();
    let j_hex = hex(&j_id);
    let want_safety = JoinRequest::create(&DeviceKey::from_seed(&[72u8; 32]), "Bob").safety_code();

    // The founder's inbox (via its `.riftpipe-auth.json` snapshot) learns the request.
    let req = tokio::time::timeout(BUDGET, async {
        loop {
            if let Some(state) = riftpipe::sync::control::read_state(&df) {
                if let Some(arr) = state.get("requests").and_then(|v| v.as_array()) {
                    if let Some(r) = arr.iter().find(|r| r.get("device").and_then(|v| v.as_str()) == Some(j_hex.as_str())) {
                        break r.clone();
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("founder's auth state never showed the joiner's request");
    assert_eq!(req.get("name").and_then(|v| v.as_str()), Some("Bob"));
    assert_eq!(req.get("safety").and_then(|v| v.as_str()), Some(want_safety.as_str()));

    assert!(!dj.join("secret.bin").exists(), "an unapproved joiner must not read the founder's content");
    let state = riftpipe::sync::control::read_state(&df).unwrap();
    assert_eq!(state.get("pid").and_then(|v| v.as_u64()), Some(std::process::id() as u64), "stamped with the writer's pid");
    assert!(state.get("updatedAt").and_then(|v| v.as_u64()).is_some(), "stamped with updatedAt");

    // An approve for a device with no pending request is ignored (grant by id is
    // the route for that); it's queued first, so it's handled before the real one.
    let stranger = hex(&DeviceKey::from_seed(&[73u8; 32]).id());
    riftpipe::sync::control::append(&df, "approve", &stranger).unwrap();
    riftpipe::sync::control::append(&df, "approve", &j_hex).unwrap();
    wait_for(&[dj.join("secret.bin")], "the approved joiner reads the founder's pre-existing content").await;

    std::fs::write(dj.join("reply.bin"), b"from the joiner").unwrap();
    tx_j.send(dj.join("reply.bin")).unwrap();
    wait_for(&[df.join("reply.bin")], "the newly-approved joiner's write reaches the founder").await;

    // The founder's snapshot drops the request and lists the joiner as a member.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(state) = riftpipe::sync::control::read_state(&df) {
                let empty = state.get("requests").and_then(|v| v.as_array()).map(|a| a.is_empty()).unwrap_or(false);
                let is_member = state
                    .get("members")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter().any(|m| {
                            m.get("device").and_then(|v| v.as_str()) == Some(j_hex.as_str())
                                && m.get("role").and_then(|v| v.as_str()) == Some("member")
                        })
                    })
                    .unwrap_or(false);
                if empty && is_member {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("founder's auth state never settled to an empty inbox with the joiner as a member");
    let members = riftpipe::sync::control::read_state(&df).unwrap()["members"].clone();
    assert!(
        !members.as_array().unwrap().iter().any(|m| m["device"] == stranger.as_str()),
        "an approve with no pending request granted nothing: {members}"
    );

    // The snapshot belongs to the session: it's removed when the loop ends.
    a_task.abort();
    j_task.abort();
    let _ = a_task.await;
    let _ = j_task.await;
    for d in [&df, &dj] {
        assert!(riftpipe::sync::control::read_state(d).is_none(), "state file left behind in {}", d.display());
    }
    std::fs::remove_dir_all(&df).ok();
    std::fs::remove_dir_all(&dj).ok();
}
/// No address lookup beyond our own: no n0 DNS, no board record. Peers reach each
/// other only through the bootstrap (ticket) address and the peer book's addresses.
fn no_discovery() -> DiscoveryConfig {
    DiscoveryConfig { mode: DiscoveryMode::Dht, pkarr_relays: Some(vec![]), direct_dht: false }
}

/// Wait until the host's `.riftpipe-peers` in `dh` holds an address for its newest
/// peer (the only joiner), which the restarted host dials.
async fn wait_book_addr(dh: &std::path::Path, topic: [u8; 32], what: &str) {
    let peers_file = dh.join(".riftpipe-peers");
    tokio::time::timeout(BUDGET, async {
        loop {
            let book = PeerBook::decode(topic, &std::fs::read(&peers_file).unwrap_or_default());
            if book.ids().first().is_some_and(|id| book.addr(*id).is_some()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect(what);
}

/// RESTART end-to-end over the real mesh: a native host's persisted identity +
/// board secret (`load_or_create_host`) make a restart the SAME board; durable
/// sync records (`TreePeer::seed`) resume its history instead of re-priming;
/// and the restarted host's `NeighborUp` Hello pulls back the joiner's gap
/// edits — made to existing AND brand-new files while the host was down.
/// With discovery off: the restarted host (on a new port) reaches the joiner
/// through the address its peer book kept, not n0 DNS.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mesh_host_restart_resyncs_gap_edits() {
    host_restart_resyncs_gap_edits("rs", no_discovery()).await;
}

/// [`mesh_host_restart_resyncs_gap_edits`] with the default n0 discovery on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mesh_host_restart_resyncs_gap_edits_with_n0_discovery() {
    host_restart_resyncs_gap_edits("rs-n0", DiscoveryConfig::default()).await;
}

async fn host_restart_resyncs_gap_edits(tag: &str, discovery: DiscoveryConfig) {
    const RESTART_BUDGET: Duration = Duration::from_secs(90);

    let dh = dir(&format!("{tag}-host"));
    let dj = dir(&format!("{tag}-joiner"));
    std::fs::write(dh.join("a.md"), "# v1\n").unwrap();
    std::fs::write(dh.join("m.toml"), "col = 1\n").unwrap();

    let host_file = load_or_create_host(&dh, false).unwrap();
    let sk = host_file.secret_key();
    let board = host_file.board;
    let topic = board.topic();

    let host = MeshConn::join_with(JoinOpts {
        board,
        bootstrap: None,
        secret_key: Some(sk.clone()),
        peers: load_peer_book(&dh, topic),
        discovery: discovery.clone(),
        relay_only: false,
        allowed_relays: Vec::new(),
    })
    .await
    .expect("host join");
    let addr = dialable_addr(&host).await;
    let ep1 = host.endpoint().clone();

    let (_tx_h, mut rx_h) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (stop1, stop1_rx) = tokio::sync::oneshot::channel::<()>();
    let dh_task1 = dh.clone();
    let host_task1 = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        tokio::select! {
            _ = riftpipe::sync::mesh::run(host, &dh_task1, &mut peer, &mut rx_h, false) => {}
            _ = stop1_rx => {}
        }
    });

    let (tx_j, mut rx_j) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (dj_task, addr_j, discovery_j) = (dj.clone(), addr.clone(), discovery.clone());
    let joiner_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::join_and_run_with(board, addr_j, discovery_j, &dj_task, &mut peer, &mut rx_j, false)
            .await;
    });

    wait_for(&[dj.join("a.md"), dj.join("m.toml")], "joiner gets the host's tree").await;
    wait_book_addr(&dh, topic, "host never noted the joiner's address in its PeerBook").await;

    // Stop host 1 WITHOUT tearing down the joiner — a real restart, not a
    // clean shutdown the joiner also sees. Wait for its session to end (not a
    // fixed sleep): a slow-to-drop session would still hold the peer lock when
    // host 2 starts on the same dir.
    let _ = stop1.send(());
    host_task1.await.expect("host 1 stopped");
    ep1.close().await;
    assert!(!riftpipe::sync::control::peer_running(&dh), "host 1's session released the peer lock");

    // Gap edits on the joiner while the host is down: one existing text file,
    // one existing LWW file, and one brand-new file.
    std::fs::write(dj.join("a.md"), "# v1\ngap line\n").unwrap();
    tx_j.send(dj.join("a.md")).unwrap();
    std::fs::write(dj.join("gap.md"), "# gap\n").unwrap();
    tx_j.send(dj.join("gap.md")).unwrap();
    std::fs::write(dj.join("m.toml"), "col = 2\n").unwrap();
    tx_j.send(dj.join("m.toml")).unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;

    // Restart: same dir ⇒ same persisted identity ⇒ same board.
    let host2 = load_or_create_host(&dh, false).unwrap();
    let sk2 = host2.secret_key();
    assert_eq!(sk2.to_bytes(), sk.to_bytes(), "restart keeps the same identity");
    assert_eq!(host2.board, board, "restart keeps the same board secret");
    let host2 = MeshConn::join_with(JoinOpts {
        board: host2.board,
        bootstrap: None,
        secret_key: Some(sk2),
        peers: load_peer_book(&dh, topic),
        discovery,
        relay_only: false,
        allowed_relays: Vec::new(),
    })
    .await
    .expect("host restart join");
    assert_eq!(host2.endpoint().id(), addr.id, "restart keeps the same EndpointId");

    let (_tx_h2, mut rx_h2) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let dh_task2 = dh.clone();
    let host_task2 = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::run(host2, &dh_task2, &mut peer, &mut rx_h2, false).await;
    });

    let (gap, a_path, m_path) = (dh.join("gap.md"), dh.join("a.md"), dh.join("m.toml"));
    tokio::time::timeout(RESTART_BUDGET, async {
        loop {
            if gap.is_file()
                && std::fs::read(&a_path).ok() == Some(b"# v1\ngap line\n".to_vec())
                && std::fs::read(&m_path).ok() == Some(b"col = 2\n".to_vec())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("restarted host never pulled the joiner's gap edits");

    assert_eq!(std::fs::read(dj.join("a.md")).unwrap(), b"# v1\ngap line\n", "joiner not regressed");
    assert_eq!(std::fs::read(dj.join("m.toml")).unwrap(), b"col = 2\n", "joiner not regressed");

    host_task2.abort();
    joiner_task.abort();
    std::fs::remove_dir_all(&dh).ok();
    std::fs::remove_dir_all(&dj).ok();
}

/// Poll `ok` every `every` until it holds; panic after [`BUDGET`].
fn wait_until(what: &str, every: Duration, mut ok: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while !ok() {
        assert!(start.elapsed() < BUDGET, "timed out waiting until {what}");
        std::thread::sleep(every);
    }
}


const POLL: Duration = Duration::from_millis(100);

/// A 120-version burst of one growing LWW file (~24 KB at the end, so chunked)
/// that the receiver loses ENTIRELY (it discards every gossip message during the
/// burst), with no write afterwards: only anti-entropy can deliver it — the
/// writer's periodic Hello reaches the receiver once it listens again, the
/// receiver pulls back, and the writer answers with the final version.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mesh_lww_burst_converges_without_a_settle_write() {
    let da = dir("burst-host");
    let db = dir("burst-joiner");
    let secret = riftpipe_core::security::crypto::generate_secret();

    let host = MeshConn::join(BoardSecret::Legacy(secret), None).await.expect("host join");
    let host_addr = dialable_addr(&host).await;
    let blackout = host.receive_blackout();

    let (_tx_a, mut rx_a) = push_file(&da, "seed.toml", b"s");
    let (tx_b, mut rx_b) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();

    let da_task = da.clone();
    let a_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::run(host, &da_task, &mut peer, &mut rx_a, false).await;
    });
    let (db_task, addr) = (db.clone(), host_addr.clone());
    let b_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr, &db_task, &mut peer, &mut rx_b, false).await;
    });

    wait_for(&[db.join("seed.toml")], "joiner gets the host's seed file").await;
    // Let the connect-time catch-up settle before the host goes deaf.
    tokio::time::sleep(Duration::from_secs(2)).await;

    blackout.store(true, std::sync::atomic::Ordering::Relaxed);
    std::fs::create_dir_all(db.join("events")).unwrap();
    let src = db.join("events/burst.jsonl");
    let mut content = String::new();
    for i in 0..120 {
        content.push_str(&format!("{i} {}\n", "x".repeat(200)));
        std::fs::write(&src, &content).unwrap();
        tx_b.send(src.clone()).unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let want = std::fs::read(&src).unwrap();
    assert!(want.len() > 20_000, "the final version is large enough to be chunked");
    // The joiner's queue drains while the host still discards everything.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let dst = da.join("events/burst.jsonl");
    assert!(!dst.exists(), "the host lost the whole burst");
    blackout.store(false, std::sync::atomic::Ordering::Relaxed);

    // No further writes: only anti-entropy can deliver it now.
    let t0 = std::time::Instant::now();
    tokio::time::timeout(BUDGET, async {
        while std::fs::read(&dst).ok().as_deref() != Some(&want[..]) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the host never converged on the lost burst's final version");
    println!("anti-entropy delivered the lost burst {:.1} s after the blackout", t0.elapsed().as_secs_f64());

    a_task.abort();
    b_task.abort();
    std::fs::remove_dir_all(&da).ok();
    std::fs::remove_dir_all(&db).ok();
}

/// Poll until none of `paths` exist; panic after [`BUDGET`]. Mirrors [`wait_for`]'s
/// shape but waits for absence instead of presence.
async fn wait_gone(paths: &[PathBuf], what: &str) {
    tokio::time::timeout(BUDGET, async {
        while paths.iter().any(|p| p.exists()) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out: {what}"));
}

/// Deletes over the REAL mesh reach a live peer and a peer that was offline when the
/// delete happened — three peers: host A, joiner B (stays up throughout), joiner C
/// (taken down for the delete, then restarted). A's local `remove_dir_all` deletes a
/// card (two files, found by the delete check's two-tick grace on the path the watcher
/// reports, and synced live to B); a file removed from C's own disk while it's down is a tombstone C re-asserts
/// once it rejoins, same as a live delete. On restart, C's offline delete (the
/// records at `.riftpipe-sync/`) catches the other two peers up on the card.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mesh_deletes_reach_live_and_restarted_peers() {
    let da = dir("del-host");
    let db = dir("del-b");
    let dc = dir("del-c");

    std::fs::create_dir_all(da.join("tickets/tk_1")).unwrap();
    std::fs::write(da.join("tickets/tk_1/card.md"), "# doomed\n").unwrap();
    std::fs::write(da.join("tickets/tk_1/meta.toml"), "column = \"Todo\"\n").unwrap();
    std::fs::write(da.join("keep.md"), "# keep\n").unwrap();
    std::fs::write(da.join("gone-offline.md"), "# gone offline\n").unwrap();

    let secret = riftpipe_core::security::crypto::generate_secret();
    let host = MeshConn::join(BoardSecret::Legacy(secret), None).await.expect("host join");
    let host_addr = dialable_addr(&host).await;

    let (tx_a, mut rx_a) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    for rel in ["tickets/tk_1/card.md", "tickets/tk_1/meta.toml", "keep.md", "gone-offline.md"] {
        tx_a.send(da.join(rel)).unwrap();
    }
    let da_task = da.clone();
    let a_events = tx_a.clone();
    let a_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::run(host, &da_task, &mut peer, &mut rx_a, false).await;
        drop(tx_a);
    });

    let (tx_b, mut rx_b) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (db_task, addr_b) = (db.clone(), host_addr.clone());
    let b_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr_b, &db_task, &mut peer, &mut rx_b, false).await;
        drop(tx_b);
    });

    let (tx_c, mut rx_c) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (stop_c, stop_c_rx) = tokio::sync::oneshot::channel::<()>();
    let (dc_task, addr_c) = (dc.clone(), host_addr.clone());
    let c_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        tokio::select! {
            _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr_c, &dc_task, &mut peer, &mut rx_c, false) => {}
            _ = stop_c_rx => {}
        }
        drop(tx_c);
    });

    // Phase 1: all four files land on both joiners.
    let all_four = |root: &PathBuf| {
        [
            root.join("tickets/tk_1/card.md"),
            root.join("tickets/tk_1/meta.toml"),
            root.join("keep.md"),
            root.join("gone-offline.md"),
        ]
    };
    wait_for(&all_four(&db), "B gets the host's tree").await;
    wait_for(&all_four(&dc), "C gets the host's tree").await;
    assert!(dc.join(".riftpipe-sync").is_dir(), "C persisted durable records");

    let _ = stop_c.send(());
    let _ = c_task.await;
    tokio::time::sleep(Duration::from_secs(1)).await;

    // Phase 2: A deletes the card WHILE C is down; B (live) must follow along.
    std::fs::remove_dir_all(da.join("tickets/tk_1")).unwrap();
    a_events.send(da.join("tickets/tk_1")).unwrap(); // what A's watcher reports
    wait_gone(
        &[db.join("tickets/tk_1/card.md"), db.join("tickets/tk_1/meta.toml")],
        "B loses the card A deleted",
    )
    .await;
    assert!(dc.join("tickets/tk_1/card.md").is_file(), "C (down) still has the card");
    assert!(dc.join("tickets/tk_1/meta.toml").is_file(), "C (down) still has the card's meta");

    // C's own OFFLINE delete, made while disconnected from the mesh entirely.
    std::fs::remove_file(dc.join("gone-offline.md")).unwrap();

    // Phase 3: restart C — it must sync in A's card delete and re-assert its own
    // offline delete to A and B.
    let (tx_c2, mut rx_c2) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (dc_task2, addr_c2) = (dc.clone(), host_addr.clone());
    let c_task2 = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr_c2, &dc_task2, &mut peer, &mut rx_c2, false).await;
        drop(tx_c2);
    });

    wait_gone(
        &[
            dc.join("tickets/tk_1/card.md"),
            dc.join("tickets/tk_1/meta.toml"),
            da.join("gone-offline.md"),
            db.join("gone-offline.md"),
        ],
        "C catches up on A's delete, and A/B learn C's offline delete",
    )
    .await;

    // Phase 4: settle, then the final state holds everywhere.
    tokio::time::sleep(Duration::from_secs(3)).await;
    for root in [&da, &db, &dc] {
        assert!(!root.join("tickets/tk_1/card.md").exists(), "{root:?}: card.md gone");
        assert!(!root.join("gone-offline.md").exists(), "{root:?}: gone-offline.md gone");
        assert!(root.join("keep.md").is_file(), "{root:?}: keep.md survives");
    }

    a_task.abort();
    b_task.abort();
    c_task2.abort();
    std::fs::remove_dir_all(&da).ok();
    std::fs::remove_dir_all(&db).ok();
    std::fs::remove_dir_all(&dc).ok();
}

/// Poll until every `.wal` file in `paths` holds exactly `frames` framed (`@`) lines, no
/// other non-empty line, and all are byte-equal.
async fn wait_wal(paths: &[PathBuf], frames: usize, what: &str) {
    let settled = || {
        let texts: Vec<String> = paths.iter().map(|p| std::fs::read_to_string(p).unwrap_or_default()).collect();
        texts.iter().all(|t| {
            t.lines().filter(|l| l.starts_with('@')).count() == frames
                && t.lines().all(|l| l.trim().is_empty() || l.starts_with('@'))
        }) && texts.windows(2).all(|w| w[0] == w[1])
    };
    tokio::time::timeout(BUDGET, async {
        while !settled() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        let texts: Vec<String> = paths.iter().map(|p| std::fs::read_to_string(p).unwrap_or_default()).collect();
        panic!("timed out: {what}\n{texts:#?}")
    });
}

/// `.wal` appends over the REAL mesh: three CLI peers (host A, joiner B, stoppable
/// joiner C) converge on one agreed log from pre-existing raw lines; appends made
/// while C is down reach B live and C once it restarts (its `.wal` file is the
/// durable state: seed re-reads the frames, the mesh catch-up brings the rest).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mesh_wal_appends_converge_and_catch_up_a_restarted_peer() {
    use std::io::Write;
    let da = dir("wal-host");
    let db = dir("wal-b");
    let dc = dir("wal-c");
    std::fs::write(da.join("log.wal"), "h1\n").unwrap();
    std::fs::write(db.join("log.wal"), "b1\n").unwrap();
    let logs = |roots: &[&PathBuf]| roots.iter().map(|r| r.join("log.wal")).collect::<Vec<_>>();

    let secret = riftpipe_core::security::crypto::generate_secret();
    let host = MeshConn::join(BoardSecret::Legacy(secret), None).await.expect("host join");
    let host_addr = dialable_addr(&host).await;

    let (tx_a, mut rx_a) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    tx_a.send(da.join("log.wal")).unwrap();
    let da_task = da.clone();
    let a_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::run(host, &da_task, &mut peer, &mut rx_a, false).await;
    });

    let (tx_b, mut rx_b) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    tx_b.send(db.join("log.wal")).unwrap();
    let (db_task, addr_b) = (db.clone(), host_addr.clone());
    let b_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr_b, &db_task, &mut peer, &mut rx_b, false).await;
    });

    let (tx_c, mut rx_c) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (stop_c, stop_c_rx) = tokio::sync::oneshot::channel::<()>();
    let (dc_task, addr_c) = (dc.clone(), host_addr.clone());
    let c_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        tokio::select! {
            _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr_c, &dc_task, &mut peer, &mut rx_c, false) => {}
            _ = stop_c_rx => {}
        }
        drop(tx_c);
    });

    // Phase 1: both raw lines are framed and every peer holds the same 2-frame log.
    wait_wal(&logs(&[&da, &db, &dc]), 2, "A, B and C agree on h1 + b1").await;

    let _ = stop_c.send(());
    let _ = c_task.await;
    tokio::time::sleep(Duration::from_secs(1)).await;

    // Phase 2: A and B append (raw lines, as `>>` would) while C is down.
    let append = |p: PathBuf, line: &str| {
        let mut f = std::fs::OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(line.as_bytes()).unwrap();
        p
    };
    tx_a.send(append(da.join("log.wal"), "h2\n")).unwrap();
    tx_b.send(append(db.join("log.wal"), "b2\n")).unwrap();
    wait_wal(&logs(&[&da, &db]), 4, "A and B converge on 4 frames").await;
    assert_eq!(
        std::fs::read_to_string(dc.join("log.wal")).unwrap().lines().count(),
        2,
        "C (down) still has 2 frames"
    );

    // Phase 3: restart C on the same dir — it catches up.
    let (tx_c2, mut rx_c2) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (dc_task2, addr_c2) = (dc.clone(), host_addr.clone());
    let c_task2 = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr_c2, &dc_task2, &mut peer, &mut rx_c2, false).await;
        drop(tx_c2);
    });
    wait_wal(&logs(&[&da, &db, &dc]), 4, "the restarted C catches up on 4 frames").await;

    a_task.abort();
    b_task.abort();
    c_task2.abort();
    drop((tx_a, tx_b));
    std::fs::remove_dir_all(&da).ok();
    std::fs::remove_dir_all(&db).ok();
    std::fs::remove_dir_all(&dc).ok();
}

/// A delete the host A pushes while the joiner B is in a `receive_blackout` never
/// reaches it live — B's periodic `Hello` (anti-entropy) is what repairs it once the
/// blackout ends, with no further write from A. Modeled on
/// [`mesh_lww_burst_converges_without_a_settle_write`]'s blackout pattern.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mesh_lost_delete_is_repaired_by_anti_entropy() {
    let da = dir("lost-del-host");
    let db = dir("lost-del-joiner");
    std::fs::write(da.join("doomed.md"), "# doomed\n").unwrap();
    std::fs::write(da.join("keep.md"), "# keep\n").unwrap();
    let secret = riftpipe_core::security::crypto::generate_secret();

    let host = MeshConn::join(BoardSecret::Legacy(secret), None).await.expect("host join");
    let host_addr = dialable_addr(&host).await;
    let blackout = host.receive_blackout();

    let (tx_a, mut rx_a) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    tx_a.send(da.join("doomed.md")).unwrap();
    tx_a.send(da.join("keep.md")).unwrap();
    let da_task = da.clone();
    let a_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::run(host, &da_task, &mut peer, &mut rx_a, false).await;
        drop(tx_a);
    });

    let (tx_b, mut rx_b) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (db_task, addr) = (db.clone(), host_addr.clone());
    let b_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr, &db_task, &mut peer, &mut rx_b, false).await;
    });

    wait_for(&[db.join("doomed.md"), db.join("keep.md")], "joiner gets both files").await;
    // Let the connect-time catch-up settle before the host goes deaf.
    tokio::time::sleep(Duration::from_secs(2)).await;

    blackout.store(true, std::sync::atomic::Ordering::Relaxed);
    std::fs::remove_file(db.join("doomed.md")).unwrap();
    tx_b.send(db.join("doomed.md")).unwrap(); // what B's watcher reports
    // Two delete-check ticks (1 s each) plus the queue drain, while A hears nothing.
    tokio::time::sleep(Duration::from_secs(4)).await;
    let dst = da.join("doomed.md");
    assert!(dst.is_file(), "the host lost the joiner's Delete during the blackout");

    blackout.store(false, std::sync::atomic::Ordering::Relaxed);
    // No further writes: only anti-entropy (the host's own periodic Hello, answered
    // with the joiner's Delete once it's heard) can deliver the repair now.
    let t0 = std::time::Instant::now();
    wait_gone(std::slice::from_ref(&dst), "anti-entropy never repaired the lost delete").await;
    assert!(da.join("keep.md").is_file(), "the unrelated file is untouched");
    println!("anti-entropy repaired the lost delete {:.1} s after the blackout", t0.elapsed().as_secs_f64());

    a_task.abort();
    b_task.abort();
    std::fs::remove_dir_all(&da).ok();
    std::fs::remove_dir_all(&db).ok();
}

/// Poll `dir`'s `.riftpipe-auth.json` until `pred` holds (or BUDGET passes).
async fn wait_state(dir: &std::path::Path, what: &str, pred: impl Fn(&serde_json::Value) -> bool) {
    tokio::time::timeout(BUDGET, async {
        loop {
            if riftpipe::sync::control::read_state(dir).is_some_and(|s| pred(&s)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out: {what}"));
}

/// A local pkarr relay + a `dht`-mode discovery config that only uses it (no
/// n0 DNS, no public relays).
fn dht_discovery(relay: &LocalPkarrRelay) -> DiscoveryConfig {
    DiscoveryConfig { mode: DiscoveryMode::Dht, pkarr_relays: Some(vec![relay.url().into()]), ..Default::default() }
}

/// Wait until the relay's board record lists `id`.
async fn wait_listed(relay: &LocalPkarrRelay, secret: &[u8; 32], id: iroh::EndpointId, what: &str) {
    let key = board_key(secret).public();
    tokio::time::timeout(BUDGET, async {
        loop {
            let rec = relay.get(&key).and_then(|p| open_packet(secret, &p));
            if rec.is_some_and(|r| r.entries.iter().any(|e| e.id == *id.as_bytes())) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out: {what}"));
}

/// The general-access dial's **Viewer** mode over the real mesh: a plain link-holder
/// and an identity that isn't a member both read the founder's board, but only the
/// member's write lands anywhere; the non-member asks to edit, is approved through the
/// control file, and from then on its writes land.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn viewer_mesh_link_holders_read_only_members_write() {
    use riftpipe_core::security::epoch::AccessMode;
    use riftpipe_core::security::identity::{DeviceKey, Role};
    let (df, db, dl, dx) = (dir("vw-founder"), dir("vw-member"), dir("vw-link"), dir("vw-x"));
    let secret = riftpipe_core::security::crypto::generate_secret();
    let host = MeshConn::join(BoardSecret::Legacy(secret), None).await.expect("host join");
    let host_addr = dialable_addr(&host).await;
    let b_id = DeviceKey::from_seed(&[82u8; 32]).id();
    let x_id = DeviceKey::from_seed(&[83u8; 32]).id();

    let (_tx_f, mut rx_f) = push_file(&df, "board.bin", b"for everyone");
    let (tx_b, mut rx_b) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (tx_l, mut rx_l) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (tx_x, mut rx_x) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();

    let df_task = df.clone();
    let f_task = tokio::spawn(async move {
        let founder = DeviceKey::from_seed(&[81u8; 32]);
        let mut peer = TreePeer::new();
        peer.set_identity(DeviceKey::from_seed(&[81u8; 32]), true);
        peer.set_board(BoardBinding::legacy(topic_from_secret(&secret)));
        peer.add_trust(founder.genesis());
        peer.add_trust(founder.set_access(AccessMode::LinkViewer, 1, [9u8; 16]));
        peer.add_trust(founder.grant(b_id, Role::Member, [1u8; 16]));
        let _ = riftpipe::sync::mesh::run(host, &df_task, &mut peer, &mut rx_f, false).await;
    });
    let (db_task, addr_b) = (db.clone(), host_addr.clone());
    let b_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        peer.set_identity(DeviceKey::from_seed(&[82u8; 32]), true);
        let _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr_b, &db_task, &mut peer, &mut rx_b, false).await;
    });
    let (dl_task, addr_l) = (dl.clone(), host_addr.clone());
    let l_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr_l, &dl_task, &mut peer, &mut rx_l, false).await;
    });
    let (dx_task, addr_x) = (dx.clone(), host_addr.clone());
    let x_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        peer.set_identity(DeviceKey::from_seed(&[83u8; 32]), true);
        peer.set_request_name("x");
        let _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr_x, &dx_task, &mut peer, &mut rx_x, false).await;
    });

    wait_for(&[db.join("board.bin"), dl.join("board.bin"), dx.join("board.bin")], "everyone with the link reads").await;

    std::fs::write(dl.join("l.bin"), b"link-holder").unwrap();
    tx_l.send(dl.join("l.bin")).unwrap();
    std::fs::write(dx.join("x.bin"), b"non-member").unwrap();
    tx_x.send(dx.join("x.bin")).unwrap();
    std::fs::write(db.join("b.bin"), b"member").unwrap();
    tx_b.send(db.join("b.bin")).unwrap();
    wait_for(&[df.join("b.bin"), dl.join("b.bin"), dx.join("b.bin")], "a member's write reaches everyone").await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    for d in [&df, &db] {
        assert!(!d.join("l.bin").exists(), "a link-holder's write landed on {}", d.display());
        assert!(!d.join("x.bin").exists(), "a non-member's write landed on {}", d.display());
    }

    let x_hex = hex(&x_id);
    wait_state(&df, "X asked to edit", |s| {
        s["requests"].as_array().is_some_and(|a| a.iter().any(|r| r["device"] == x_hex.as_str()))
    })
    .await;
    riftpipe::sync::control::append(&df, "approve", &x_hex).unwrap();
    wait_state(&df, "X is a member", |s| {
        s["members"].as_array().is_some_and(|a| a.iter().any(|m| m["device"] == x_hex.as_str()))
    })
    .await;
    std::fs::write(dx.join("x2.bin"), b"approved").unwrap();
    tx_x.send(dx.join("x2.bin")).unwrap();
    wait_for(&[df.join("x2.bin")], "an approved device's write lands").await;

    for t in [f_task, b_task, l_task, x_task] {
        t.abort();
    }
    for d in [&df, &db, &dl, &dx] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// Moving the dial on a live board: Restricted → Viewer gives a plain link-holder
/// the existing content at once; Viewer → Restricted rotates the epoch and blinds it
/// again; Restricted → Editor lets it write.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn access_dial_transitions_gain_then_lose_link_read() {
    use riftpipe_core::security::identity::{DeviceKey, Role};
    let (df, db, dl) = (dir("ad-founder"), dir("ad-member"), dir("ad-link"));
    let secret = riftpipe_core::security::crypto::generate_secret();
    let host = MeshConn::join(BoardSecret::Legacy(secret), None).await.expect("host join");
    let host_addr = dialable_addr(&host).await;
    let b_id = DeviceKey::from_seed(&[85u8; 32]).id();

    let (tx_f, mut rx_f) = push_file(&df, "f1.bin", b"before");
    let (_tx_b, mut rx_b) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (tx_l, mut rx_l) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();

    let df_task = df.clone();
    let f_task = tokio::spawn(async move {
        let founder = DeviceKey::from_seed(&[84u8; 32]);
        let mut peer = TreePeer::new();
        peer.set_identity(DeviceKey::from_seed(&[84u8; 32]), true);
        peer.set_board(BoardBinding::legacy(topic_from_secret(&secret)));
        peer.add_trust(founder.genesis());
        peer.add_trust(founder.grant(b_id, Role::Member, [1u8; 16]));
        let _ = riftpipe::sync::mesh::run(host, &df_task, &mut peer, &mut rx_f, false).await;
    });
    let (db_task, addr_b) = (db.clone(), host_addr.clone());
    let b_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        peer.set_identity(DeviceKey::from_seed(&[85u8; 32]), true);
        let _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr_b, &db_task, &mut peer, &mut rx_b, false).await;
    });
    let (dl_task, addr_l) = (dl.clone(), host_addr.clone());
    let l_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr_l, &dl_task, &mut peer, &mut rx_l, false).await;
    });

    wait_for(&[db.join("f1.bin")], "the member reads").await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!dl.join("f1.bin").exists(), "restricted: a link-holder reads nothing");

    riftpipe::sync::control::append(&df, "access", "viewer").unwrap();
    wait_state(&df, "the founder is on viewer", |s| s["access"] == "viewer").await;
    wait_for(&[dl.join("f1.bin")], "pre-existing content reaches the new reader").await;

    riftpipe::sync::control::append(&df, "access", "restricted").unwrap();
    wait_state(&df, "restricted again, rotated", |s| {
        s["access"] == "restricted" && s["epoch"].as_u64() >= Some(2)
    })
    .await;
    std::fs::write(df.join("f2.bin"), b"after").unwrap();
    tx_f.send(df.join("f2.bin")).unwrap();
    wait_for(&[db.join("f2.bin")], "the member reads the post-switch write").await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(!dl.join("f2.bin").exists(), "restricted again: the link-holder is blind");

    riftpipe::sync::control::append(&df, "access", "editor").unwrap();
    wait_state(&df, "the founder is on editor", |s| s["access"] == "editor").await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    std::fs::write(dl.join("l.bin"), b"anyone edits").unwrap();
    tx_l.send(dl.join("l.bin")).unwrap();
    wait_for(&[df.join("l.bin")], "editor: the link-holder's write lands").await;

    for t in [f_task, b_task, l_task] {
        t.abort();
    }
    for d in [&df, &db, &dl] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// A revoke on a Viewer board still rotates the epoch; the revoked member is left a
/// plain link-holder (its writes are dropped, it still reads) until the board goes
/// Restricted, which rotates again and blinds it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn viewer_mesh_revoked_member_loses_write_then_read() {
    use riftpipe_core::security::epoch::AccessMode;
    use riftpipe_core::security::identity::{DeviceKey, Role};
    let (df, db, dc) = (dir("vr-founder"), dir("vr-member"), dir("vr-revoked"));
    let secret = riftpipe_core::security::crypto::generate_secret();
    let host = MeshConn::join(BoardSecret::Legacy(secret), None).await.expect("host join");
    let host_addr = dialable_addr(&host).await;
    let b_id = DeviceKey::from_seed(&[87u8; 32]).id();
    let c_id = DeviceKey::from_seed(&[88u8; 32]).id();

    let (tx_f, mut rx_f) = push_file(&df, "v1.bin", b"viewer one");
    let (_tx_b, mut rx_b) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (tx_c, mut rx_c) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();

    let df_task = df.clone();
    let f_task = tokio::spawn(async move {
        let founder = DeviceKey::from_seed(&[86u8; 32]);
        let mut peer = TreePeer::new();
        peer.set_identity(DeviceKey::from_seed(&[86u8; 32]), true);
        peer.set_board(BoardBinding::legacy(topic_from_secret(&secret)));
        peer.add_trust(founder.genesis());
        peer.add_trust(founder.set_access(AccessMode::LinkViewer, 1, [9u8; 16]));
        peer.add_trust(founder.grant(b_id, Role::Member, [1u8; 16]));
        peer.add_trust(founder.grant(c_id, Role::Member, [2u8; 16]));
        let _ = riftpipe::sync::mesh::run(host, &df_task, &mut peer, &mut rx_f, false).await;
    });
    let (db_task, addr_b) = (db.clone(), host_addr.clone());
    let b_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        peer.set_identity(DeviceKey::from_seed(&[87u8; 32]), true);
        let _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr_b, &db_task, &mut peer, &mut rx_b, false).await;
    });
    let (stop_c, stop_c_rx) = tokio::sync::oneshot::channel::<()>();
    let (dc_task, addr_c) = (dc.clone(), host_addr.clone());
    let c_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        peer.set_identity(DeviceKey::from_seed(&[88u8; 32]), true);
        tokio::select! {
            _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr_c, &dc_task, &mut peer, &mut rx_c, false) => {}
            _ = stop_c_rx => {}
        }
        peer
    });

    wait_for(&[db.join("v1.bin"), dc.join("v1.bin")], "both members read").await;
    // Anyone with the link reads a Viewer board, so reading v1.bin doesn't mean the founder has
    // wrapped epoch 1 to a member yet. The revoke rotates only away from an epoch C holds, so
    // wait until both hold it (on a loaded machine C's wrap can trail its first read).
    for (d, what) in [(&db, "B holds epoch 1"), (&dc, "C holds epoch 1")] {
        wait_state(d, what, |s| s["epoch"].as_u64() >= Some(1)).await;
    }

    riftpipe::sync::control::append(&df, "revoke", &hex(&c_id)).unwrap();
    wait_state(&df, "the revoke rotated (viewer mode too)", |s| s["epoch"].as_u64() >= Some(2)).await;
    // Until the revoke reaches B, a write from C is concurrent with it: B, not knowing yet,
    // accepts it and later re-sends its tree (c.bin included) signed by itself, which the
    // founder rightly accepts from a member — the propagation window, not a gate failure.
    // So C writes only once B has applied the revoke too.
    let c_hex = hex(&c_id);
    wait_state(&db, "the member applied the revoke", |s| {
        s["epoch"].as_u64() >= Some(2)
            && s["members"].as_array().is_some_and(|a| !a.is_empty() && a.iter().all(|m| m["device"] != c_hex.as_str()))
    })
    .await;

    std::fs::write(dc.join("c.bin"), b"revoked write").unwrap();
    tx_c.send(dc.join("c.bin")).unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(!df.join("c.bin").exists(), "a revoked member's write is dropped by the founder");
    assert!(!db.join("c.bin").exists(), "a revoked member's write is dropped by the member");

    std::fs::write(df.join("v2.bin"), b"viewer two").unwrap();
    tx_f.send(df.join("v2.bin")).unwrap();
    wait_for(&[dc.join("v2.bin")], "a revoked member still reads a viewer board").await;

    riftpipe::sync::control::append(&df, "access", "restricted").unwrap();
    wait_state(&df, "restricted, rotated again", |s| s["epoch"].as_u64() >= Some(3)).await;
    std::fs::write(df.join("r.bin"), b"restricted").unwrap();
    tx_f.send(df.join("r.bin")).unwrap();
    wait_for(&[db.join("r.bin")], "the member reads after the switch").await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(!dc.join("r.bin").exists(), "the revoked member is blind once the board is restricted");

    let _ = stop_c.send(());
    let c_peer = c_task.await.unwrap();
    assert!(c_peer.epoch_held() < Some(2), "C was never wrapped into a post-revoke epoch");
    assert!(c_peer.epoch_known() >= Some(3), "C saw both rotations");

    f_task.abort();
    b_task.abort();
    for d in [&df, &db, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// `--discovery dht`: a joiner with NO bootstrap address finds the host purely
/// through the sealed board record on a pkarr relay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mesh_rendezvous_joiner_finds_host_without_bootstrap() {
    let relay = LocalPkarrRelay::spawn("127.0.0.1:0").unwrap();
    let cfg = dht_discovery(&relay);
    let dh = dir("rv-host");
    let dj = dir("rv-joiner");
    let secret = riftpipe_core::security::crypto::generate_secret();
    let topic = riftpipe_core::security::crypto::topic_from_secret(&secret);

    let host = MeshConn::join_with(JoinOpts {
        board: BoardSecret::Legacy(secret),
        bootstrap: None,
        secret_key: None,
        peers: riftpipe_core::network::reconnect::PeerBook::new(topic),
        discovery: cfg.clone(),
        relay_only: false,
        allowed_relays: Vec::new(),
    })
    .await
    .expect("host join");
    let host_id = host.endpoint().id();
    let (_tx_h, mut rx_h) = push_file(&dh, "a.md", b"# from host\n");
    let dh_task = dh.clone();
    let host_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::run(host, &dh_task, &mut peer, &mut rx_h, false).await;
    });
    wait_listed(&relay, &secret, host_id, "host publishes the board record").await;

    let joiner = MeshConn::join_with(JoinOpts {
        board: BoardSecret::Legacy(secret),
        bootstrap: None,
        secret_key: None,
        peers: riftpipe_core::network::reconnect::PeerBook::new(topic),
        discovery: cfg,
        relay_only: false,
        allowed_relays: Vec::new(),
    })
    .await
    .expect("joiner join");
    let (_tx_j, mut rx_j) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let dj_task = dj.clone();
    let joiner_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::run(joiner, &dj_task, &mut peer, &mut rx_j, false).await;
    });

    wait_for(&[dj.join("a.md")], "joiner gets a.md via the board record").await;
    assert_eq!(std::fs::read(dj.join("a.md")).unwrap(), b"# from host\n");

    host_task.abort();
    joiner_task.abort();
    std::fs::remove_dir_all(&dh).ok();
    std::fs::remove_dir_all(&dj).ok();
}

/// `--discovery dht`: once the ticket's host is gone, a new joiner holding only
/// that (dead) ticket still reaches the board — the record lists an earlier
/// joiner, which is the only peer that can supply `a.md`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mesh_rendezvous_finds_a_peer_when_the_ticket_host_is_gone() {
    let relay = LocalPkarrRelay::spawn("127.0.0.1:0").unwrap();
    let cfg = dht_discovery(&relay);
    let dh = dir("rvg-host");
    let dj1 = dir("rvg-j1");
    let dj2 = dir("rvg-j2");
    let secret = riftpipe_core::security::crypto::generate_secret();
    let topic = riftpipe_core::security::crypto::topic_from_secret(&secret);

    let host = MeshConn::join_with(JoinOpts {
        board: BoardSecret::Legacy(secret),
        bootstrap: None,
        secret_key: None,
        peers: riftpipe_core::network::reconnect::PeerBook::new(topic),
        discovery: cfg.clone(),
        relay_only: false,
        allowed_relays: Vec::new(),
    })
    .await
    .expect("host join");
    let addr = dialable_addr(&host).await;
    let ep_h = host.endpoint().clone();
    let (_tx_h, mut rx_h) = push_file(&dh, "a.md", b"# from host\n");
    let (stop, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let dh_task = dh.clone();
    let host_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        tokio::select! {
            _ = riftpipe::sync::mesh::run(host, &dh_task, &mut peer, &mut rx_h, false) => {}
            _ = stop_rx => {}
        }
    });

    let j1 = MeshConn::join_with(JoinOpts {
        board: BoardSecret::Legacy(secret),
        bootstrap: Some(addr.clone()),
        secret_key: None,
        peers: load_peer_book(&dj1, topic),
        discovery: cfg.clone(),
        relay_only: false,
        allowed_relays: Vec::new(),
    })
    .await
    .expect("j1 join");
    let j1_id = j1.endpoint().id();
    let (_tx_j1, mut rx_j1) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let dj1_task = dj1.clone();
    let j1_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::run(j1, &dj1_task, &mut peer, &mut rx_j1, false).await;
    });
    wait_for(&[dj1.join("a.md")], "j1 gets a.md from the host").await;
    wait_listed(&relay, &secret, j1_id, "j1 publishes itself into the board record").await;

    let _ = stop.send(());
    ep_h.close().await;
    tokio::time::sleep(Duration::from_secs(1)).await;

    let (_tx_j2, mut rx_j2) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let dj2_task = dj2.clone();
    let j2_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::join_and_run_with(BoardSecret::Legacy(secret), addr, cfg, &dj2_task, &mut peer, &mut rx_j2, false)
            .await;
    });
    wait_for(&[dj2.join("a.md")], "j2 gets a.md from j1, found via the board record").await;
    assert_eq!(std::fs::read(dj2.join("a.md")).unwrap(), b"# from host\n");

    host_task.abort();
    j1_task.abort();
    j2_task.abort();
    std::fs::remove_dir_all(&dh).ok();
    std::fs::remove_dir_all(&dj1).ok();
    std::fs::remove_dir_all(&dj2).ok();
}

/// One board member as `--discovery dht` runs it (no address lookup but its
/// MeshAddressLookup, the board record on `cfg`'s pkarr relay), on the iroh relays in
/// `relays` (a test relay's self-signed cert is accepted).
struct RecordPeer {
    endpoint: iroh::Endpoint,
    receiver: iroh_gossip::GossipReceiver,
    _router: iroh::protocol::Router,
    _rendezvous: riftpipe::net::rendezvous::Rendezvous,
}

/// `relay_only` drops the IP transports: the peer reaches others only through a relay, like
/// a joiner on another network that can't dial the LAN addresses a host lists.
async fn record_peer(secret: [u8; 32], cfg: &DiscoveryConfig, relays: iroh::RelayMap, relay_only: bool) -> RecordPeer {
    let lookup = riftpipe::net::mesh_address_lookup::MeshAddressLookup::default();
    let mut b = riftpipe::net::rendezvous::endpoint_builder(cfg)
        .relay_mode(iroh::RelayMode::Custom(relays))
        .ca_tls_config(iroh::tls::CaTlsConfig::insecure_skip_verify())
        .address_lookup(lookup.clone());
    if relay_only {
        b = b.clear_ip_transports();
    }
    let endpoint = b.bind().await.expect("bind");
    let gossip = iroh_gossip::Gossip::builder().spawn(endpoint.clone());
    let router = iroh::protocol::Router::builder(endpoint.clone()).accept(iroh_gossip::ALPN, gossip.clone()).spawn();
    let topic = iroh_gossip::TopicId::from_bytes(riftpipe_core::security::crypto::topic_from_secret(&secret));
    let (sender, receiver) = gossip.subscribe(topic, vec![]).await.expect("subscribe").split();
    let rendezvous = riftpipe::net::rendezvous::Rendezvous::spawn(endpoint.clone(), lookup, sender, secret, cfg)
        .expect("board record task");
    RecordPeer { endpoint, receiver, _router: router, _rendezvous: rendezvous }
}

/// tk_8deb01b7: a joiner on another network with no ticket, arriving right after the host
/// starts, resolves a record that lists only the host's LAN addresses (the host had no relay
/// yet). The host republishes as soon as it gets its relay, and the joiner looks again 2, 5,
/// 10 s later instead of 30 s, so it connects within 20 s of the host starting. Hermetic: a
/// local iroh relay (given to the host only after its first record is up) and a local pkarr relay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rendezvous_joiner_on_another_network_connects_soon_after_the_host_starts() {
    use futures_util::StreamExt;
    let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").unwrap();
    let cfg = dht_discovery(&pkarr);
    let (relay_map, relay_url, _relay_server) = iroh::test_utils::run_relay_server().await.expect("local iroh relay");
    let relay_config = relay_map.get(&relay_url).expect("the relay's config");
    let secret = riftpipe_core::security::crypto::generate_secret();

    let started = std::time::Instant::now();
    let host = record_peer(secret, &cfg, iroh::RelayMap::empty(), false).await;
    let host_id = host.endpoint.id();
    wait_listed(&pkarr, &secret, host_id, "host publishes its first board record").await;
    let rec = pkarr.get(&board_key(&secret).public()).and_then(|p| open_packet(&secret, &p)).expect("the record");
    let first = rec.entries.iter().find(|e| e.id == *host_id.as_bytes()).and_then(riftpipe::net::rendezvous::addr_of);
    let first = first.expect("the host's entry");
    assert!(first.addrs.iter().all(|a| a.is_ip()), "the first record lists only IPs: {first:?}");
    host.endpoint.insert_relay(relay_url, relay_config).await;

    let mut joiner = record_peer(secret, &cfg, relay_map, true).await;
    // It connects at ~6.5 s, on the joiner's 5 s retry; a loaded machine that misses that retry
    // gets the next one (10 s later), so 20 s. Without the fix a join takes 30-60 s, so 20 s
    // still fails it.
    let budget = Duration::from_secs(20).saturating_sub(started.elapsed());
    let up = tokio::time::timeout(budget, async {
        while let Some(ev) = joiner.receiver.next().await {
            if let Ok(iroh_gossip::Event::NeighborUp(id)) = ev {
                return Some(id);
            }
        }
        None
    })
    .await;
    let took = started.elapsed();
    assert_eq!(up.ok().flatten(), Some(host_id), "joiner connects to the host within 20 s of its start ({took:?})");
    eprintln!("joiner connected {took:?} after the host started");
    joiner.endpoint.close().await;
    host.endpoint.close().await;
}

/// tk_87f092e1: keep IP transports enabled and prove the first dial is on the wire
/// before publishing the relay URL. The bound UDP sink simulates an unreachable
/// LAN path without relying on routing, firewall rules, or public services.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rendezvous_relay_address_unblocks_pending_lan_dial() {
    use futures_util::StreamExt;
    use riftpipe::net::rendezvous::{publish_once, relay_backends};

    let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").unwrap();
    let cfg = dht_discovery(&pkarr);
    let (relay_map, relay_url, _relay_server) = iroh::test_utils::run_relay_server().await.expect("local iroh relay");
    let secret = riftpipe_core::security::crypto::generate_secret();
    let host = riftpipe::net::rendezvous::endpoint_builder(&cfg)
        .relay_mode(iroh::RelayMode::Custom(relay_map.clone()))
        .ca_tls_config(iroh::tls::CaTlsConfig::insecure_skip_verify())
        .clear_ip_transports()
        .bind()
        .await
        .expect("bind host");
    let gossip = iroh_gossip::Gossip::builder().spawn(host.clone());
    let _router = iroh::protocol::Router::builder(host.clone()).accept(iroh_gossip::ALPN, gossip.clone()).spawn();
    let _topic = gossip.subscribe(riftpipe::sync::mesh::topic_of(&BoardSecret::Legacy(secret)), vec![]).await.expect("host subscribes");
    tokio::time::timeout(Duration::from_secs(10), host.online()).await.expect("host relay is ready");

    let sink = tokio::net::UdpSocket::bind("127.0.0.1:0").await.expect("bind UDP sink");
    let lan_only = iroh::EndpointAddr::new(host.id()).with_ip_addr(sink.local_addr().unwrap());
    let backends = relay_backends(&host, &[pkarr.url().into()]);
    publish_once(&backends, &secret, &lan_only).await.expect("publish LAN-only record");

    let started = std::time::Instant::now();
    let mut joiner = record_peer(secret, &cfg, relay_map, false).await;
    let mut packet = [0; 2048];
    tokio::time::timeout(Duration::from_secs(10), sink.recv_from(&mut packet))
        .await
        .expect("LAN dial starts")
        .expect("receive LAN dial packet");
    eprintln!("LAN dial started after {:?}", started.elapsed());
    wait_listed(&pkarr, &secret, joiner.endpoint.id(), "joiner publishes before the host updates its entry").await;
    // The host doesn't run rendezvous, so it cannot join in the other direction.
    publish_once(&backends, &secret, &lan_only.with_relay_url(relay_url))
        .await
        .expect("publish the relay URL");
    let relay_published = std::time::Instant::now();
    let lookup = joiner.endpoint.address_lookup().expect("joiner address lookup");
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let mut result = std::pin::pin!(lookup.resolve(host.id()));
            if matches!(result.next().await, Some(Ok(Ok(item))) if item.relay_urls().next().is_some()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("joiner learns the relay URL");
    let relay_learned = std::time::Instant::now();
    eprintln!("joiner learned the relay URL {:?} after publication", relay_published.elapsed());
    // Measure the handshake separately from rendezvous pacing. Before the fix
    // NeighborUp took ~34 s after the lookup already knew the relay.
    let up = tokio::time::timeout(Duration::from_secs(6), async {
        while let Some(ev) = joiner.receiver.next().await {
            if let Ok(iroh_gossip::Event::NeighborUp(id)) = ev {
                return Some(id);
            }
        }
        None
    })
    .await;
    eprintln!(
        "joiner result {up:?} after {:?} since start, {:?} since relay learned",
        started.elapsed(),
        relay_learned.elapsed(),
    );
    assert_eq!(up.ok().flatten(), Some(host.id()), "joiner did not reach the host within 6 s of learning the relay");
    joiner.endpoint.close().await;
    host.close().await;
}

const RELAY_DIAL_ALPN: &[u8] = b"riftpipe/test-relay-dial";

struct RelayDialHost {
    endpoint: iroh::Endpoint,
    relay_map: iroh::RelayMap,
    relay_url: iroh::RelayUrl,
    blackhole: tokio::net::UdpSocket,
    _server: iroh_relay::server::Server,
}

impl RelayDialHost {
    async fn start() -> Self {
        let (relay_map, relay_url, server) = iroh::test_utils::run_relay_server_with(false).await.unwrap();
        let endpoint = Self::builder(relay_map.clone())
            .clear_ip_transports()
            .alpns(vec![RELAY_DIAL_ALPN.to_vec()])
            .bind()
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), endpoint.online())
            .await
            .expect("host relay is ready");
        let blackhole = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        Self {
            endpoint,
            relay_map,
            relay_url,
            blackhole,
            _server: server,
        }
    }

    fn builder(relay_map: iroh::RelayMap) -> iroh::endpoint::Builder {
        iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .relay_mode(iroh::RelayMode::Custom(relay_map))
            .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
            .ca_tls_config(iroh::tls::CaTlsConfig::insecure_skip_verify())
    }

    fn lan_addr(&self) -> iroh::EndpointAddr {
        iroh::EndpointAddr::new(self.endpoint.id()).with_ip_addr(self.blackhole.local_addr().unwrap())
    }

    async fn accept(&self) -> iroh::endpoint::Connection {
        self.endpoint
            .accept()
            .await
            .expect("incoming relay dial")
            .await
            .expect("accept relay dial")
    }
}

/// No gossip actor or second connect can help this dial. Read the board record
/// directly so only the address service (not rendezvous pacing) is under test.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn late_relay_completes_the_original_quic_dial() {
    use riftpipe::net::mesh_address_lookup::MeshAddressLookup;
    use riftpipe::net::rendezvous::{addr_of, publish_once, relay_backends, resolve_once};

    let host = RelayDialHost::start().await;
    let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").unwrap();
    let lookup = MeshAddressLookup::default();
    let _producer = lookup.start_relay_updates();
    let joiner = RelayDialHost::builder(host.relay_map.clone())
        .address_lookup(lookup.clone())
        .bind()
        .await
        .unwrap();
    let backends = relay_backends(&joiner, &[pkarr.url().into()]);
    let secret = riftpipe_core::security::crypto::generate_secret();
    let lan = host.lan_addr();
    publish_once(&backends, &secret, &lan)
        .await
        .expect("publish only the blackholed IP");
    for entry in resolve_once(&backends, &secret).await.entries {
        lookup.add_endpoint_addr(addr_of(&entry).unwrap());
    }

    let started = std::time::Instant::now();
    let mut dial = std::pin::pin!(joiner.connect(host.endpoint.id(), RELAY_DIAL_ALPN));
    let mut packet = [0; 2048];
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = &mut dial => panic!("original dial completed before the relay was published: {result:?}"),
            received = host.blackhole.recv_from(&mut packet) => received.expect("receive first dial packet"),
        }
    })
    .await
    .expect("initial LAN dial starts");
    eprintln!("original QUIC dial sent a LAN packet after {:?}", started.elapsed());
    publish_once(&backends, &secret, &lan.with_relay_url(host.relay_url.clone()))
        .await
        .expect("publish the relay");
    for entry in resolve_once(&backends, &secret).await.entries {
        lookup.add_endpoint_addr(addr_of(&entry).unwrap());
    }

    let learned = std::time::Instant::now();
    let connected =
        tokio::time::timeout(Duration::from_secs(6), async { tokio::join!(&mut dial, host.accept()) }).await;
    eprintln!(
        "original QUIC dial completed={} after {:?} from start, {:?} after learning the relay",
        connected.is_ok(),
        started.elapsed(),
        learned.elapsed()
    );
    let (connection, _accepted) = connected.expect("original QUIC dial completes within 6 s of learning the relay");
    assert_eq!(
        connection.expect("original dial succeeds").remote_id(),
        host.endpoint.id()
    );
    joiner.close().await;
    host.endpoint.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn both_mode_redial_refreshes_dns_while_a_board_backend_is_still_timing_out() {
    use futures_util::{FutureExt, StreamExt};
    use iroh::address_lookup::{AddressLookup, DnsAddressLookup, EndpointInfo, PkarrRelayClient};
    use iroh::endpoint::{ConnectError, ConnectingError, ConnectionError, PortmapperConfig};
    use riftpipe::net::mesh_address_lookup::MeshAddressLookup;
    use riftpipe::net::rendezvous::{endpoint_builder, Rendezvous};
    use tokio::time::{timeout, Instant};

    let host = RelayDialHost::start().await;
    let healthy = LocalPkarrRelay::spawn("127.0.0.1:0").unwrap();
    let blackhole = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = DiscoveryConfig {
        mode: DiscoveryMode::Both,
        pkarr_relays: Some(vec![healthy.url().into(), format!("http://{}", blackhole.local_addr().unwrap())]),
        ..Default::default()
    };
    let dns_origin = "dns.iroh.test".to_string();
    let dns = iroh::test_utils::DnsPkarrServer::run_with_origin(dns_origin.clone()).await.unwrap();
    let board = MeshAddressLookup::default();
    let id = host.endpoint.id();
    board.add_endpoint_addr(host.lan_addr()); // Stale ticket, seeded before dialing just as in MeshConn.
    let joiner = endpoint_builder(&cfg)
        .relay_mode(iroh::RelayMode::Custom(host.relay_map.clone()))
        .ca_tls_config(iroh::tls::CaTlsConfig::insecure_skip_verify())
        .portmapper_config(PortmapperConfig::Disabled)
        .clear_address_lookup()
        .address_lookup(DnsAddressLookup::builder(dns_origin).dns_resolver(dns.dns_resolver()))
        .address_lookup(board.clone())
        .bind()
        .await
        .unwrap();
    let gossip = iroh_gossip::Gossip::builder().spawn(joiner.clone());
    let secret = riftpipe_core::security::crypto::generate_secret();
    let (sender, _receiver) = gossip.subscribe(riftpipe::sync::mesh::topic_of(&BoardSecret::Legacy(secret)), vec![]).await.unwrap().split();
    let _rendezvous = Rendezvous::spawn(joiner.clone(), board.clone(), sender, secret, &cfg).expect("both-mode board task");

    let started = Instant::now();
    let mut first_dial = std::pin::pin!(joiner.connect(id, RELAY_DIAL_ALPN));
    let mut packet = [0; 2048];
    timeout(Duration::from_secs(5), async {
        tokio::select! {
            result = &mut first_dial => panic!("first dial unexpectedly finished: {result:?}"),
            received = host.blackhole.recv_from(&mut packet) => received.expect("receive first dial packet"),
        }
    })
    .await
    .expect("first dial uses the stale ticket's LAN address");
    let first_error = timeout(Duration::from_secs(36).saturating_sub(started.elapsed()), &mut first_dial)
        .await
        .expect("the QUIC handshake reaches its own idle timeout")
        .expect_err("neither resolver could reach the host yet");
    assert!(matches!(first_error, ConnectError::Connecting {
        source: ConnectingError::ConnectionError { source: ConnectionError::TimedOut, .. }, ..
    }), "unexpected first dial result: {first_error:?}");
    eprintln!("stale-ticket QUIC dial timed out after {:?}", started.elapsed());

    assert!(healthy.get(&board_key(&secret).public()).is_some(), "the healthy board backend is accepting puts");
    assert!(joiner.remote_info(id).await.is_some(), "the original iroh remote actor is still present");
    let mut probe = board.resolve(id).unwrap();
    assert!(probe.next().await.is_some());
    assert!(probe.next().now_or_never().is_none(), "a fresh lookup still sees the active quick-resolve phase");

    // Only DNS has a working address, and only after the first dial timed out.
    let info = EndpointInfo::from(iroh::EndpointAddr::new(id).with_relay_url(host.relay_url.clone()));
    let announce = info.to_pkarr_signed_packet(host.endpoint.secret_key(), 30).unwrap();
    PkarrRelayClient::new(dns.pkarr_url().clone(), joiner.tls_config().clone(), dns.dns_resolver())
        .publish(&announce)
        .await
        .expect("publish the host relay for local DNS");
    let (connection, _accepted) = timeout(Duration::from_secs(5), async {
        tokio::join!(joiner.connect(id, RELAY_DIAL_ALPN), host.accept())
    })
    .await
    .expect("the next dial reruns DNS and reaches the relay without waiting for the board backend");
    assert_eq!(connection.expect("later dial succeeds").remote_id(), id);
    eprintln!("DNS redial connected while board rendezvous was still active");
    joiner.close().await;
    host.endpoint.close().await;
}

/// A native joiner keeps its endpoint key in `<dir>/.riftpipe-endpoint`, so a rejoin (a
/// restarted `connect` / `boards run` session) dials out as the SAME EndpointId: the host's
/// peer book keeps one live id for it instead of one dead id per session, and the rejoined
/// session still catches up on what changed while it was away.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rejoining_native_joiner_reuses_its_endpoint_id() {
    use riftpipe::sync::mesh::ENDPOINT_KEY_FILE;
    let dh = dir("rejoin-id-host");
    let dj = dir("rejoin-id-joiner");
    std::fs::write(dh.join("a.md"), "# a\n").unwrap();
    let secret = riftpipe_core::security::crypto::generate_secret();
    let topic = riftpipe_core::security::crypto::topic_from_secret(&secret);
    let host = MeshConn::join(BoardSecret::Legacy(secret), None).await.expect("host join");
    let addr = dialable_addr(&host).await;
    let (tx_h, mut rx_h) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    tx_h.send(dh.join("a.md")).unwrap();
    let dh_task = dh.clone();
    let host_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let _ = riftpipe::sync::mesh::run(host, &dh_task, &mut peer, &mut rx_h, false).await;
    });

    let session = |n: u8| {
        let (dj, addr) = (dj.clone(), addr.clone());
        tokio::spawn(async move {
            let (_tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
            let mut peer = TreePeer::new();
            let _ = riftpipe::sync::mesh::join_and_run(BoardSecret::Legacy(secret), addr, &dj, &mut peer, &mut rx, false).await;
            n
        })
    };
    let host_book = || load_peer_book(&dh, topic).ids().to_vec();

    let s1 = session(1);
    wait_for(&[dj.join("a.md")], "first session syncs").await;
    let key_file = dj.join(ENDPOINT_KEY_FILE);
    let key1 = std::fs::read(&key_file).expect("the joiner persisted its endpoint key");
    tokio::time::timeout(BUDGET, async {
        while host_book().is_empty() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("host never noted the joiner");
    let first_id = host_book();
    assert_eq!(first_id.len(), 1);
    s1.abort();
    let _ = s1.await;

    // A change while the joiner is away, then the joiner comes back on the same dir.
    std::fs::write(dh.join("gap.md"), "# made while away\n").unwrap();
    tx_h.send(dh.join("gap.md")).unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    let s2 = session(2);
    wait_for(&[dj.join("gap.md")], "the rejoined session catches up").await;
    assert_eq!(std::fs::read(&key_file).unwrap(), key1, "the key file isn't re-minted");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(host_book(), first_id, "one id for the joiner across sessions, not one per session");

    s2.abort();
    host_task.abort();
    std::fs::remove_dir_all(&dh).ok();
    std::fs::remove_dir_all(&dj).ok();
}

/// Creator-bound claims stop an unclaimed or modified peer's stray genesis (forged
/// `BoundGenesis` or legacy `Genesis`), even when a third peer hears B BEFORE the real creator A.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creator_bound_stray_claim_rejected_on_third_peer() {
    use riftpipe::security::auth_store::{auth_path, load, Loaded};
    use riftpipe::sync::tree::AuthRestore;
    use riftpipe_core::security::identity::{DeviceKey, Role};
    use riftpipe_core::sync::MeshMsg;

    let (da, dc) = (dir("cb-stray-a"), dir("cb-stray-c"));
    let a_key = DeviceKey::from_seed(&[101u8; 32]);
    let b_key = DeviceKey::from_seed(&[102u8; 32]);
    let c_key = DeviceKey::from_seed(&[103u8; 32]);
    let a_hex = hex(&a_key.id());
    let b_hex = hex(&b_key.id());

    let board = BoardSecret::generate_bound(a_key.id());
    let topic = board.topic();
    let binding = BoardBinding::from_secret(&board);

    // Start third peer C first so it hears B before creator A ever joins.
    let c_conn = MeshConn::join(board, None).await.expect("C join");
    let c_addr = dialable_addr(&c_conn).await;
    let (_tx_c, mut rx_c) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (stop_c, stop_c_rx) = tokio::sync::oneshot::channel::<()>();
    let dc_task = dc.clone();
    let c_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        peer.set_identity(DeviceKey::from_seed(&[103u8; 32]), true);
        tokio::select! {
            _ = riftpipe::sync::mesh::run(c_conn, &dc_task, &mut peer, &mut rx_c, false) => {}
            _ = stop_c_rx => {}
        }
    });

    // Non-creator B connects to C first and broadcasts BOTH forged BoundGenesis and legacy Genesis.
    let b_conn = MeshConn::join(board, Some(c_addr.clone())).await.expect("B join");
    wait_state(&dc, "C is initialized", |s| s["members"].is_array()).await;
    tokio::time::timeout(BUDGET, async {
        while read_sync_status(&dc).is_none_or(|st| st.peers < 1) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("C sees B as a neighbor");
    b_conn
        .broadcast_for_test(&MeshMsg::Trust(b_key.bound_genesis(&topic, None)))
        .await
        .expect("B broadcasts forged BoundGenesis");
    b_conn
        .broadcast_for_test(&MeshMsg::Trust(b_key.genesis()))
        .await
        .expect("B broadcasts legacy Genesis");
    tokio::time::sleep(Duration::from_secs(2)).await;

    let c_state = riftpipe::sync::control::read_state(&dc).expect("C auth state");
    assert!(
        c_state["members"].as_array().is_some_and(|m| m.is_empty()),
        "C must reject B's forged BoundGenesis and legacy Genesis: {c_state}"
    );
    assert!(matches!(load(&auth_path(&dc, &topic), &topic, &c_key), Loaded::Absent));

    // Now the real creator A arrives, grants C, and pushes a sealed file.
    let (_tx_a, mut rx_a) = push_file(&da, "truth.bin", b"from real creator");
    let da_task = da.clone();
    let a_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        peer.set_board(binding);
        let grant = a_key.grant(c_key.id(), Role::Member, [1u8; 16]);
        peer.set_identity(a_key, true);
        let gen = peer.make_genesis(None).expect("BoundGenesis");
        assert!(peer.add_trust(gen));
        peer.add_trust(grant);
        let _ = riftpipe::sync::mesh::join_and_run(board, c_addr, &da_task, &mut peer, &mut rx_a, false).await;
    });

    wait_for(&[dc.join("truth.bin")], "C accepts creator A's BoundGenesis and syncs").await;
    let c_state = riftpipe::sync::control::read_state(&dc).expect("C updated auth state");
    let members = c_state["members"].as_array().unwrap();
    assert!(
        members.iter().any(|m| m["device"] == a_hex.as_str() && m["founder"] == true),
        "A is founder: {c_state}"
    );
    assert!(
        !members.iter().any(|m| m["device"] == b_hex.as_str()),
        "B stays excluded: {c_state}"
    );

    let _ = stop_c.send(());
    let _ = c_task.await;
    a_task.abort();
    let _ = b_conn.endpoint().close().await;

    // Verify C persists A as founder across restart.
    let mut c_restarted = TreePeer::new();
    c_restarted.set_board(binding);
    c_restarted.set_identity(DeviceKey::from_seed(&[103u8; 32]), true);
    assert!(matches!(c_restarted.restore_auth(&dc), AuthRestore::Restored { .. }));
    assert_eq!(c_restarted.founder(), Some(DeviceKey::from_seed(&[101u8; 32]).id()));

    for d in [&da, &dc] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// Simulated v7 peer interoperating with a v8 host on a legacy v1 board (`BoardSecret::Legacy`):
/// (a) files sync cleanly both ways,
/// (b) v8 `VersionMonitor` flags `theirs=7 ours=8`,
/// (c) legacy `Genesis` claim from the v7 peer applies on v8 and both converge,
/// (d) v8-only frames (`BoundGenesis`, `ClaimDelegation`) fail decoding cleanly under `LegacyV7MeshMsg`
///     without breaking the session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v7_peer_interops_on_legacy_board_and_skips_v8_frames() {
    use futures_util::StreamExt;
    use riftpipe::net::mesh_address_lookup::MeshAddressLookup;
    use riftpipe::sync::mesh::{topic_of, write_host, HostFile};
    use riftpipe_core::security::epoch::AccessMode;
    use riftpipe_core::security::identity::{DeviceKey, Role, TrustLog};
    use riftpipe_core::security::passkey::{PasskeyAssertion, PasskeyCredential};
    use riftpipe_core::sync::{MeshMsg, SyncMsg, VersionMonitor, PROTOCOL_VERSION};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[derive(serde::Deserialize)]
    enum LegacyV7TrustEntry {
        #[allow(dead_code)]
        Genesis { founder: [u8; 32], sig: Vec<u8> },
        #[allow(dead_code)]
        Grant { device: [u8; 32], role: Role, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
        #[allow(dead_code)]
        Revoke { device: [u8; 32], by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
        #[allow(dead_code)]
        Passkey { cred: PasskeyCredential, role: Role, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
        #[allow(dead_code)]
        PasskeyLink { device: [u8; 32], cred_id: Vec<u8>, nonce: [u8; 16], assertion: PasskeyAssertion },
        #[allow(dead_code)]
        Access { mode: AccessMode, clock: u64, by: [u8; 32], nonce: [u8; 16], sig: Vec<u8> },
    }

    #[derive(serde::Deserialize)]
    enum LegacyV7MeshMsg {
        Sync(SyncMsg),
        #[allow(dead_code)]
        Presence { id: [u8; 32], neighbors: Vec<[u8; 32]> },
        Chunk { id: u64, index: u32, total: u32, bytes: Vec<u8> },
        #[allow(dead_code)]
        Version { id: [u8; 32], proto: u32 },
        #[allow(dead_code)]
        Trust(LegacyV7TrustEntry),
        #[allow(dead_code)]
        SignedSync(riftpipe_core::security::identity::SignedWrite),
        #[allow(dead_code)]
        Request(riftpipe_core::security::onboard::JoinRequest),
        #[allow(dead_code)]
        Epoch(riftpipe_core::security::epoch::EpochAnnounce),
        #[allow(dead_code)]
        Sealed(riftpipe_core::security::epoch::SealedMsg),
        #[allow(dead_code)]
        AuthComplete { id: [u8; 32], founder: Option<[u8; 32]> },
        #[allow(dead_code)]
        AuthCompleteRequest,
    }

    let (da, db) = (dir("v7-v8-a"), dir("v7-v8-b"));

    let secret = riftpipe_core::security::crypto::generate_secret();
    let board = BoardSecret::Legacy(secret);
    let topic = board.topic();
    let binding = BoardBinding::from_secret(&board);
    let host_sk = iroh::SecretKey::generate();
    write_host(
        &da,
        &HostFile {
            version: 1,
            sk: host_sk.to_bytes(),
            board,
            auth_mark: 0,
            delegated: None,
        },
    )
    .expect("write legacy v1 host file");

    let a_key = DeviceKey::from_seed(&[206u8; 32]);
    let host_conn = MeshConn::join(board, None).await.expect("v8 host join");
    let a_addr = dialable_addr(&host_conn).await;
    let (tx_a, mut rx_a) = push_file(&da, "from-v8.toml", b"from = \"v8\"\n");
    let (stop_a, stop_a_rx) = tokio::sync::oneshot::channel::<()>();
    let da_task = da.clone();
    let a_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        peer.set_board(binding);
        peer.set_identity(a_key, false);
        tokio::select! {
            _ = riftpipe::sync::mesh::run(host_conn, &da_task, &mut peer, &mut rx_a, false) => {}
            _ = stop_a_rx => {}
        }
    });
    wait_state(&da, "v8 host initialized", |s| s["members"].is_array()).await;

    // Simulated v7 peer on the same legacy topic.
    let v7_key = DeviceKey::from_seed(&[207u8; 32]);
    let v7_id = v7_key.id();
    let v7_hex = hex(&v7_id);
    let lookup = MeshAddressLookup::default();
    lookup.add_endpoint_addr(a_addr.clone());
    let v7_ep = riftpipe::net::rendezvous::endpoint_builder(&DiscoveryConfig::default())
        .address_lookup(lookup)
        .bind()
        .await
        .expect("v7 endpoint bind");
    let v7_ep_id = *v7_ep.id().as_bytes();
    let v7_gossip = iroh_gossip::Gossip::builder().spawn(v7_ep.clone());
    let _v7_router = iroh::protocol::Router::builder(v7_ep.clone())
        .accept(iroh_gossip::ALPN, v7_gossip.clone())
        .spawn();
    let (v7_sender, mut v7_receiver) = v7_gossip
        .subscribe(topic_of(&board), vec![a_addr.id])
        .await
        .expect("v7 subscribe")
        .split();

    let cipher = board.mesh_cipher();
    let seal_and_send = |msg: &MeshMsg| {
        let plain = postcard::to_allocvec(msg).unwrap();
        bytes::Bytes::from(cipher.seal(&plain))
    };

    let skipped_v8 = Arc::new(AtomicUsize::new(0));
    let skipped_v8_task = skipped_v8.clone();
    let v7_neighbors = Arc::new(AtomicUsize::new(0));
    let v7_neighbors_task = v7_neighbors.clone();
    let db_task = db.clone();
    let cipher_rx = board.mesh_cipher();
    let (v7_up_tx, v7_up_rx) = tokio::sync::oneshot::channel::<()>();
    let v7_rx_task = tokio::spawn(async move {
        let mut v7_up_tx = Some(v7_up_tx);
        let mut chunks: HashMap<u64, Vec<Option<Vec<u8>>>> = HashMap::new();
        while let Some(Ok(ev)) = v7_receiver.next().await {
            match ev {
                iroh_gossip::Event::NeighborUp(_) => {
                    v7_neighbors_task.fetch_add(1, Ordering::Relaxed);
                    if let Some(tx) = v7_up_tx.take() {
                        let _ = tx.send(());
                    }
                    continue;
                }
                iroh_gossip::Event::Received(m) => {
                    let Some(plain) = cipher_rx.open(&m.content) else { continue };
                    let decoded = match postcard::from_bytes::<LegacyV7MeshMsg>(&plain) {
                        Ok(LegacyV7MeshMsg::Chunk { id, index, total, bytes }) => {
                            let entry = chunks.entry(id).or_insert_with(|| vec![None; total as usize]);
                            if let Some(slot) = entry.get_mut(index as usize) {
                                *slot = Some(bytes);
                            }
                            if entry.iter().all(|s| s.is_some()) {
                                let full: Vec<u8> = chunks
                                    .remove(&id)
                                    .unwrap()
                                    .into_iter()
                                    .flatten()
                                    .flatten()
                                    .collect();
                                match postcard::from_bytes::<LegacyV7MeshMsg>(&full) {
                                    Ok(msg) => msg,
                                    Err(_) => {
                                        skipped_v8_task.fetch_add(1, Ordering::Relaxed);
                                        continue;
                                    }
                                }
                            } else {
                                continue;
                            }
                        }
                        Ok(msg) => msg,
                        Err(_) => {
                            skipped_v8_task.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                    };
                    let sync_msg = match decoded {
                        LegacyV7MeshMsg::Sync(s) => Some(s),
                        LegacyV7MeshMsg::SignedSync(sw) => {
                            postcard::from_bytes::<SyncMsg>(&sw.payload).ok()
                        }
                        _ => None,
                    };
                    if let Some(SyncMsg::Lww { path, bytes, .. }) = sync_msg {
                        let target = db_task.join(&path);
                        if let Some(parent) = target.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        let _ = std::fs::write(target, bytes);
                    }
                }
                _ => {}
            }
        }
    });

    // Wait for both sides to see NeighborUp, then announce v7 Version, legacy Genesis,
    // Hello, and a file from v7.
    tokio::time::timeout(BUDGET, v7_up_rx)
        .await
        .expect("v7 NeighborUp timed out")
        .expect("v7_rx_task dropped");
    wait_until("v8 host sees v7 neighbor", POLL, || {
        read_sync_status(&da).is_some_and(|st| st.peers >= 1)
    });
    v7_sender
        .broadcast(seal_and_send(&MeshMsg::Version { id: v7_ep_id, proto: 7 }))
        .await
        .expect("v7 sends Version { proto: 7 }");
    let v7_genesis = v7_key.genesis();
    v7_sender
        .broadcast(seal_and_send(&MeshMsg::Trust(v7_genesis.clone())))
        .await
        .expect("v7 sends legacy Genesis");
    v7_sender
        .broadcast(seal_and_send(&MeshMsg::Trust(
            v7_key.set_access(AccessMode::LinkEditor, 1, [1u8; 16]),
        )))
        .await
        .expect("v7 sets LinkEditor access");
    v7_sender
        .broadcast(seal_and_send(&MeshMsg::Sync(SyncMsg::Hello {
            versions: vec![],
            lww_versions: vec![],
        })))
        .await
        .expect("v7 sends Hello");
    v7_sender
        .broadcast(seal_and_send(&MeshMsg::Sync(SyncMsg::Lww {
            path: "from-v7.toml".into(),
            version: 1,
            bytes: b"from = \"v7\"\n".to_vec(),
        })))
        .await
        .expect("v7 sends from-v7.toml");

    // (a) Files sync cleanly both ways.
    wait_for(&[da.join("from-v7.toml"), db.join("from-v8.toml")], "v7/v8 bidirectional file sync").await;
    assert_eq!(std::fs::read(da.join("from-v7.toml")).unwrap(), b"from = \"v7\"\n");
    assert_eq!(std::fs::read(db.join("from-v8.toml")).unwrap(), b"from = \"v8\"\n");

    // (b) v10 VersionMonitor flags theirs=7 ours=10, theirs=8 ours=10, and theirs=9 ours=10.
    assert_eq!(PROTOCOL_VERSION, 10);
    let mut vm = VersionMonitor::new();
    let flagged = vm.on_version(v7_ep_id, 7).expect("VersionMonitor flags v7 peer");
    assert_eq!((flagged.proto, PROTOCOL_VERSION), (7, 10));
    let flagged_v8 = vm.on_version([8u8; 32], 8).expect("VersionMonitor flags v8 peer");
    assert_eq!((flagged_v8.proto, PROTOCOL_VERSION), (8, 10));
    let flagged_v9 = vm.on_version([9u8; 32], 9).expect("VersionMonitor flags v9 peer");
    assert_eq!((flagged_v9.proto, PROTOCOL_VERSION), (9, 10));

    // (c) Legacy Genesis claim from v7 peer applies on v8 and both converge.
    wait_state(&da, "v8 host accepts v7 peer's legacy Genesis", |s| {
        s["members"]
            .as_array()
            .is_some_and(|m| m.iter().any(|e| e["device"] == v7_hex.as_str() && e["founder"] == true))
    })
    .await;
    let mut v7_log = TrustLog::new();
    v7_log.set_board(binding);
    assert!(v7_log.apply(v7_genesis));
    assert_eq!(v7_log.founder(), Some(v7_id));

    // (d) v8-only frames (BoundGenesis, ClaimDelegation) fail decoding cleanly under LegacyV7MeshMsg
    //     without breaking the session (subsequent v7-compatible file sync still works).
    let other_key = DeviceKey::from_seed(&[208u8; 32]);
    let delegation = v7_key.delegate_claim(&topic, other_key.id(), [9u8; 16]);
    let bound_genesis = other_key.bound_genesis(&topic, Some(delegation.clone()));
    let _ = tokio::time::timeout(Duration::from_secs(10), v7_ep.online()).await;
    let injector = MeshConn::join(board, Some(v7_ep.addr())).await.expect("injector join");
    wait_until("v7 peer sees injector neighbor", POLL, || {
        v7_neighbors.load(Ordering::Relaxed) >= 2
    });
    injector
        .broadcast_for_test(&MeshMsg::Trust(bound_genesis))
        .await
        .expect("broadcast BoundGenesis");
    injector
        .broadcast_for_test(&MeshMsg::ClaimDelegation(delegation))
        .await
        .expect("broadcast ClaimDelegation");
    wait_until("v7 peer skipped both v8-only frames cleanly", POLL, || {
        skipped_v8.load(Ordering::Relaxed) >= 2
    });

    // Confirm session is still alive after skipping v8-only frames.
    std::fs::write(da.join("after-skip.toml"), "still = \"alive\"\n").unwrap();
    tx_a.send(da.join("after-skip.toml")).unwrap();
    wait_for(&[db.join("after-skip.toml")], "v7 session continues receiving after skipping v8 frames").await;
    assert_eq!(std::fs::read(db.join("after-skip.toml")).unwrap(), b"still = \"alive\"\n");

    v7_rx_task.abort();
    let _ = stop_a.send(());
    let _ = a_task.await;
    let _ = injector.endpoint().close().await;
    let _ = v7_ep.close().await;
    for d in [&da, &db] {
        std::fs::remove_dir_all(d).ok();
    }
}

async fn wait_host_addr(conn: &MeshConn) -> iroh::EndpointAddr {
    let _ = tokio::time::timeout(Duration::from_secs(10), conn.endpoint().online()).await;
    let mut addr = conn.endpoint().addr();
    for _ in 0..100 {
        if !addr.addrs.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        addr = conn.endpoint().addr();
    }
    assert!(!addr.addrs.is_empty(), "host never got a dialable address");
    addr
}

fn wal_payloads(path: &std::path::Path) -> Vec<String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter(|l| !l.is_empty())
        .map(|l| {
            assert!(l.starts_with('@'), "expected canonical WAL frame line, got {l:?}");
            l.splitn(4, ' ')
                .nth(3)
                .unwrap_or_else(|| panic!("malformed WAL frame line: {l:?}"))
                .to_string()
        })
        .collect()
}

fn append_wal_line(path: &std::path::Path, line: &str) {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    writeln!(f, "{line}").unwrap();
}

/// Writer -> strict sink (`.wal`, `.md`, LWW): all inbound files arrive byte-identical,
/// while local edits, new files, and deletes on the sink emit zero outbound mutations.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writer_to_strict_sink_receives_all_types_and_emits_zero_outbound() {
    use riftpipe::sync::mesh::{join_and_run_with_opts, run_with, RunOpts};

    let dw = dir("sink-strict-writer");
    let ds = dir("sink-strict-sink");
    let secret = riftpipe_core::security::crypto::generate_secret();
    let board = BoardSecret::Legacy(secret);

    let host = MeshConn::join(board, None).await.expect("writer host join");
    let host_addr = wait_host_addr(&host).await;

    // Seed initial writer files across all three sync types: .wal, .md, and LWW.
    std::fs::write(dw.join("events.wal"), "{\"seq\":1}\n").unwrap();
    std::fs::write(dw.join("board.md"), "# writer board\n").unwrap();
    std::fs::write(dw.join("data.json"), "{\"v\":1}").unwrap();

    let (tx_w, rx_w) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (stop_w_tx, stop_w_rx) = tokio::sync::oneshot::channel();
    let (stop_s_tx, stop_s_rx) = tokio::sync::oneshot::channel();

    let dw_task = dw.clone();
    let w_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        run_with(
            host,
            &dw_task,
            &mut peer,
            RunOpts::new().with_watch(rx_w).with_shutdown(stop_w_rx),
        )
        .await
    });

    let (ds_task, addr) = (ds.clone(), host_addr.clone());
    let s_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        join_and_run_with_opts(
            board,
            addr,
            DiscoveryConfig::default(),
            &ds_task,
            &mut peer,
            RunOpts::sink().with_shutdown(stop_s_rx),
        )
        .await
    });

    wait_for(
        &[ds.join("events.wal"), ds.join("board.md"), ds.join("data.json")],
        "strict sink receives writer .wal, .md, and LWW files",
    )
    .await;
    assert_eq!(wal_payloads(&ds.join("events.wal")), vec!["{\"seq\":1}"]);
    assert_eq!(std::fs::read_to_string(ds.join("board.md")).unwrap(), "# writer board\n");
    assert_eq!(std::fs::read_to_string(ds.join("data.json")).unwrap(), "{\"v\":1}");

    // Mutate and delete locally on the strict sink: none of these may reach the writer.
    std::fs::write(ds.join("board.md"), "# local sink mutation\n").unwrap();
    append_wal_line(&ds.join("events.wal"), "{\"seq\":999,\"from\":\"sink\"}");
    std::fs::write(ds.join("sink-only.json"), "{\"sink\":true}").unwrap();
    std::fs::write(ds.join("sink-only.wal"), "{\"sink_wal\":true}\n").unwrap();
    std::fs::remove_file(ds.join("data.json")).unwrap();

    // Writer emits a fresh update after sink mutations so we prove the link is active
    // and anti-entropy has settled while emitting zero sink mutations back.
    std::fs::write(dw.join("after.json"), "{\"ok\":true}").unwrap();
    tx_w.send(dw.join("after.json")).unwrap();
    wait_for(&[ds.join("after.json")], "strict sink keeps receiving writer updates").await;
    tokio::time::sleep(Duration::from_secs(4)).await;

    assert!(!dw.join("sink-only.json").exists(), "strict sink LWW file leaked to writer");
    assert!(!dw.join("sink-only.wal").exists(), "strict sink WAL file leaked to writer");
    assert_eq!(
        std::fs::read_to_string(dw.join("board.md")).unwrap(),
        "# writer board\n",
        "strict sink .md edit leaked to writer"
    );
    assert_eq!(
        wal_payloads(&dw.join("events.wal")),
        vec!["{\"seq\":1}"],
        "strict sink .wal append leaked to writer"
    );
    assert_eq!(
        std::fs::read_to_string(dw.join("data.json")).unwrap(),
        "{\"v\":1}",
        "strict sink delete propagated to writer"
    );

    let _ = stop_s_tx.send(());
    let _ = stop_w_tx.send(());
    let s_res = tokio::time::timeout(Duration::from_secs(10), s_task)
        .await
        .expect("sink shutdown timed out")
        .expect("sink task panicked");
    let w_res = tokio::time::timeout(Duration::from_secs(10), w_task)
        .await
        .expect("writer shutdown timed out")
        .expect("writer task panicked");
    assert!(s_res.is_ok(), "sink shutdown returned error: {s_res:?}");
    assert!(w_res.is_ok(), "writer shutdown returned error: {w_res:?}");

    for d in [&dw, &ds] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// Writer -> allow-listed sink (`checkpoints/`): writer `.wal` arrives on sink,
/// `checkpoints/writer.json` reaches writer, while non-allow-listed edits/deletes
/// (including sibling prefix `checkpoints2/nope.json`) never propagate and anti-entropy settles.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writer_to_allow_listed_sink_publishes_only_allow_listed_paths() {
    use riftpipe::sync::mesh::{join_and_run_with_opts, run_with, RunOpts};

    let dw = dir("sink-allow-writer");
    let ds = dir("sink-allow-sink");
    let secret = riftpipe_core::security::crypto::generate_secret();
    let board = BoardSecret::Legacy(secret);

    let host = MeshConn::join(board, None).await.expect("writer host join");
    let host_addr = wait_host_addr(&host).await;

    std::fs::create_dir_all(dw.join("metrics")).unwrap();
    std::fs::write(dw.join("metrics/events.wal"), "{\"m\":1}\n").unwrap();
    std::fs::write(dw.join("writer.json"), "{\"owner\":\"writer\"}").unwrap();
    std::fs::write(dw.join("board.md"), "# authoritative\n").unwrap();

    let (tx_w, rx_w) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (tx_s, rx_s) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (stop_w_tx, stop_w_rx) = tokio::sync::oneshot::channel();
    let (stop_s_tx, stop_s_rx) = tokio::sync::oneshot::channel();

    let dw_task = dw.clone();
    let w_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        run_with(
            host,
            &dw_task,
            &mut peer,
            RunOpts::new().with_watch(rx_w).with_shutdown(stop_w_rx),
        )
        .await
    });

    let (ds_task, addr) = (ds.clone(), host_addr.clone());
    let s_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        join_and_run_with_opts(
            board,
            addr,
            DiscoveryConfig::default(),
            &ds_task,
            &mut peer,
            RunOpts::sink_allowing(["checkpoints/"])
                .with_watch(rx_s)
                .with_shutdown(stop_s_rx),
        )
        .await
    });

    wait_for(
        &[ds.join("metrics/events.wal"), ds.join("writer.json"), ds.join("board.md")],
        "allow-listed sink receives writer files",
    )
    .await;
    assert_eq!(wal_payloads(&ds.join("metrics/events.wal")), vec!["{\"m\":1}"]);

    // Sink writes both allow-listed and non-allow-listed paths (including sibling prefix
    // `checkpoints2/`), plus deletes a writer-owned file locally.
    std::fs::create_dir_all(ds.join("checkpoints")).unwrap();
    std::fs::create_dir_all(ds.join("checkpoints2")).unwrap();
    std::fs::write(ds.join("checkpoints/writer.json"), "{\"cursor\":42}").unwrap();
    std::fs::write(ds.join("checkpoints2/nope.json"), "{\"nope\":true}").unwrap();
    std::fs::write(ds.join("disallowed.json"), "{\"nope\":true}").unwrap();
    std::fs::remove_file(ds.join("writer.json")).unwrap();

    tx_s.send(ds.join("checkpoints/writer.json")).unwrap();
    tx_s.send(ds.join("checkpoints2/nope.json")).unwrap();
    tx_s.send(ds.join("disallowed.json")).unwrap();
    tx_s.send(ds.join("writer.json")).unwrap();

    wait_for(
        &[dw.join("checkpoints/writer.json")],
        "allow-listed checkpoint reaches writer",
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(dw.join("checkpoints/writer.json")).unwrap(),
        "{\"cursor\":42}"
    );

    // Confirm another round-trip and let delete/anti-entropy ticks settle.
    append_wal_line(&dw.join("metrics/events.wal"), "{\"m\":2}");
    tx_w.send(dw.join("metrics/events.wal")).unwrap();
    tokio::time::timeout(BUDGET, async {
        while wal_payloads(&ds.join("metrics/events.wal")) != vec!["{\"m\":1}", "{\"m\":2}"] {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("writer WAL append arrives on allow-listed sink");

    tokio::time::sleep(Duration::from_secs(4)).await;

    assert!(
        !dw.join("checkpoints2/nope.json").exists(),
        "sibling prefix checkpoints2/ must not bypass checkpoints/ allow-list"
    );
    assert!(
        !dw.join("disallowed.json").exists(),
        "non-allow-listed file leaked to writer"
    );
    assert_eq!(
        std::fs::read_to_string(dw.join("writer.json")).unwrap(),
        "{\"owner\":\"writer\"}",
        "non-allow-listed delete propagated to writer"
    );

    // Anti-entropy settles with no loop: idle `.riftpipe-sync.json` and files stay stable.
    let status_file = ds.join(riftpipe::sync::status::SYNC_FILE);
    let snap_before = std::fs::read(&status_file).unwrap();
    let ckpt_mtime = std::fs::metadata(dw.join("checkpoints/writer.json"))
        .and_then(|m| m.modified())
        .unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(std::fs::read(&status_file).unwrap(), snap_before);
    assert_eq!(
        std::fs::metadata(dw.join("checkpoints/writer.json"))
            .and_then(|m| m.modified())
            .unwrap(),
        ckpt_mtime
    );

    let _ = stop_s_tx.send(());
    let _ = stop_w_tx.send(());
    let s_res = tokio::time::timeout(Duration::from_secs(10), s_task)
        .await
        .expect("allow-listed sink shutdown timed out")
        .expect("allow-listed sink task panicked");
    let w_res = tokio::time::timeout(Duration::from_secs(10), w_task)
        .await
        .expect("writer shutdown timed out")
        .expect("writer task panicked");
    assert!(s_res.is_ok(), "sink shutdown returned error: {s_res:?}");
    assert!(w_res.is_ok(), "writer shutdown returned error: {w_res:?}");

    for d in [&dw, &ds] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// Restricted `LinkViewer` board: a strict sink joins without write approval or device grant
/// and receives initial and subsequent writer updates.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restricted_link_viewer_strict_sink_receives_without_write_approval() {
    use riftpipe::sync::mesh::{join_and_run_with_opts, run_with, RunOpts};
    use riftpipe_core::security::epoch::AccessMode;
    use riftpipe_core::security::identity::DeviceKey;

    let df = dir("sink-lv-founder");
    let ds = dir("sink-lv-sink");
    let secret = riftpipe_core::security::crypto::generate_secret();
    let board = BoardSecret::Legacy(secret);

    let host = MeshConn::join(board, None).await.expect("founder host join");
    let host_addr = wait_host_addr(&host).await;

    std::fs::write(df.join("events.wal"), "{\"n\":1}\n").unwrap();
    std::fs::write(df.join("board.md"), "# link-viewer board\n").unwrap();

    let (tx_f, rx_f) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (stop_f_tx, stop_f_rx) = tokio::sync::oneshot::channel();
    let (stop_s_tx, stop_s_rx) = tokio::sync::oneshot::channel();

    let df_task = df.clone();
    let f_task = tokio::spawn(async move {
        let founder = DeviceKey::from_seed(&[91u8; 32]);
        let mut peer = TreePeer::new();
        peer.set_identity(DeviceKey::from_seed(&[91u8; 32]), true);
        peer.set_board(BoardBinding::legacy(topic_from_secret(&secret)));
        peer.add_trust(founder.genesis());
        peer.add_trust(founder.set_access(AccessMode::LinkViewer, 1, [9u8; 16]));
        run_with(
            host,
            &df_task,
            &mut peer,
            RunOpts::new().with_watch(rx_f).with_shutdown(stop_f_rx),
        )
        .await
    });

    // Strict sink joins with NO identity and NO write approval.
    let (ds_task, addr) = (ds.clone(), host_addr.clone());
    let s_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        join_and_run_with_opts(
            board,
            addr,
            DiscoveryConfig::default(),
            &ds_task,
            &mut peer,
            RunOpts::sink().with_shutdown(stop_s_rx),
        )
        .await
    });

    wait_for(
        &[ds.join("events.wal"), ds.join("board.md")],
        "strict sink receives initial files on LinkViewer board",
    )
    .await;
    assert_eq!(wal_payloads(&ds.join("events.wal")), vec!["{\"n\":1}"]);
    assert_eq!(std::fs::read_to_string(ds.join("board.md")).unwrap(), "# link-viewer board\n");

    // Live writer update also reaches the unapproved strict sink.
    std::fs::write(df.join("live.json"), "{\"live\":true}").unwrap();
    tx_f.send(df.join("live.json")).unwrap();
    wait_for(
        &[ds.join("live.json")],
        "strict sink receives live updates on LinkViewer board",
    )
    .await;
    assert_eq!(std::fs::read_to_string(ds.join("live.json")).unwrap(), "{\"live\":true}");

    let _ = stop_s_tx.send(());
    let _ = stop_f_tx.send(());
    let s_res = tokio::time::timeout(Duration::from_secs(10), s_task)
        .await
        .expect("sink shutdown timed out")
        .expect("sink task panicked");
    let f_res = tokio::time::timeout(Duration::from_secs(10), f_task)
        .await
        .expect("founder shutdown timed out")
        .expect("founder task panicked");
    assert!(s_res.is_ok(), "sink shutdown returned error: {s_res:?}");
    assert!(f_res.is_ok(), "founder shutdown returned error: {f_res:?}");

    for d in [&df, &ds] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// Programmatic shutdown via `RunOpts::with_shutdown` cleanly persists the peer book,
/// marks `.riftpipe-sync.json` stopped, and returns `Ok(())`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_opts_programmatic_shutdown_returns_ok_and_persists_peer_book() {
    use riftpipe::sync::mesh::{join_and_run_with_opts, open_host, run_with, RunOpts};

    let dh = dir("shutdown-host");
    let ds = dir("shutdown-sink");
    let host_file = load_or_create_host(&dh, false).expect("create host file");
    let board = host_file.board;

    let session = open_host(&dh, host_file, DiscoveryConfig::default(), Duration::from_secs(5))
        .await
        .expect("open_host");
    let host_addr = wait_host_addr(&session.conn).await;

    let (stop_h_tx, stop_h_rx) = tokio::sync::oneshot::channel();
    let (stop_s_tx, stop_s_rx) = tokio::sync::oneshot::channel();

    let dh_task = dh.clone();
    let h_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        run_with(
            session.conn,
            &dh_task,
            &mut peer,
            RunOpts::new().with_shutdown(stop_h_rx),
        )
        .await
    });

    let ds_task = ds.clone();
    let s_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        join_and_run_with_opts(
            board,
            host_addr,
            DiscoveryConfig::default(),
            &ds_task,
            &mut peer,
            RunOpts::sink().with_shutdown(stop_s_rx),
        )
        .await
    });

    tokio::time::timeout(BUDGET, async {
        while !(read_sync_status(&dh).is_some_and(|s| s.peers >= 1)
            && read_sync_status(&ds).is_some_and(|s| s.peers >= 1))
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("host and sink never connected");

    stop_s_tx.send(()).expect("send sink shutdown");
    let s_res = tokio::time::timeout(Duration::from_secs(10), s_task)
        .await
        .expect("sink shutdown timed out")
        .expect("sink task panicked");
    assert!(s_res.is_ok(), "sink programmatic shutdown failed: {s_res:?}");
    assert!(
        read_sync_status(&ds).is_some_and(|s| s.state == "stopped"),
        "sink .riftpipe-sync.json should report stopped after programmatic shutdown"
    );
    assert!(
        !load_peer_book(&ds, board.topic()).ids().is_empty(),
        "sink peer book should be persisted on programmatic shutdown"
    );

    stop_h_tx.send(()).expect("send host shutdown");
    let h_res = tokio::time::timeout(Duration::from_secs(10), h_task)
        .await
        .expect("host shutdown timed out")
        .expect("host task panicked");
    assert!(h_res.is_ok(), "host programmatic shutdown failed: {h_res:?}");
    assert!(
        read_sync_status(&dh).is_some_and(|s| s.state == "stopped"),
        "host .riftpipe-sync.json should report stopped after programmatic shutdown"
    );

    for d in [&dh, &ds] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// R2 Layer 1: per-peer / per-path `Hello` sync confirmation advances only after a strict sink
/// receives WAL frames and `events/` JSONL updates, immediately flips `caught_up` to `false` on
/// new local appends while the sink is offline (keeping the confirmed watermark monotonic), and
/// advances again once the sink reconnects and catches up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn layer1_sync_confirmation_advances_only_after_sink_receives_frames() {
    use riftpipe::sync::mesh::{confirm_channel, join_and_run_with_opts, run_with, RunOpts};

    let dw = dir("r2-l1-writer");
    let ds = dir("r2-l1-sink");
    let secret = riftpipe_core::security::crypto::generate_secret();
    let board = BoardSecret::Legacy(secret);

    let host = MeshConn::join(board, None).await.expect("writer host join");
    let host_addr = wait_host_addr(&host).await;

    std::fs::create_dir_all(dw.join("metrics/node-a")).unwrap();
    std::fs::create_dir_all(dw.join("events")).unwrap();
    let wal_rel = "metrics/node-a/2026-12-19.wal";
    let ev_rel = "events/node-a.jsonl";
    std::fs::write(dw.join(wal_rel), "{\"seq\":0}\n{\"seq\":1}\n").unwrap();
    std::fs::write(dw.join(ev_rel), "{\"ts\":1,\"kind\":\"boot\"}\n").unwrap();

    let (tx_w, rx_w) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (confirm_tx, mut confirm_rx) = confirm_channel();
    let (stop_w_tx, stop_w_rx) = tokio::sync::oneshot::channel();

    let dw_task = dw.clone();
    let w_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        run_with(
            host,
            &dw_task,
            &mut peer,
            RunOpts::new()
                .with_watch(rx_w)
                .with_confirm(confirm_tx)
                .with_shutdown(stop_w_rx),
        )
        .await
    });

    // Wait for initial seed snapshot: no peer has connected, so nothing is confirmed yet.
    tokio::time::timeout(BUDGET, confirm_rx.wait_for(|s| !s.local_wal_writer.is_empty()))
        .await
        .expect("initial confirm snapshot timed out")
        .expect("confirm channel closed");
    {
        let snap = confirm_rx.borrow();
        assert_eq!(snap.max_local_wal_confirmed_seq(wal_rel), None);
        assert!(!snap.is_path_synced_to_any(wal_rel));
        assert!(!snap.is_path_synced_to_any(ev_rel));
        assert!(!snap.is_all_synced_to_any());
    }

    // Connect a strict sink and wait for Layer 1 confirmation of frames 0..=1 and events/.
    let (stop_s1_tx, stop_s1_rx) = tokio::sync::oneshot::channel();
    let (ds_task, addr1) = (ds.clone(), host_addr.clone());
    let s1_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        join_and_run_with_opts(
            board,
            addr1,
            DiscoveryConfig::default(),
            &ds_task,
            &mut peer,
            RunOpts::sink().with_shutdown(stop_s1_rx),
        )
        .await
    });

    tokio::time::timeout(
        BUDGET,
        confirm_rx.wait_for(|s| {
            s.is_local_wal_synced_to_any(wal_rel, 1)
                && s.is_path_synced_to_any(ev_rel)
                && s.is_all_synced_to_any()
        }),
    )
    .await
    .expect("Layer 1 confirmation never reached seq=1")
    .expect("confirm channel closed");
    assert_eq!(confirm_rx.borrow().max_local_wal_confirmed_seq(wal_rel), Some(1));
    assert_eq!(wal_payloads(&ds.join(wal_rel)), vec!["{\"seq\":0}", "{\"seq\":1}"]);

    // Shut the sink down cleanly (simulating sink going offline), then append seq=2 locally.
    let _ = stop_s1_tx.send(());
    tokio::time::timeout(Duration::from_secs(10), s1_task)
        .await
        .expect("sink1 shutdown timed out")
        .expect("sink1 panicked")
        .expect("sink1 error");

    append_wal_line(&dw.join(wal_rel), "{\"seq\":2}");
    tx_w.send(dw.join(wal_rel)).unwrap();

    // Writer's snapshot must immediately drop `is_path_synced_to_any` to false while keeping
    // the monotonic confirmed watermark at Some(1).
    tokio::time::timeout(
        BUDGET,
        confirm_rx.wait_for(|s| {
            !s.is_path_synced_to_any(wal_rel) && !s.is_all_synced_to_any()
        }),
    )
    .await
    .expect("confirm snapshot did not reflect new unconfirmed local frame")
    .expect("confirm channel closed");
    {
        let snap = confirm_rx.borrow();
        assert_eq!(snap.max_local_wal_confirmed_seq(wal_rel), Some(1));
        assert!(snap.is_local_wal_synced_to_any(wal_rel, 1));
        assert!(!snap.is_local_wal_synced_to_any(wal_rel, 2));
    }

    // Bring the strict sink back online in the same dir: Layer 1 must advance to seq=2.
    let (stop_s2_tx, stop_s2_rx) = tokio::sync::oneshot::channel();
    let (ds_task2, addr2) = (ds.clone(), host_addr.clone());
    let s2_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        join_and_run_with_opts(
            board,
            addr2,
            DiscoveryConfig::default(),
            &ds_task2,
            &mut peer,
            RunOpts::sink().with_shutdown(stop_s2_rx),
        )
        .await
    });

    tokio::time::timeout(
        BUDGET,
        confirm_rx.wait_for(|s| {
            s.is_local_wal_synced_to_any(wal_rel, 2) && s.is_all_synced_to_any()
        }),
    )
    .await
    .expect("Layer 1 confirmation never advanced to seq=2 after sink reconnect")
    .expect("confirm channel closed");
    assert_eq!(
        wal_payloads(&ds.join(wal_rel)),
        vec!["{\"seq\":0}", "{\"seq\":1}", "{\"seq\":2}"]
    );

    let _ = stop_s2_tx.send(());
    let _ = stop_w_tx.send(());
    let _ = tokio::time::timeout(Duration::from_secs(10), s2_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(10), w_task).await;

    for d in [&dw, &ds] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// R2 Layer 2 + R3 allow-list: a sink peer publishes a Kafka-style `ConsumerCheckpoint` under
/// `checkpoints/` only after downstream commit. The writer holds segments while uncommitted
/// (even if Layer 1 confirmed disk arrival), GCs only past the committed offset, and respects
/// replay/seek generation resets without mesh loops or disallowed sink leaks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn layer2_consumer_checkpoint_gates_writer_gc_across_offline_sink_and_replay() {
    use riftpipe::sync::mesh::{
        confirm_channel, join_and_run_with_opts, read_checkpoint, run_with, write_checkpoint,
        CommittedOffset, ConsumerCheckpoint, RunOpts,
    };

    let dw = dir("r2-l2-writer");
    let ds = dir("r2-l2-sink");
    let secret = riftpipe_core::security::crypto::generate_secret();
    let board = BoardSecret::Legacy(secret);

    let host = MeshConn::join(board, None).await.expect("writer host join");
    let host_addr = wait_host_addr(&host).await;

    let seg_old = "metrics/node-a/2026-12-18.wal";
    let seg_cur = "metrics/node-a/2026-12-19.wal";
    let ckpt_rel = "checkpoints/node-a.json";

    std::fs::create_dir_all(dw.join("metrics/node-a")).unwrap();
    std::fs::write(dw.join(seg_old), "{\"n\":0}\n{\"n\":1}\n{\"n\":2}\n").unwrap();
    std::fs::write(dw.join(seg_cur), "{\"n\":0}\n{\"n\":1}\n").unwrap();

    let (tx_w, rx_w) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (tx_s, rx_s) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (confirm_tx, mut confirm_rx) = confirm_channel();
    let (stop_w_tx, stop_w_rx) = tokio::sync::oneshot::channel();
    let (stop_s_tx, stop_s_rx) = tokio::sync::oneshot::channel();

    let dw_task = dw.clone();
    let w_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        run_with(
            host,
            &dw_task,
            &mut peer,
            RunOpts::new()
                .with_watch(rx_w)
                .with_confirm(confirm_tx)
                .with_shutdown(stop_w_rx),
        )
        .await
    });

    let (ds_task, addr) = (ds.clone(), host_addr.clone());
    let s_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        join_and_run_with_opts(
            board,
            addr,
            DiscoveryConfig::default(),
            &ds_task,
            &mut peer,
            RunOpts::sink_allowing(["checkpoints/"])
                .with_watch(rx_s)
                .with_shutdown(stop_s_rx),
        )
        .await
    });

    // Wait until Layer 1 confirms both segments reached the sink's disk.
    tokio::time::timeout(
        BUDGET,
        confirm_rx.wait_for(|s| {
            s.is_local_wal_synced_to_any(seg_old, 2) && s.is_local_wal_synced_to_any(seg_cur, 1)
        }),
    )
    .await
    .expect("Layer 1 did not confirm both WAL segments")
    .expect("confirm channel closed");

    // Layer 1 alone must NOT authorize GC before the consumer commits Layer 2.
    assert!(
        read_checkpoint(&dw, ckpt_rel).unwrap().is_none(),
        "no consumer checkpoint should exist before downstream commit"
    );

    // Sink commits ONLY the older segment (2026-12-18.wal up to seq=2) after downstream DB commit.
    let mut ckpt = ConsumerCheckpoint::new("hal-aggregator", 1_000);
    let old_bytes = std::fs::metadata(ds.join(seg_old)).unwrap().len();
    assert!(ckpt.advance(seg_old, CommittedOffset::wal_seq(2, 1_000).with_byte_offset(old_bytes), 1_000));
    let written = write_checkpoint(&ds, ckpt_rel, &ckpt).expect("write checkpoint");
    tx_s.send(written).unwrap();

    // Non-allow-listed local write on sink must still be suppressed.
    std::fs::write(ds.join("metrics/node-a/sink-junk.json"), "{}").unwrap();
    tx_s.send(ds.join("metrics/node-a/sink-junk.json")).unwrap();

    // Wait for the checkpoint to sync back to the writer.
    wait_for(&[dw.join(ckpt_rel)], "writer receives consumer checkpoint").await;
    let writer_ckpt = read_checkpoint(&dw, ckpt_rel)
        .expect("decode writer checkpoint")
        .expect("checkpoint present on writer");
    let snap = confirm_rx.borrow().clone();
    assert!(
        writer_ckpt.can_gc_segment(seg_old, Some(2), Some(old_bytes), snap.is_local_wal_synced_to_any(seg_old, 2)),
        "old segment confirmed by both Layer 1 and Layer 2 must be eligible for GC"
    );
    assert!(
        !writer_ckpt.can_gc_segment(seg_cur, Some(1), None, snap.is_local_wal_synced_to_any(seg_cur, 1)),
        "uncommitted current segment must NOT be eligible for GC even when Layer 1 is confirmed"
    );

    // Explicit replay/seek reset on the sink bumps generation and syncs cleanly to writer.
    ckpt.seek(seg_old, CommittedOffset::wal_seq(0, 2_000).with_byte_offset(0), 2_000);
    let written2 = write_checkpoint(&ds, ckpt_rel, &ckpt).expect("write seek checkpoint");
    tx_s.send(written2).unwrap();

    tokio::time::timeout(BUDGET, async {
        loop {
            if let Ok(Some(c)) = read_checkpoint(&dw, ckpt_rel) {
                if c.get(seg_old).is_some_and(|o| o.generation == 1) {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("writer never received seeked checkpoint generation=1");

    let replayed = read_checkpoint(&dw, ckpt_rel).unwrap().unwrap();
    assert!(
        !replayed.can_gc_segment(seg_old, Some(2), None, true),
        "seeked checkpoint must block GC past the seek target"
    );
    assert!(
        !dw.join("metrics/node-a/sink-junk.json").exists(),
        "non-allow-listed file on sink leaked to writer"
    );

    // Keep tx_w alive until shutdown.
    drop(tx_w);
    let _ = stop_s_tx.send(());
    let _ = stop_w_tx.send(());
    let _ = tokio::time::timeout(Duration::from_secs(10), s_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(10), w_task).await;

    for d in [&dw, &ds] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// R1 baseline: in default `ReadWrite` full-mesh mode, 3 peers (writer A, writer B, sink)
/// cross-replicate each other's WAL files so writer B receives `metrics/a/day.wal`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_peer_default_mesh_cross_replicates_between_writers() {
    use riftpipe::sync::mesh::{join_and_run_with_opts, run_with, RunOpts};

    let ds = dir("r1-default-sink");
    let da = dir("r1-default-writer-a");
    let db = dir("r1-default-writer-b");
    let secret = riftpipe_core::security::crypto::generate_secret();
    let board = BoardSecret::Legacy(secret);

    let host = MeshConn::join(board, None).await.expect("sink host join");
    let host_addr = wait_host_addr(&host).await;

    std::fs::create_dir_all(da.join("metrics/a")).unwrap();
    std::fs::write(da.join("metrics/a/day.wal"), "{\"from\":\"a\"}\n").unwrap();

    let (stop_s_tx, stop_s_rx) = tokio::sync::oneshot::channel();
    let (stop_a_tx, stop_a_rx) = tokio::sync::oneshot::channel();
    let (stop_b_tx, stop_b_rx) = tokio::sync::oneshot::channel();

    let ds_task = ds.clone();
    let s_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        run_with(host, &ds_task, &mut peer, RunOpts::sink().with_shutdown(stop_s_rx)).await
    });

    let (da_task, addr_a) = (da.clone(), host_addr.clone());
    let a_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        join_and_run_with_opts(
            board,
            addr_a,
            DiscoveryConfig::default(),
            &da_task,
            &mut peer,
            RunOpts::new().with_shutdown(stop_a_rx),
        )
        .await
    });

    let (db_task, addr_b) = (db.clone(), host_addr.clone());
    let b_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        join_and_run_with_opts(
            board,
            addr_b,
            DiscoveryConfig::default(),
            &db_task,
            &mut peer,
            RunOpts::new().with_shutdown(stop_b_rx),
        )
        .await
    });

    wait_for(
        &[ds.join("metrics/a/day.wal"), db.join("metrics/a/day.wal")],
        "default full-mesh cross-replicates writer A's WAL to both sink and writer B",
    )
    .await;
    assert_eq!(wal_payloads(&ds.join("metrics/a/day.wal")), vec!["{\"from\":\"a\"}"]);
    assert_eq!(wal_payloads(&db.join("metrics/a/day.wal")), vec!["{\"from\":\"a\"}"]);

    let _ = stop_a_tx.send(());
    let _ = stop_b_tx.send(());
    let _ = stop_s_tx.send(());
    let _ = tokio::time::timeout(Duration::from_secs(10), a_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(10), b_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(10), s_task).await;

    for d in [&ds, &da, &db] {
        std::fs::remove_dir_all(d).ok();
    }
}

/// R1 scoped hub-and-spoke: writer A (`scoped(["checkpoints/a.json"], ["metrics/a/"])`) and
/// writer B (`scoped(["checkpoints/b.json"], ["metrics/b/"])`) sync to a sink
/// (`sink_allowing(["checkpoints/"])`). Proves:
/// 1. Writer B's disk NEVER contains `metrics/a/*.wal` or `checkpoints/a.json` (and vice versa).
/// 2. Sink receives BOTH A's and B's WALs.
/// 3. Each writer receives ONLY its own checkpoint from the sink.
/// 4. Writer A and the sink still converge after A goes offline, appends new frames, and reconnects.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_peer_scoped_upstream_writers_isolate_wals_and_converge_with_sink() {
    use riftpipe::sync::mesh::{
        confirm_channel, join_and_run_with_opts, read_checkpoint, run_with, write_checkpoint,
        CommittedOffset, ConsumerCheckpoint, RunOpts,
    };

    let ds = dir("r1-scoped-sink");
    let da = dir("r1-scoped-writer-a");
    let db = dir("r1-scoped-writer-b");
    let secret = riftpipe_core::security::crypto::generate_secret();
    let board = BoardSecret::Legacy(secret);

    let host = MeshConn::join(board, None).await.expect("sink host join");
    let host_addr = wait_host_addr(&host).await;

    std::fs::create_dir_all(da.join("metrics/a")).unwrap();
    std::fs::create_dir_all(db.join("metrics/b")).unwrap();
    std::fs::write(da.join("metrics/a/day.wal"), "{\"from\":\"a\",\"seq\":0}\n").unwrap();
    std::fs::write(db.join("metrics/b/day.wal"), "{\"from\":\"b\",\"seq\":0}\n").unwrap();

    let (tx_s, rx_s) = tokio::sync::mpsc::unbounded_channel::<PathBuf>();
    let (stop_s_tx, stop_s_rx) = tokio::sync::oneshot::channel();
    let (stop_a1_tx, stop_a1_rx) = tokio::sync::oneshot::channel();
    let (stop_b_tx, stop_b_rx) = tokio::sync::oneshot::channel();

    let ds_task = ds.clone();
    let s_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        run_with(
            host,
            &ds_task,
            &mut peer,
            RunOpts::sink_allowing(["checkpoints/"])
                .with_watch(rx_s)
                .with_shutdown(stop_s_rx),
        )
        .await
    });

    let (da_task, addr_a) = (da.clone(), host_addr.clone());
    let a1_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        join_and_run_with_opts(
            board,
            addr_a,
            DiscoveryConfig::default(),
            &da_task,
            &mut peer,
            RunOpts::scoped(["checkpoints/a.json"], ["metrics/a/"]).with_shutdown(stop_a1_rx),
        )
        .await
    });

    let (db_task, addr_b) = (db.clone(), host_addr.clone());
    let b_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        join_and_run_with_opts(
            board,
            addr_b,
            DiscoveryConfig::default(),
            &db_task,
            &mut peer,
            RunOpts::scoped(["checkpoints/b.json"], ["metrics/b/"]).with_shutdown(stop_b_rx),
        )
        .await
    });

    // Sink must receive BOTH writers' WALs.
    wait_for(
        &[ds.join("metrics/a/day.wal"), ds.join("metrics/b/day.wal")],
        "sink receives both scoped writers' WALs",
    )
    .await;
    assert_eq!(wal_payloads(&ds.join("metrics/a/day.wal")), vec!["{\"from\":\"a\",\"seq\":0}"]);
    assert_eq!(wal_payloads(&ds.join("metrics/b/day.wal")), vec!["{\"from\":\"b\",\"seq\":0}"]);

    // Sink publishes separate checkpoints for A and B.
    let mut ckpt_a = ConsumerCheckpoint::new("sink", 1_000);
    ckpt_a.advance("metrics/a/day.wal", CommittedOffset::wal_seq(0, 1_000), 1_000);
    let mut ckpt_b = ConsumerCheckpoint::new("sink", 1_000);
    ckpt_b.advance("metrics/b/day.wal", CommittedOffset::wal_seq(0, 1_000), 1_000);
    tx_s.send(write_checkpoint(&ds, "checkpoints/a.json", &ckpt_a).unwrap()).unwrap();
    tx_s.send(write_checkpoint(&ds, "checkpoints/b.json", &ckpt_b).unwrap()).unwrap();

    wait_for(
        &[da.join("checkpoints/a.json"), db.join("checkpoints/b.json")],
        "each scoped writer receives its own checkpoint",
    )
    .await;
    assert!(read_checkpoint(&da, "checkpoints/a.json").unwrap().is_some());
    assert!(read_checkpoint(&db, "checkpoints/b.json").unwrap().is_some());

    // Give anti-entropy a window to settle and verify strict cross-writer isolation.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!db.join("metrics/a/day.wal").exists(), "writer B must NEVER hold writer A's WAL");
    assert!(!db.join("checkpoints/a.json").exists(), "writer B must NEVER hold writer A's checkpoint");
    assert!(!da.join("metrics/b/day.wal").exists(), "writer A must NEVER hold writer B's WAL");
    assert!(!da.join("checkpoints/b.json").exists(), "writer A must NEVER hold writer B's checkpoint");

    // Take writer A offline, append a new frame locally, then reconnect A to sink.
    let _ = stop_a1_tx.send(());
    tokio::time::timeout(Duration::from_secs(10), a1_task)
        .await
        .expect("writer A1 shutdown timed out")
        .expect("writer A1 panicked")
        .expect("writer A1 error");

    append_wal_line(&da.join("metrics/a/day.wal"), "{\"from\":\"a\",\"seq\":1}");

    let (confirm_a_tx, mut confirm_a_rx) = confirm_channel();
    let (stop_a2_tx, stop_a2_rx) = tokio::sync::oneshot::channel();
    let (da_task2, addr_a2) = (da.clone(), host_addr.clone());
    let a2_task = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        join_and_run_with_opts(
            board,
            addr_a2,
            DiscoveryConfig::default(),
            &da_task2,
            &mut peer,
            RunOpts::scoped(["checkpoints/a.json"], ["metrics/a/"])
                .with_confirm(confirm_a_tx)
                .with_shutdown(stop_a2_rx),
        )
        .await
    });

    tokio::time::timeout(
        BUDGET,
        confirm_a_rx.wait_for(|s| s.is_path_synced_to_any("metrics/a/day.wal")),
    )
    .await
    .expect("writer A did not converge with sink after offline reconnect")
    .expect("confirm channel closed");

    tokio::time::timeout(BUDGET, async {
        while wal_payloads(&ds.join("metrics/a/day.wal")).len() < 2 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("sink did not receive writer A's offline append");

    assert_eq!(
        wal_payloads(&ds.join("metrics/a/day.wal")),
        vec!["{\"from\":\"a\",\"seq\":0}", "{\"from\":\"a\",\"seq\":1}"]
    );
    assert!(
        !db.join("metrics/a/day.wal").exists(),
        "writer B must STILL never hold writer A's WAL after reconnect"
    );

    let _ = stop_a2_tx.send(());
    let _ = stop_b_tx.send(());
    let _ = stop_s_tx.send(());
    let _ = tokio::time::timeout(Duration::from_secs(10), a2_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(10), b_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(10), s_task).await;

    for d in [&ds, &da, &db] {
        std::fs::remove_dir_all(d).ok();
    }
}
