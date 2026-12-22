//! Hermetic end-to-end integration tests for [`RestrictedHost`], [`MeshNode`] multiplexing,
//! atomic single-use auto-approve invites, disk invite hot-reload, and single-file sync with
//! zero content-directory pollution.
//!
//! All tests run exclusively against an in-process loopback `iroh_relay::server::Server` and
//! [`LocalPkarrRelay`] — zero external network traffic.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use iroh::RelayUrl;
use iroh_relay::server::{RelayConfig, Server, ServerConfig};
use riftpipe::net::pkarr_relay::LocalPkarrRelay;
use riftpipe::net::rendezvous::DiscoveryConfig;
use riftpipe::net::transport::IrohNet;
use riftpipe::security::invite::{
    create_invite_with_opts, load_auth_session, now_ms, revoke_invite_on_disk, CreateInviteOpts,
    InviteJoinConfig, InviteJoiner,
};
use riftpipe::sync::layout::{ContentTarget, StateLayout};
use riftpipe::sync::mesh::{self, decode_ticket, load_or_create_device, RunOpts};
use riftpipe::sync::mesh_node::{MeshNode, MeshNodeConfig, TopicJoinOpts};
use riftpipe::sync::restricted_host::{RestrictedHost, RestrictedHostConfig};
use riftpipe::sync::tree::{watch_target, TreePeer};
use riftpipe_core::security::identity::{BoardBinding, DeviceKey, Role};
use riftpipe_core::security::invite::{ApprovalPolicy, InviteOutcome};
use tokio::sync::watch;
use tokio::task::JoinHandle;

fn clone_key(k: &DeviceKey) -> DeviceKey {
    DeviceKey::from_seed(&k.seed())
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "riftpipe-rhost-e2e-{label}-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

async fn local_relay() -> (Server, RelayUrl) {
    let mut config = ServerConfig::default();
    config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
    let server = Server::spawn(config).await.expect("spawn local iroh relay");
    let url = format!("http://{}", server.http_addr().expect("http addr"))
        .parse()
        .expect("relay url");
    (server, url)
}

fn hermetic_net(relay_url: &RelayUrl, pkarr_url: &str) -> (DiscoveryConfig, IrohNet) {
    let discovery = DiscoveryConfig {
        pkarr_relays: Some(vec![pkarr_url.to_string()]),
        ..Default::default()
    };
    let iroh_net = IrohNet {
        relay: Some(relay_url.clone()),
        pkarr: Some(pkarr_url.parse().expect("pkarr url")),
    };
    (discovery, iroh_net)
}

async fn bind_hermetic_node(discovery: &DiscoveryConfig, iroh_net: &IrohNet) -> MeshNode {
    MeshNode::bind(MeshNodeConfig {
        secret_key: None,
        discovery: discovery.clone(),
        iroh_net: Some(iroh_net.clone()),
        relay_only: false,
        allowed_relays: Vec::new(),
        online_timeout: Duration::from_secs(5),
    })
    .await
    .expect("bind hermetic MeshNode")
}

struct JoinerHandle {
    node: MeshNode,
    stop_tx: watch::Sender<bool>,
    task: JoinHandle<riftpipe::net::Result<()>>,
    _watcher: Option<notify::RecommendedWatcher>,
}

impl JoinerHandle {
    async fn shutdown(self) {
        let _ = self.stop_tx.send(true);
        let _ = self.task.await;
        self.node.shutdown().await;
    }
}

/// Join a restricted board using an approved board ticket on a dedicated hermetic `MeshNode`
/// with an external [`StateLayout`].
async fn spawn_restricted_joiner(
    ticket: &str,
    target: ContentTarget,
    state_dir: PathBuf,
    device_key: DeviceKey,
    discovery: &DiscoveryConfig,
    iroh_net: &IrohNet,
) -> JoinerHandle {
    let decoded = decode_ticket(ticket).expect("decode approved ticket");
    let target = target.validate_and_prepare().expect("prepare joiner target");
    let layout = StateLayout::external(target, state_dir);
    layout.ensure_state_dir().expect("ensure joiner state_dir");

    let node = bind_hermetic_node(discovery, iroh_net).await;
    let conn = node
        .join_topic(TopicJoinOpts {
            board: decoded.board,
            bootstrap: Some(decoded.addr),
            peers: Default::default(),
            discovery: None,
        })
        .await
        .expect("join board topic");

    let mut peer = TreePeer::new();
    peer.set_layout(layout.clone());
    peer.lock_mesh_tree(layout.content_root())
        .expect("lock joiner mesh tree");
    peer.set_board(BoardBinding::from_secret(&decoded.board));
    peer.set_identity(device_key, true);
    peer.lock_recovery_namespace(layout.content_root())
        .expect("lock joiner recovery namespace");
    let _ = peer.restore_auth(layout.state_dir());
    let _ = peer.recover_auth(layout.state_dir());

    let (watcher, rx) = watch_target(layout.target());
    let (stop_tx, stop_rx) = watch::channel(false);
    let content_root = layout.content_root().to_path_buf();
    let run_opts = RunOpts::new()
        .with_watch(rx)
        .with_poll(true)
        .with_state_dir(layout.state_dir().to_path_buf())
        .with_shutdown_watch(stop_rx);

    let task = tokio::spawn(async move {
        mesh::run_with(conn, &content_root, &mut peer, run_opts).await
    });

    JoinerHandle {
        node,
        stop_tx,
        task,
        _watcher: watcher,
    }
}

async fn wait_for_file_eq(path: &Path, expected: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            if text == expected {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {} to equal {:?} (current={:?})",
            path.display(),
            expected,
            std::fs::read_to_string(path).ok()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn dir_entry_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .expect("read_dir")
        .map(|e| e.expect("dir entry").file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multi_share_single_endpoint_multiplexing() {
    let root = temp_dir("multiplex");
    let dir1 = root.join("share1");
    let state1 = root.join("state1");
    let dir2 = root.join("share2");
    let state2 = root.join("state2");
    let dir3 = root.join("share3_folder");
    let file3 = dir3.join("doc.md");
    let state3 = root.join("state3");
    let joiner1_dir = root.join("joiner1_dir");
    let joiner1_state = root.join("joiner1_state");
    let joiner3_dir = root.join("joiner3_dir");
    let joiner3_state = root.join("joiner3_state");

    for d in [&dir1, &dir2, &dir3, &joiner1_dir, &joiner3_dir] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(dir1.join("alpha.txt"), "share-1-initial\n").unwrap();
    std::fs::write(dir2.join("beta.txt"), "share-2-secret\n").unwrap();
    std::fs::write(&file3, "share-3-file-initial\n").unwrap();
    std::fs::write(dir3.join("ignored.txt"), "do-not-share\n").unwrap();

    tokio::time::timeout(Duration::from_secs(60), async {
        let (relay, relay_url) = local_relay().await;
        let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn pkarr");
        let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());
        let node = bind_hermetic_node(&discovery, &iroh_net).await;
        let shared_id = node.endpoint_id();

        let mut cfg1 = RestrictedHostConfig::new(ContentTarget::Dir(dir1.clone()));
        cfg1.state_dir = Some(state1.clone());
        let host1 = RestrictedHost::start(node.clone(), cfg1).await.expect("start host1");

        let mut cfg2 = RestrictedHostConfig::new(ContentTarget::Dir(dir2.clone()));
        cfg2.state_dir = Some(state2.clone());
        let host2 = RestrictedHost::start(node.clone(), cfg2).await.expect("start host2");

        let mut cfg3 = RestrictedHostConfig::new(ContentTarget::File(file3.clone()));
        cfg3.state_dir = Some(state3.clone());
        let host3 = RestrictedHost::start(node.clone(), cfg3).await.expect("start host3");

        // All 3 RestrictedHosts and InviteHosts share the exact same EndpointId.
        assert_eq!(host1.endpoint_addr().id, shared_id);
        assert_eq!(host2.endpoint_addr().id, shared_id);
        assert_eq!(host3.endpoint_addr().id, shared_id);
        assert_eq!(host1.invite_host().endpoint_addr().id, shared_id);
        assert_eq!(host2.invite_host().endpoint_addr().id, shared_id);
        assert_eq!(host3.invite_host().endpoint_addr().id, shared_id);
        assert_ne!(host1.board_id(), host2.board_id());
        assert_ne!(host1.board_id(), host3.board_id());
        assert_ne!(host2.board_id(), host3.board_id());

        // Invite & join share 1 and share 3.
        let (inv1, _) = host1
            .create_single_use_invite(60_000, ApprovalPolicy::Auto)
            .expect("invite share1");
        let (inv3, _) = host3
            .create_single_use_invite(60_000, ApprovalPolicy::Auto)
            .expect("invite share3");

        let key1 = DeviceKey::generate();
        let key3 = DeviceKey::generate();

        let j1 = InviteJoiner::start(InviteJoinConfig {
            link: inv1.encode(),
            device_key: clone_key(&key1),
            name: "peer1".into(),
            discovery: discovery.clone(),
            iroh_net: Some(iroh_net.clone()),
        })
        .await
        .expect("start InviteJoiner 1");
        let j3 = InviteJoiner::start(InviteJoinConfig {
            link: inv3.encode(),
            device_key: clone_key(&key3),
            name: "peer3".into(),
            discovery: discovery.clone(),
            iroh_net: Some(iroh_net.clone()),
        })
        .await
        .expect("start InviteJoiner 3");

        let ticket1 = match j1.wait().await {
            InviteOutcome::Approved { link, .. } => link,
            other => panic!("share1 expected Approved, got {other:?}"),
        };
        let ticket3 = match j3.wait().await {
            InviteOutcome::Approved { link, .. } => link,
            other => panic!("share3 expected Approved, got {other:?}"),
        };

        let peer1 = spawn_restricted_joiner(
            &ticket1,
            ContentTarget::Dir(joiner1_dir.clone()),
            joiner1_state,
            key1,
            &discovery,
            &iroh_net,
        )
        .await;
        let peer3 = spawn_restricted_joiner(
            &ticket3,
            ContentTarget::Dir(joiner3_dir.clone()),
            joiner3_state,
            key3,
            &discovery,
            &iroh_net,
        )
        .await;

        wait_for_file_eq(&joiner1_dir.join("alpha.txt"), "share-1-initial\n", Duration::from_secs(15)).await;
        wait_for_file_eq(&joiner3_dir.join("doc.md"), "share-3-file-initial\n", Duration::from_secs(15)).await;

        // Strict share isolation: neither peer sees another share's files.
        assert!(!joiner1_dir.join("beta.txt").exists());
        assert!(!joiner1_dir.join("doc.md").exists());
        assert!(!joiner3_dir.join("alpha.txt").exists());
        assert!(!joiner3_dir.join("beta.txt").exists());
        assert!(!joiner3_dir.join("ignored.txt").exists());

        // Shutting down share 2 must NOT affect shares 1 & 3.
        host2.shutdown().await;

        std::fs::write(dir1.join("alpha.txt"), "share-1-after-host2-stop\n").unwrap();
        std::fs::write(&file3, "share-3-after-host2-stop\n").unwrap();

        wait_for_file_eq(
            &joiner1_dir.join("alpha.txt"),
            "share-1-after-host2-stop\n",
            Duration::from_secs(15),
        )
        .await;
        wait_for_file_eq(
            &joiner3_dir.join("doc.md"),
            "share-3-after-host2-stop\n",
            Duration::from_secs(15),
        )
        .await;

        peer1.shutdown().await;
        peer3.shutdown().await;
        host1.shutdown().await;
        host3.shutdown().await;
        node.shutdown().await;
        drop(pkarr);
        let _ = relay.shutdown().await;
    })
    .await
    .expect("multi_share_single_endpoint_multiplexing timed out");

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_single_use_auto_approve_race() {
    let root = temp_dir("race");
    let content_dir = root.join("content");
    let state_dir = root.join("state");
    let winner_dir = root.join("winner_dir");
    let winner_state = root.join("winner_state");
    std::fs::create_dir_all(&content_dir).unwrap();
    std::fs::create_dir_all(&winner_dir).unwrap();
    std::fs::write(content_dir.join("shared.txt"), "race-winner-content\n").unwrap();

    tokio::time::timeout(Duration::from_secs(60), async {
        let (relay, relay_url) = local_relay().await;
        let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn pkarr");
        let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());
        let node = bind_hermetic_node(&discovery, &iroh_net).await;

        let mut cfg = RestrictedHostConfig::new(ContentTarget::Dir(content_dir.clone()));
        cfg.state_dir = Some(state_dir.clone());
        let host = RestrictedHost::start(node.clone(), cfg).await.expect("start host");

        let (link, _) = host
            .create_single_use_invite(60_000, ApprovalPolicy::Auto)
            .expect("create single-use auto invite");
        let link_str = link.encode();

        let keys = [DeviceKey::generate(), DeviceKey::generate(), DeviceKey::generate()];
        let mut tasks = Vec::new();
        for (idx, k) in keys.iter().enumerate() {
            let link_c = link_str.clone();
            let key_c = clone_key(k);
            let disc_c = discovery.clone();
            let net_c = iroh_net.clone();
            tasks.push(tokio::spawn(async move {
                let joiner = InviteJoiner::start(InviteJoinConfig {
                    link: link_c,
                    device_key: key_c,
                    name: format!("racer-{idx}"),
                    discovery: disc_c,
                    iroh_net: Some(net_c),
                })
                .await
                .expect("start racer InviteJoiner");
                (idx, joiner.wait().await)
            }));
        }

        let mut winner: Option<(usize, String)> = None;
        let mut revoked_indices = Vec::new();
        for t in tasks {
            let (idx, outcome) = t.await.expect("racer task join");
            match outcome {
                InviteOutcome::Approved { link, .. } => {
                    assert!(winner.is_none(), "more than one racer was approved!");
                    winner = Some((idx, link));
                }
                InviteOutcome::Revoked => {
                    revoked_indices.push(idx);
                }
                other => panic!("racer {idx} got unexpected outcome: {other:?}"),
            }
        }

        let (winner_idx, winner_ticket) = winner.expect("exactly one racer must be approved");
        assert_eq!(revoked_indices.len(), 2, "the other 2 racers must receive Revoked");

        // Winner joins the restricted mesh and syncs the file.
        let winner_peer = spawn_restricted_joiner(
            &winner_ticket,
            ContentTarget::Dir(winner_dir.clone()),
            winner_state,
            clone_key(&keys[winner_idx]),
            &discovery,
            &iroh_net,
        )
        .await;
        wait_for_file_eq(
            &winner_dir.join("shared.txt"),
            "race-winner-content\n",
            Duration::from_secs(15),
        )
        .await;

        // Verify auth.state contains the winner and NOT the losers.
        let host_key = load_or_create_device(&state_dir).expect("host device key");
        let auth = load_auth_session(&state_dir, &host.board_secret(), &host_key)
            .expect("load auth.state");
        assert_eq!(auth.trust().role(&keys[winner_idx].id()), Some(Role::Member));
        for loser_idx in &revoked_indices {
            assert_eq!(
                auth.trust().role(&keys[*loser_idx].id()),
                None,
                "loser {loser_idx} must not be authorized in auth.state"
            );
        }

        winner_peer.shutdown().await;
        host.shutdown().await;

        // Restart RestrictedHost on the same state_dir: a 4th joiner must STILL receive Revoked.
        let mut cfg_restart = RestrictedHostConfig::new(ContentTarget::Dir(content_dir.clone()));
        cfg_restart.state_dir = Some(state_dir.clone());
        let host_restarted = RestrictedHost::start(node.clone(), cfg_restart)
            .await
            .expect("restart host");

        let fourth_joiner = InviteJoiner::start(InviteJoinConfig {
            link: link_str,
            device_key: DeviceKey::generate(),
            name: "racer-4".into(),
            discovery: discovery.clone(),
            iroh_net: Some(iroh_net.clone()),
        })
        .await
        .expect("start 4th InviteJoiner");
        assert!(
            matches!(fourth_joiner.wait().await, InviteOutcome::Revoked),
            "4th joiner after restart must still receive Revoked"
        );

        host_restarted.shutdown().await;
        node.shutdown().await;
        drop(pkarr);
        let _ = relay.shutdown().await;
    })
    .await
    .expect("concurrent_single_use_auto_approve_race timed out");

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_disk_invite_hot_reload_without_wake() {
    let root = temp_dir("hotreload");
    let content_dir = root.join("content");
    let state_dir = root.join("state");
    std::fs::create_dir_all(&content_dir).unwrap();

    tokio::time::timeout(Duration::from_secs(45), async {
        let (relay, relay_url) = local_relay().await;
        let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn pkarr");
        let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());
        let node = bind_hermetic_node(&discovery, &iroh_net).await;

        let mut cfg = RestrictedHostConfig::new(ContentTarget::Dir(content_dir.clone()));
        cfg.state_dir = Some(state_dir.clone());
        let host = RestrictedHost::start(node.clone(), cfg).await.expect("start host");

        // Give the notify watcher a brief moment to register on state_dir/invites.
        tokio::time::sleep(Duration::from_millis(150)).await;

        // Externally write a new invite record (simulating `riftpipe invite add --state-dir ...`)
        // WITHOUT calling host.invite_host().wake().
        let host_key = load_or_create_device(&state_dir).expect("load host device key");
        let auth = load_auth_session(&state_dir, &host.board_secret(), &host_key)
            .expect("load auth session");
        let (link, rec) = create_invite_with_opts(
            &state_dir,
            &host.board_secret(),
            &auth,
            &host_key,
            CreateInviteOpts {
                ttl_ms: 60_000,
                target: None,
                title: Some("cli-hot-reload"),
                by_name: Some("cli"),
                max_uses: None,
                approval: ApprovalPolicy::Auto,
                grant_role: riftpipe_core::security::identity::Role::Member,
                drop_prefix: None,
            },
            now_ms(),
        )
        .expect("external create_invite_with_opts");

        let t0 = Instant::now();
        let joiner1 = InviteJoiner::start(InviteJoinConfig {
            link: link.encode(),
            device_key: DeviceKey::generate(),
            name: "cli-peer-1".into(),
            discovery: discovery.clone(),
            iroh_net: Some(iroh_net.clone()),
        })
        .await
        .expect("start joiner1");
        match joiner1.wait().await {
            InviteOutcome::Approved { .. } => {}
            other => panic!("expected Approved via hot-reload, got {other:?}"),
        }
        let approve_elapsed = t0.elapsed();
        assert!(
            approve_elapsed < Duration::from_secs(2),
            "expected hot-reload approval in < 2s (without 5s poll), took {approve_elapsed:?}"
        );

        // Externally revoke on disk WITHOUT calling wake().
        let auth2 = load_auth_session(&state_dir, &host.board_secret(), &host_key)
            .expect("reload auth session");
        let revoked = revoke_invite_on_disk(
            &state_dir,
            &host.board_secret(),
            &auth2,
            &host_key,
            &rec.link.id(),
            now_ms(),
        )
        .expect("external revoke_invite_on_disk");
        assert!(revoked, "invite should be revoked on disk");

        // Wait briefly for the notify debounce (100ms) + reload, then measure joiner latency.
        let t1 = Instant::now();
        let joiner2 = InviteJoiner::start(InviteJoinConfig {
            link: link.encode(),
            device_key: DeviceKey::generate(),
            name: "cli-peer-2".into(),
            discovery: discovery.clone(),
            iroh_net: Some(iroh_net.clone()),
        })
        .await
        .expect("start joiner2");
        match joiner2.wait().await {
            InviteOutcome::Revoked => {}
            other => panic!("expected Revoked after external revoke, got {other:?}"),
        }
        let revoke_elapsed = t1.elapsed();
        assert!(
            revoke_elapsed < Duration::from_secs(2),
            "expected hot-reload revocation in < 2s (without 5s poll), took {revoke_elapsed:?}"
        );

        host.shutdown().await;
        node.shutdown().await;
        drop(pkarr);
        let _ = relay.shutdown().await;
    })
    .await
    .expect("cli_disk_invite_hot_reload_without_wake timed out");

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_file_sync_and_zero_content_pollution() {
    let root = temp_dir("singlefile");
    let user_folder = root.join("user_folder");
    let notes_path = user_folder.join("notes.md");
    let private_path = user_folder.join("private.md");
    let host_state = root.join("host_state");
    let peer_dir = root.join("peer_dir");
    let peer_state = root.join("peer_state");

    std::fs::create_dir_all(&user_folder).unwrap();
    std::fs::create_dir_all(&peer_dir).unwrap();
    std::fs::write(&notes_path, "# Notes\ninitial line\n").unwrap();
    std::fs::write(&private_path, "TOP SECRET DO NOT SYNC\n").unwrap();

    tokio::time::timeout(Duration::from_secs(60), async {
        let (relay, relay_url) = local_relay().await;
        let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn pkarr");
        let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());
        let node = bind_hermetic_node(&discovery, &iroh_net).await;

        let mut cfg = RestrictedHostConfig::new(ContentTarget::File(notes_path.clone()));
        cfg.state_dir = Some(host_state.clone());
        let host = RestrictedHost::start(node.clone(), cfg).await.expect("start single-file host");

        let (inv, _) = host
            .create_single_use_invite(60_000, ApprovalPolicy::Auto)
            .expect("create invite");
        let peer_key = DeviceKey::generate();
        let inv_joiner = InviteJoiner::start(InviteJoinConfig {
            link: inv.encode(),
            device_key: clone_key(&peer_key),
            name: "editor".into(),
            discovery: discovery.clone(),
            iroh_net: Some(iroh_net.clone()),
        })
        .await
        .expect("start InviteJoiner");
        let ticket = match inv_joiner.wait().await {
            InviteOutcome::Approved { link, .. } => link,
            other => panic!("expected Approved, got {other:?}"),
        };

        let peer = spawn_restricted_joiner(
            &ticket,
            ContentTarget::Dir(peer_dir.clone()),
            peer_state,
            peer_key,
            &discovery,
            &iroh_net,
        )
        .await;

        // Initial single-file sync reaches peer, while sibling `private.md` never crosses the wire.
        wait_for_file_eq(
            &peer_dir.join("notes.md"),
            "# Notes\ninitial line\n",
            Duration::from_secs(15),
        )
        .await;
        assert!(
            !peer_dir.join("private.md").exists(),
            "unshared sibling private.md must never cross the wire"
        );

        // Atomic temp+rename save on host propagates cleanly to peer.
        let tmp_save = user_folder.join(".notes.md.tmp");
        std::fs::write(&tmp_save, "# Notes\nhost atomic edit\n").unwrap();
        std::fs::rename(&tmp_save, &notes_path).unwrap();
        wait_for_file_eq(
            &peer_dir.join("notes.md"),
            "# Notes\nhost atomic edit\n",
            Duration::from_secs(15),
        )
        .await;

        // Peer edits notes.md AND writes a foreign file `foreign.md`; host must apply notes.md
        // and completely ignore `foreign.md`.
        std::fs::write(peer_dir.join("foreign.md"), "should be ignored by single-file host\n").unwrap();
        std::fs::write(peer_dir.join("notes.md"), "# Notes\npeer converged edit\n").unwrap();
        wait_for_file_eq(
            &notes_path,
            "# Notes\npeer converged edit\n",
            Duration::from_secs(15),
        )
        .await;

        // Give any stray remote frames a brief moment to settle, then verify zero pollution.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            dir_entry_names(&user_folder),
            vec!["notes.md".to_string(), "private.md".to_string()],
            "user_folder must contain strictly notes.md and private.md with zero riftpipe dotfiles or foreign files"
        );
        assert_eq!(
            std::fs::read_to_string(&private_path).unwrap(),
            "TOP SECRET DO NOT SYNC\n"
        );

        peer.shutdown().await;
        host.shutdown().await;
        node.shutdown().await;
        drop(pkarr);
        let _ = relay.shutdown().await;
    })
    .await
    .expect("single_file_sync_and_zero_content_pollution timed out");

    let _ = std::fs::remove_dir_all(&root);
}
