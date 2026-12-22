//! Hermetic end-to-end and adversarial integration tests for Share 3/7 directional
//! roles: `Role::Viewer` (`--mode ro`), `Role::Drop` (`--mode drop`), blind drop-box
//! cryptographic isolation (`DropBoxHost`), and server pod role enforcement.
//!
//! All tests run exclusively against an in-process loopback `iroh_relay::server::Server`
//! and [`LocalPkarrRelay`] with isolated temp `RIFTPIPE_CONFIG_DIR` / `RIFTPIPE_SECRETS_DIR`
//! — zero external network traffic.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use iroh::RelayUrl;
use iroh_gossip::{Event, GossipReceiver, GossipSender, TopicId};
use iroh_relay::server::{RelayConfig, Server, ServerConfig as RelayServerConfig};
use riftpipe::net::pkarr_relay::LocalPkarrRelay;
use riftpipe::net::rendezvous::DiscoveryConfig;
use riftpipe::net::transport::IrohNet;
use riftpipe::security::invite::{
    load_auth_session, CreateInviteOpts, InviteJoinConfig, InviteJoiner,
};
use riftpipe::sync::blob_transport::{probe_blob_request, BlobFetchAuth, BlobFetchError};
use riftpipe::sync::dropbox_host::{DropBoxHost, DropBoxHostConfig};
use riftpipe::sync::layout::{ContentTarget, StateLayout};
use riftpipe::sync::mesh::{self, decode_ticket, RunOpts};
use riftpipe::sync::mesh_node::{MeshNode, MeshNodeConfig, TopicJoinOpts};
use riftpipe::sync::progress::ConvergeOpts;
use riftpipe::sync::restricted_host::{RestrictedHost, RestrictedHostConfig};
use riftpipe::sync::share_control::{list_share_peers, revoke_share_peer};
use riftpipe::sync::share_session::{
    ShareHostOptions, ShareHostSession, ShareJoinOptions, ShareJoinSession,
};
use riftpipe::sync::tree::{watch_target, TreePeer};
use riftpipe::sync::ShareMode;
use riftpipe_core::file_types::record::Field;
use riftpipe_core::file_types::wal::Frame;
use riftpipe_core::security::auth_session::{AuthConfig, AuthSession};
use riftpipe_core::security::crypto::MeshCipher;
use riftpipe_core::security::identity::{BoardBinding, DeviceKey, Role};
use riftpipe_core::security::invite::{ApprovalPolicy, InviteLink, InviteOutcome};
use riftpipe_core::security::onboard::JoinRequest;
use riftpipe_core::sync::blob::{BlobDenyReason, DEFAULT_LARGE_FILE_THRESHOLD};
use riftpipe_core::sync::{encode_mesh_frames, MeshAssembler, MeshMsg, SyncMsg, Syncer, WirePathFilter};
use tokio::sync::{watch, Mutex, OwnedMutexGuard};
use tokio::task::JoinHandle;

/// Serialize tests in this binary that mutate `RIFTPIPE_CONFIG_DIR` / `RIFTPIPE_SECRETS_DIR`.
fn env_mutex() -> Arc<Mutex<()>> {
    static LOCK: OnceLock<Arc<Mutex<()>>> = OnceLock::new();
    LOCK.get_or_init(|| Arc::new(Mutex::new(()))).clone()
}

struct IsolatedEnv {
    _guard: OwnedMutexGuard<()>,
    root: PathBuf,
    prev_config: Option<OsString>,
    prev_secrets: Option<OsString>,
}

impl IsolatedEnv {
    async fn new(label: &str) -> Self {
        let guard = env_mutex().lock_owned().await;
        let root = std::env::temp_dir().join(format!(
            "riftpipe-dir-roles-{label}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let config_dir = root.join("config");
        let secrets_dir = root.join("secrets");
        std::fs::create_dir_all(&config_dir).expect("create isolated config dir");
        std::fs::create_dir_all(&secrets_dir).expect("create isolated secrets dir");

        let prev_config = std::env::var_os("RIFTPIPE_CONFIG_DIR");
        let prev_secrets = std::env::var_os("RIFTPIPE_SECRETS_DIR");
        // Safety: serialized by `env_mutex()` across all tests in this integration binary.
        unsafe {
            std::env::set_var("RIFTPIPE_CONFIG_DIR", &config_dir);
            std::env::set_var("RIFTPIPE_SECRETS_DIR", &secrets_dir);
        }

        Self {
            _guard: guard,
            root,
            prev_config,
            prev_secrets,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }
}

impl Drop for IsolatedEnv {
    fn drop(&mut self) {
        // Safety: serialized by `env_mutex()` while guard is still held.
        unsafe {
            match &self.prev_config {
                Some(v) => std::env::set_var("RIFTPIPE_CONFIG_DIR", v),
                None => std::env::remove_var("RIFTPIPE_CONFIG_DIR"),
            }
            match &self.prev_secrets {
                Some(v) => std::env::set_var("RIFTPIPE_SECRETS_DIR", v),
                None => std::env::remove_var("RIFTPIPE_SECRETS_DIR"),
            }
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn clone_key(k: &DeviceKey) -> DeviceKey {
    DeviceKey::from_seed(&k.seed())
}

fn deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| {
            let x = (i as u64)
                .wrapping_mul(31)
                .wrapping_add(seed as u64 * 131 + 17);
            ((x ^ (x >> 8)) & 0xff) as u8
        })
        .collect()
}

async fn local_relay() -> (Server, RelayUrl) {
    let mut config = RelayServerConfig::default();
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

async fn wait_for_file_bytes(path: &Path, expected: &[u8], timeout: Duration) {
    let expected_hash = *blake3::hash(expected).as_bytes();
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(got) = std::fs::read(path) {
            if got.len() == expected.len() && *blake3::hash(&got).as_bytes() == expected_hash {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {} ({} bytes); actual len={:?}",
            path.display(),
            expected.len(),
            std::fs::metadata(path).ok().map(|m| m.len())
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_file_str(path: &Path, expected: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(got) = std::fs::read_to_string(path) {
            if got == expected {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {} == {expected:?}; got {:?}",
            path.display(),
            std::fs::read_to_string(path).ok()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_drop_subdir(host_dir: &Path, timeout: Duration) -> PathBuf {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(rd) = std::fs::read_dir(host_dir) {
            for entry in rd.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("drop-") && entry.path().is_dir() {
                    return entry.path();
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for drop-<hex8> directory under {}",
            host_dir.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn broadcast_mesh_msg(sender: &GossipSender, cipher: &MeshCipher, msg: &MeshMsg) {
    for chunk in encode_mesh_frames(msg) {
        let ct = cipher.seal(&chunk);
        sender.broadcast(ct.into()).await.expect("gossip broadcast");
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Manually sign and epoch-seal a `SyncMsg` directly (bypassing client-side role guards).
fn rogue_seal_sync(key: &DeviceKey, auth: &AuthSession, msg: &SyncMsg) -> MeshMsg {
    let plain = postcard::to_allocvec(msg).expect("encode SyncMsg");
    let inner = MeshMsg::SignedSync(key.sign_write(plain));
    auth.epochs()
        .expect("peer has epochs")
        .seal(&inner, auth.trust())
        .expect("seal rogue frame under active epoch")
}

/// Connect a raw gossip peer to a Restricted board topic, announce `JoinRequest`,
/// and drive auth catch-up (`Trust` + `Epoch`) until `auth.epochs()` has an active epoch key.
async fn connect_raw_peer_and_catch_up_auth(
    node: &MeshNode,
    ticket: &str,
    device_key: &DeviceKey,
    name: &str,
    _scratch_dir: &Path,
    timeout: Duration,
) -> (AuthSession, GossipSender, GossipReceiver, MeshCipher) {
    let decoded = decode_ticket(ticket).expect("decode ticket");
    let binding = BoardBinding::from_secret(&decoded.board);
    let cipher = decoded.board.mesh_cipher();
    let topic = TopicId::from_bytes(decoded.board.topic());

    node.lookup().add_endpoint_addr(decoded.addr.clone());
    let (sender, mut receiver) = node
        .gossip()
        .subscribe(topic, vec![decoded.addr.id])
        .await
        .expect("subscribe raw gossip topic")
        .split();

    let mut auth = AuthSession::with_identity(clone_key(device_key), binding, AuthConfig::native());
    let req = JoinRequest::create(device_key, name);
    let mut assembler = MeshAssembler::new();
    let deadline = Instant::now() + timeout;
    let mut sent_req = false;

    loop {
        if auth.epochs().and_then(|e| e.latest_held()).is_some()
            && auth.trust().role(&device_key.id()).is_some()
        {
            return (auth, sender, receiver, cipher);
        }
        let now = Instant::now();
        assert!(
            now < deadline,
            "timed out waiting for raw peer {name:?} auth catch-up (role={:?}, epoch={:?})",
            auth.trust().role(&device_key.id()),
            auth.epochs().and_then(|e| e.latest_held())
        );

        let wait = (deadline - now).min(Duration::from_millis(250));
        match tokio::time::timeout(wait, receiver.next()).await {
            Ok(Some(Ok(Event::NeighborUp(_)))) => {
                broadcast_mesh_msg(&sender, &cipher, &MeshMsg::Request(req.clone())).await;
                sent_req = true;
            }
            Ok(Some(Ok(Event::Received(m)))) => {
                let Some(plain) = cipher.open(&m.content) else {
                    continue;
                };
                let Some(gm) = assembler.feed(&plain) else {
                    continue;
                };
                match gm {
                    MeshMsg::Trust(_) | MeshMsg::Epoch(_) | MeshMsg::Request(_) => {
                        let eff = auth.accept(gm, now_ms());
                        for (_, out) in eff.send {
                            broadcast_mesh_msg(&sender, &cipher, &out).await;
                        }
                    }
                    _ => {}
                }
            }
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(e))) => panic!("gossip recv error during auth catch-up: {e}"),
            Ok(None) => panic!("gossip stream ended during auth catch-up"),
            Err(_) => {
                if !sent_req {
                    broadcast_mesh_msg(&sender, &cipher, &MeshMsg::Request(req.clone())).await;
                }
            }
        }
    }
}

struct ManagedPeerHandle {
    node: MeshNode,
    stop_tx: watch::Sender<bool>,
    task: JoinHandle<(riftpipe::net::Result<()>, TreePeer)>,
    _watcher: Option<notify::RecommendedWatcher>,
}

impl ManagedPeerHandle {
    async fn shutdown_and_take_peer(self) -> TreePeer {
        let _ = self.stop_tx.send(true);
        let (res, peer) = self.task.await.expect("join peer task");
        let _ = res;
        self.node.shutdown().await;
        peer
    }
}

async fn spawn_restricted_member(
    ticket: &str,
    content_dir: PathBuf,
    state_dir: PathBuf,
    device_key: DeviceKey,
    discovery: &DiscoveryConfig,
    iroh_net: &IrohNet,
) -> ManagedPeerHandle {
    let decoded = decode_ticket(ticket).expect("decode ticket");
    let target = ContentTarget::Dir(content_dir)
        .validate_and_prepare()
        .expect("prepare dir target");
    let layout = StateLayout::external(target, state_dir);
    layout.ensure_state_dir().expect("ensure state_dir");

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
        .expect("lock mesh tree");
    peer.set_board(BoardBinding::from_secret(&decoded.board));
    peer.set_identity(device_key, true);
    peer.lock_recovery_namespace(layout.content_root())
        .expect("lock recovery namespace");
    let _ = peer.restore_auth(layout.content_root());
    let _ = peer.recover_auth(layout.content_root());

    let (watcher, rx) = watch_target(layout.target());
    let (stop_tx, stop_rx) = watch::channel(false);
    let content_root = layout.content_root().to_path_buf();
    let run_opts = RunOpts::new()
        .with_watch(rx)
        .with_poll(true)
        .with_state_dir(layout.state_dir().to_path_buf())
        .with_shutdown_watch(stop_rx);

    let task = tokio::spawn(async move {
        let res = mesh::run_with(conn, &content_root, &mut peer, run_opts).await;
        (res, peer)
    });

    ManagedPeerHandle {
        node,
        stop_tx,
        task,
        _watcher: watcher,
    }
}

// =============================================================================
// Test 1: Honest Viewer (`--mode ro`) syncs text and > 256 KiB large blob
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ro_honest_viewer_syncs_text_and_large_blob() {
    let env = IsolatedEnv::new("ro-honest-viewer").await;

    let host_dir = env.path("host");
    let host_state = env.path("host_state");
    let viewer_dir = env.path("viewer");
    let viewer_state = env.path("viewer_state");
    std::fs::create_dir_all(&host_dir).unwrap();
    std::fs::create_dir_all(&viewer_dir).unwrap();

    let readme_text = "# Read-Only Share\nExact text synced to Role::Viewer.\n";
    let big_len = (DEFAULT_LARGE_FILE_THRESHOLD as usize) + 44 * 1024; // 300 KiB
    assert!(big_len > DEFAULT_LARGE_FILE_THRESHOLD as usize);
    let big_bytes = deterministic_bytes(big_len, 0x3A);

    std::fs::write(host_dir.join("readme.md"), readme_text).unwrap();
    std::fs::write(host_dir.join("big.bin"), &big_bytes).unwrap();

    tokio::time::timeout(Duration::from_secs(90), async {
        let (relay, relay_url) = local_relay().await;
        let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn pkarr");
        let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());

        let mut host_opts = ShareHostOptions::new(ContentTarget::Dir(host_dir.clone()));
        host_opts.mode = ShareMode::Ro;
        host_opts.name = Some("ro-share".into());
        host_opts.state_dir = Some(host_state.clone());
        host_opts.discovery = discovery.clone();
        host_opts.iroh_net = Some(iroh_net.clone());
        host_opts.ttl_ms = 60_000;
        host_opts.max_uses = Some(1);
        host_opts.auto_approve = true;

        let host = ShareHostSession::start(host_opts)
            .await
            .expect("start ShareMode::Ro host");
        let invite_link = host.info().invite_link.clone();
        assert!(invite_link.starts_with("inv1."));

        let mut join_opts =
            ShareJoinOptions::new(Some(invite_link), ContentTarget::Dir(viewer_dir.clone()));
        join_opts.name = Some("honest-viewer".into());
        join_opts.state_dir = Some(viewer_state.clone());
        join_opts.discovery = discovery.clone();
        join_opts.iroh_net = Some(iroh_net.clone());

        let mut viewer = ShareJoinSession::join_and_sync(join_opts, |_| {})
            .await
            .expect("viewer join ShareMode::Ro");

        let converge = ConvergeOpts {
            min_peers: 1,
            quiet_window: Duration::from_millis(500),
            timeout: Some(Duration::from_secs(45)),
        };
        let snap = viewer
            .wait_converged(&converge)
            .await
            .expect("viewer should converge");
        assert!(snap.converged);

        wait_for_file_str(&viewer_dir.join("readme.md"), readme_text, Duration::from_secs(20)).await;
        wait_for_file_bytes(&viewer_dir.join("big.bin"), &big_bytes, Duration::from_secs(30)).await;

        assert_eq!(
            std::fs::read_to_string(viewer_dir.join("readme.md")).unwrap(),
            readme_text
        );
        assert_eq!(std::fs::read(viewer_dir.join("big.bin")).unwrap(), big_bytes);

        // Verify the viewer was actually granted Role::Viewer on the board.
        let host_board = host.restricted_host().expect("ro uses RestrictedHost").board_secret();
        let viewer_key = mesh::load_or_create_device(&viewer_state).expect("viewer device key");
        let viewer_auth = load_auth_session(&viewer_state, &host_board, &viewer_key)
            .expect("load viewer auth session");
        assert_eq!(viewer_auth.trust().role(&viewer_key.id()), Some(Role::Viewer));

        viewer.shutdown().await;
        host.shutdown().await;
        drop(pkarr);
        relay.shutdown().await.ok();
    })
    .await
    .expect("ro_honest_viewer_syncs_text_and_large_blob timed out");
}

// =============================================================================
// Test 2: Rogue Viewer writes rejected by BOTH Host and Editor
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ro_rogue_viewer_writes_rejected_by_host_and_other_peers() {
    let env = IsolatedEnv::new("ro-rogue-viewer").await;

    let host_dir = env.path("host");
    let host_state = env.path("host_state");
    let editor_dir = env.path("editor");
    let editor_state = env.path("editor_state");
    let rogue_scratch = env.path("rogue_scratch");
    for d in [&host_dir, &editor_dir, &rogue_scratch] {
        std::fs::create_dir_all(d).unwrap();
    }

    let orig_readme = "original readme\n";
    let orig_data = b"original-binary-v1".to_vec();
    let orig_wal = "host 0 [] init-event\n";
    let orig_row = "title = original\n";
    let deleted_path = "deleted.txt";

    std::fs::write(host_dir.join("readme.md"), orig_readme).unwrap();
    std::fs::write(host_dir.join("data.bin"), &orig_data).unwrap();
    std::fs::write(host_dir.join("log.wal"), orig_wal).unwrap();
    std::fs::write(host_dir.join("row.toml"), orig_row).unwrap();
    std::fs::write(host_dir.join(deleted_path), "ephemeral").unwrap();

    tokio::time::timeout(Duration::from_secs(90), async {
        let (relay, relay_url) = local_relay().await;
        let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn pkarr");
        let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());

        let host_node = bind_hermetic_node(&discovery, &iroh_net).await;
        let mut hcfg = RestrictedHostConfig::new(ContentTarget::Dir(host_dir.clone()));
        hcfg.state_dir = Some(host_state.clone());
        let host = RestrictedHost::start(host_node.clone(), hcfg)
            .await
            .expect("start RestrictedHost");

        // Invite & connect Editor (Role::Member).
        let (editor_inv, _) = host
            .create_invite_with_opts(CreateInviteOpts {
                ttl_ms: 60_000,
                target: None,
                title: Some("editor"),
                by_name: Some("host"),
                max_uses: Some(1),
                approval: ApprovalPolicy::Auto,
                grant_role: Role::Member,
                drop_prefix: None,
            })
            .expect("create editor invite");

        let editor_key = DeviceKey::generate();
        let editor_joiner = InviteJoiner::start(InviteJoinConfig {
            link: editor_inv.encode(),
            device_key: clone_key(&editor_key),
            name: "editor".into(),
            discovery: discovery.clone(),
            iroh_net: Some(iroh_net.clone()),
        })
        .await
        .expect("start editor invite joiner");
        let editor_ticket = match editor_joiner.wait().await {
            InviteOutcome::Approved { link, .. } => link,
            other => panic!("expected editor approval, got {other:?}"),
        };

        let editor = spawn_restricted_member(
            &editor_ticket,
            editor_dir.clone(),
            editor_state.clone(),
            clone_key(&editor_key),
            &discovery,
            &iroh_net,
        )
        .await;

        // Wait for Editor to converge on all initial files.
        wait_for_file_str(&editor_dir.join("readme.md"), orig_readme, Duration::from_secs(20)).await;
        wait_for_file_bytes(&editor_dir.join("data.bin"), &orig_data, Duration::from_secs(20)).await;
        let wal_deadline = Instant::now() + Duration::from_secs(20);
        let canonical_wal = loop {
            if let Ok(s) = std::fs::read_to_string(editor_dir.join("log.wal")) {
                if s.contains("init-event") {
                    break s;
                }
            }
            assert!(Instant::now() < wal_deadline, "timed out waiting for editor log.wal");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        wait_for_file_str(&editor_dir.join("row.toml"), orig_row, Duration::from_secs(20)).await;
        wait_for_file_str(&editor_dir.join(deleted_path), "ephemeral", Duration::from_secs(20)).await;

        // Host deletes `deleted.txt` so both Host and Editor hold a real tombstone for Restore testing.
        std::fs::remove_file(host_dir.join(deleted_path)).unwrap();
        let del_deadline = Instant::now() + Duration::from_secs(15);
        while editor_dir.join(deleted_path).exists() {
            assert!(
                Instant::now() < del_deadline,
                "timed out waiting for deleted.txt tombstone to propagate to editor"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Invite Rogue (Role::Viewer).
        let (rogue_inv, _) = host
            .create_invite_with_opts(CreateInviteOpts {
                ttl_ms: 60_000,
                target: None,
                title: Some("rogue-viewer"),
                by_name: Some("host"),
                max_uses: Some(1),
                approval: ApprovalPolicy::Auto,
                grant_role: Role::Viewer,
                drop_prefix: None,
            })
            .expect("create viewer invite");

        let rogue_key = DeviceKey::generate();
        let rogue_joiner = InviteJoiner::start(InviteJoinConfig {
            link: rogue_inv.encode(),
            device_key: clone_key(&rogue_key),
            name: "rogue".into(),
            discovery: discovery.clone(),
            iroh_net: Some(iroh_net.clone()),
        })
        .await
        .expect("start rogue viewer invite joiner");
        let rogue_ticket = match rogue_joiner.wait().await {
            InviteOutcome::Approved { link, .. } => link,
            other => panic!("expected viewer approval, got {other:?}"),
        };

        let rogue_node = bind_hermetic_node(&discovery, &iroh_net).await;
        let (rogue_peer, rogue_sender, _rogue_receiver, rogue_cipher) =
            connect_raw_peer_and_catch_up_auth(
                &rogue_node,
                &rogue_ticket,
                &rogue_key,
                "rogue",
                &rogue_scratch,
                Duration::from_secs(20),
            )
            .await;
        assert_eq!(rogue_peer.trust().role(&rogue_key.id()), Some(Role::Viewer));

        // Craft realistic, wire-valid rogue mutations of every SyncMsg write kind.
        let mut fake_syncer = Syncer::new("rogue-viewer");
        let rogue_text = fake_syncer
            .local_text("readme.md", "PWNED BY ROGUE VIEWER\n")
            .expect("local_text");
        let rogue_lww_create = SyncMsg::Lww {
            path: "pwned.bin".into(),
            version: 1000,
            bytes: b"pwned-bytes".to_vec(),
        };
        let rogue_lww_overwrite = SyncMsg::Lww {
            path: "data.bin".into(),
            version: u64::MAX,
            bytes: b"corrupted-by-viewer".to_vec(),
        };
        let rogue_delete = SyncMsg::Delete {
            path: "readme.md".into(),
            ids: vec![42],
            seen: vec![*blake3::hash(orig_readme.as_bytes()).as_bytes()],
            origin: None,
            vv: vec![],
            version: u64::MAX,
        };
        let rogue_restore = SyncMsg::Restore {
            path: deleted_path.into(),
            ids: vec![1, 2, 3],
        };
        let rogue_restore_body = SyncMsg::Lww {
            path: deleted_path.into(),
            version: u64::MAX,
            bytes: b"resurrected-by-viewer".to_vec(),
        };
        let rogue_wal = SyncMsg::WalFrames {
            path: "log.wal".into(),
            frames: vec![Frame {
                writer: "rogue".into(),
                seq: 0,
                deps: vec![],
                payload: b"rogue-wal-entry".to_vec(),
            }],
        };
        let rogue_record = SyncMsg::Record {
            path: "row.toml".into(),
            fields: vec![(
                "title".into(),
                Field {
                    value: Some("hacked".into()),
                    version: u64::MAX,
                },
            )],
        };

        for msg in [
            rogue_text,
            rogue_lww_create,
            rogue_lww_overwrite,
            rogue_delete,
            rogue_restore,
            rogue_restore_body,
            rogue_wal,
            rogue_record,
        ] {
            let sealed = rogue_seal_sync(&rogue_key, &rogue_peer, &msg);
            broadcast_mesh_msg(&rogue_sender, &rogue_cipher, &sealed).await;
        }

        // Send a legitimate edit from Editor and wait for Host to receive it so we know
        // the mesh has processed frames well past Rogue's burst.
        std::fs::write(editor_dir.join("editor_sentinel.txt"), "legit-editor-ok\n").unwrap();
        wait_for_file_str(
            &host_dir.join("editor_sentinel.txt"),
            "legit-editor-ok\n",
            Duration::from_secs(20),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(400)).await;

        // Assert BOTH Host and Editor on-disk state are 100% untouched by Rogue.
        for (label, dir) in [("host", &host_dir), ("editor", &editor_dir)] {
            assert_eq!(
                std::fs::read_to_string(dir.join("readme.md")).unwrap(),
                orig_readme,
                "{label}: readme.md must be unmodified"
            );
            assert_eq!(
                std::fs::read(dir.join("data.bin")).unwrap(),
                orig_data,
                "{label}: data.bin must be unmodified"
            );
            assert_eq!(
                std::fs::read_to_string(dir.join("log.wal")).unwrap(),
                canonical_wal,
                "{label}: log.wal must be unmodified"
            );
            assert_eq!(
                std::fs::read_to_string(dir.join("row.toml")).unwrap(),
                orig_row,
                "{label}: row.toml must be unmodified"
            );
            assert!(
                !dir.join("pwned.bin").exists(),
                "{label}: pwned.bin must not exist"
            );
            assert!(
                !dir.join(deleted_path).exists(),
                "{label}: deleted.txt must stay deleted"
            );
        }

        // Also inspect Editor's live `TreePeer` durable state directly.
        let editor_peer = editor.shutdown_and_take_peer().await;
        #[cfg(feature = "server")]
        {
            let snap = editor_peer.export_bundle_state();
            let snap_files: BTreeMap<&str, &[u8]> = snap
                .files
                .iter()
                .map(|(p, b)| (p.as_str(), b.as_slice()))
                .collect();
            assert!(!snap_files.contains_key("pwned.bin"));
            assert!(!snap_files.contains_key(deleted_path));
            assert_eq!(snap_files.get("data.bin").copied(), Some(orig_data.as_slice()));
            assert!(
                snap.durable_paths.iter().any(|d| d.path == "readme.md"
                    && matches!(d.kind, riftpipe_core::sync::DurableKind::Text { .. })),
                "editor durable_paths must retain readme.md as Text"
            );
        }
        let _ = editor_peer;

        rogue_node.shutdown().await;
        host.shutdown().await;
        host_node.shutdown().await;
        drop(pkarr);
        relay.shutdown().await.ok();
    })
    .await
    .expect("ro_rogue_viewer_writes_rejected_by_host_and_other_peers timed out");
}

// =============================================================================
// Test 3: Honest Dropper (`--mode drop`) creates text, LWW, > 256 KiB blob, WAL
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drop_honest_dropper_creates_and_appends_files() {
    let env = IsolatedEnv::new("drop-honest").await;

    let host_dir = env.path("host");
    let host_state = env.path("host_state");
    let dropper_dir = env.path("dropper");
    let dropper_state = env.path("dropper_state");
    std::fs::create_dir_all(&host_dir).unwrap();
    std::fs::create_dir_all(&dropper_dir).unwrap();

    let host_secret = "HOST-PRIVATE-SECRET-DO-NOT-TOUCH\n";
    std::fs::write(host_dir.join("host-secret.txt"), host_secret).unwrap();

    let note_content = "hello from honest dropper\n";
    let payload_bytes = deterministic_bytes(4096, 0x51);
    let big_len = (DEFAULT_LARGE_FILE_THRESHOLD as usize) + 44 * 1024; // 300 KiB
    let big_bytes = deterministic_bytes(big_len, 0x7E);
    let wal_line1 = "dropper 0 [] event-one\n";
    let wal_both = "dropper 0 [] event-one\ndropper 1 [dropper:0] event-two\n";

    tokio::time::timeout(Duration::from_secs(90), async {
        let (relay, relay_url) = local_relay().await;
        let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn pkarr");
        let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());

        let mut host_opts = ShareHostOptions::new(ContentTarget::Dir(host_dir.clone()));
        host_opts.mode = ShareMode::Drop;
        host_opts.name = Some("drop-box".into());
        host_opts.state_dir = Some(host_state.clone());
        host_opts.discovery = discovery.clone();
        host_opts.iroh_net = Some(iroh_net.clone());
        host_opts.ttl_ms = 60_000;
        host_opts.max_uses = Some(1);
        host_opts.auto_approve = true;

        let host = ShareHostSession::start(host_opts)
            .await
            .expect("start ShareMode::Drop host");
        let invite_link = host.info().invite_link.clone();

        let mut join_opts =
            ShareJoinOptions::new(Some(invite_link), ContentTarget::Dir(dropper_dir.clone()));
        join_opts.name = Some("honest-dropper".into());
        join_opts.state_dir = Some(dropper_state.clone());
        join_opts.discovery = discovery.clone();
        join_opts.iroh_net = Some(iroh_net.clone());

        let dropper = ShareJoinSession::join_and_sync(join_opts, |_| {})
            .await
            .expect("dropper join ShareMode::Drop");

        // Write note.txt, payload.bin (small LWW), big.bin (> 256 KiB blob), and events.wal.
        std::fs::write(dropper_dir.join("note.txt"), note_content).unwrap();
        std::fs::write(dropper_dir.join("payload.bin"), &payload_bytes).unwrap();
        std::fs::write(dropper_dir.join("big.bin"), &big_bytes).unwrap();
        std::fs::write(dropper_dir.join("events.wal"), wal_line1).unwrap();

        let drop_subdir = wait_for_drop_subdir(&host_dir, Duration::from_secs(30)).await;
        wait_for_file_str(&drop_subdir.join("note.txt"), note_content, Duration::from_secs(20))
            .await;
        wait_for_file_bytes(
            &drop_subdir.join("payload.bin"),
            &payload_bytes,
            Duration::from_secs(20),
        )
        .await;
        wait_for_file_bytes(&drop_subdir.join("big.bin"), &big_bytes, Duration::from_secs(30))
            .await;
        let wal_deadline1 = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(s) = std::fs::read_to_string(drop_subdir.join("events.wal")) {
                if s.contains("event-one") {
                    break;
                }
            }
            assert!(Instant::now() < wal_deadline1, "timed out waiting for host events.wal line 1");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Append a second WAL frame to events.wal and verify it propagates.
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(dropper_dir.join("events.wal"))
                .unwrap();
            f.write_all(b"dropper 1 [] event-two\n").unwrap();
        }
        let wal_deadline2 = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(s) = std::fs::read_to_string(drop_subdir.join("events.wal")) {
                if s.contains("event-one") && s.contains("event-two") {
                    break;
                }
            }
            assert!(Instant::now() < wal_deadline2, "timed out waiting for host events.wal line 2");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let _ = wal_both;

        // Verify host-secret.txt is completely untouched on Host and never leaked to Dropper.
        assert_eq!(
            std::fs::read_to_string(host_dir.join("host-secret.txt")).unwrap(),
            host_secret
        );
        assert!(
            !dropper_dir.join("host-secret.txt").exists(),
            "host-secret.txt must never appear in dropper directory"
        );

        dropper.shutdown().await;
        host.shutdown().await;
        drop(pkarr);
        relay.shutdown().await.ok();
    })
    .await
    .expect("drop_honest_dropper_creates_and_appends_files timed out");
}

// =============================================================================
// Test 4: Rogue Dropper overwrite, delete, prefix-escape, read probes, BLOB_ALPN
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drop_rogue_dropper_overwrite_delete_and_prefix_escape_rejected() {
    let env = IsolatedEnv::new("drop-rogue").await;

    let host_dir = env.path("host");
    let host_state = env.path("host_state");
    let rogue_scratch = env.path("rogue_scratch");
    std::fs::create_dir_all(&host_dir).unwrap();
    std::fs::create_dir_all(&rogue_scratch).unwrap();

    let host_secret = "HOST-SECRET-UNTOUCHABLE\n";
    std::fs::write(host_dir.join("host-secret.txt"), host_secret).unwrap();
    let known_blob_hash = *blake3::hash(b"known-host-blob-content").as_bytes();

    tokio::time::timeout(Duration::from_secs(90), async {
        let (relay, relay_url) = local_relay().await;
        let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn pkarr");
        let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());

        let host_node = bind_hermetic_node(&discovery, &iroh_net).await;
        let mut dcfg = DropBoxHostConfig::new(host_dir.clone());
        dcfg.state_dir = Some(host_state.clone());
        let mut dropbox = DropBoxHost::start(host_node.clone(), dcfg)
            .await
            .expect("start DropBoxHost");

        let (inv_link, _) = dropbox
            .create_drop_invite(CreateInviteOpts {
                ttl_ms: 60_000,
                target: None,
                title: Some("rogue-drop"),
                by_name: Some("host"),
                max_uses: Some(1),
                approval: ApprovalPolicy::Auto,
                grant_role: Role::Drop,
                drop_prefix: None,
            })
            .await
            .expect("create drop invite");

        let rogue_key = DeviceKey::generate();
        let rogue_joiner = InviteJoiner::start(InviteJoinConfig {
            link: inv_link.encode(),
            device_key: clone_key(&rogue_key),
            name: "rogue-dropper".into(),
            discovery: discovery.clone(),
            iroh_net: Some(iroh_net.clone()),
        })
        .await
        .expect("start rogue drop joiner");
        let rogue_ticket = match rogue_joiner.wait().await {
            InviteOutcome::Approved { link, .. } => link,
            other => panic!("expected drop approval, got {other:?}"),
        };
        let decoded = decode_ticket(&rogue_ticket).expect("decode drop ticket");

        let rogue_node = bind_hermetic_node(&discovery, &iroh_net).await;
        let (rogue_peer, rogue_sender, mut rogue_receiver, rogue_cipher) =
            connect_raw_peer_and_catch_up_auth(
                &rogue_node,
                &rogue_ticket,
                &rogue_key,
                "rogue-dropper",
                &rogue_scratch,
                Duration::from_secs(20),
            )
            .await;
        assert_eq!(rogue_peer.trust().role(&rogue_key.id()), Some(Role::Drop));
        let prefix = rogue_peer
            .my_drop_prefix()
            .expect("dropper must have assigned drop prefix")
            .to_string();
        assert!(prefix.starts_with("drop-") && prefix.ends_with('/'), "unexpected prefix {prefix}");
        let file_rel = format!("{prefix}file.bin");
        let log_rel = format!("{prefix}log.txt");
        let sentinel_rel = format!("{prefix}sentinel.bin");

        // 1. Valid initial create Lww -> accepted.
        let valid_lww = SyncMsg::Lww {
            path: file_rel.clone(),
            version: 1000,
            bytes: b"v1".to_vec(),
        };
        broadcast_mesh_msg(
            &rogue_sender,
            &rogue_cipher,
            &rogue_seal_sync(&rogue_key, &rogue_peer, &valid_lww),
        )
        .await;
        wait_for_file_bytes(&host_dir.join(&file_rel), b"v1", Duration::from_secs(20)).await;

        // 2. Rogue overwrite Lww -> rejected.
        let rogue_overwrite = SyncMsg::Lww {
            path: file_rel.clone(),
            version: 999_999,
            bytes: b"evil".to_vec(),
        };
        broadcast_mesh_msg(
            &rogue_sender,
            &rogue_cipher,
            &rogue_seal_sync(&rogue_key, &rogue_peer, &rogue_overwrite),
        )
        .await;

        // 3. Valid create TextDelta + valid append TextDelta -> accepted; rogue delete/replace -> rejected.
        let mut text_syncer = Syncer::new("rogue-dropper");
        let td1 = text_syncer.local_text(&log_rel, "line1\n").expect("td1");
        broadcast_mesh_msg(
            &rogue_sender,
            &rogue_cipher,
            &rogue_seal_sync(&rogue_key, &rogue_peer, &td1),
        )
        .await;
        wait_for_file_str(&host_dir.join(&log_rel), "line1\n", Duration::from_secs(20)).await;

        let td2 = text_syncer.local_text(&log_rel, "line1\nline2\n").expect("td2");
        broadcast_mesh_msg(
            &rogue_sender,
            &rogue_cipher,
            &rogue_seal_sync(&rogue_key, &rogue_peer, &td2),
        )
        .await;
        wait_for_file_str(&host_dir.join(&log_rel), "line1\nline2\n", Duration::from_secs(20)).await;

        let td_rogue_wipe = text_syncer.local_text(&log_rel, "wiped").expect("td_rogue_wipe");
        broadcast_mesh_msg(
            &rogue_sender,
            &rogue_cipher,
            &rogue_seal_sync(&rogue_key, &rogue_peer, &td_rogue_wipe),
        )
        .await;

        // 4. Rogue Delete, Restore, StratDelete on file.bin -> all rejected.
        let file_hash = *blake3::hash(b"v1").as_bytes();
        for bad in [
            SyncMsg::Delete {
                path: file_rel.clone(),
                ids: vec![7],
                seen: vec![file_hash],
                origin: None,
                vv: vec![],
                version: u64::MAX,
            },
            SyncMsg::Restore {
                path: file_rel.clone(),
                ids: vec![7],
            },
            SyncMsg::StratDelete {
                path: file_rel.clone(),
                ids: vec![7],
                seen: vec![file_hash],
            },
        ] {
            broadcast_mesh_msg(
                &rogue_sender,
                &rogue_cipher,
                &rogue_seal_sync(&rogue_key, &rogue_peer, &bad),
            )
            .await;
        }

        // 5. Rogue out-of-prefix / traversal Lww -> all rejected.
        let trav1 = format!("{prefix}../host-secret.txt");
        let trav2 = format!("{prefix}sub/../../escape.txt");
        for bad_path in [
            "host-secret.txt",
            "drop-deadbeef/x.bin",
            trav1.as_str(),
            "/etc/passwd",
            trav2.as_str(),
        ] {
            let msg = SyncMsg::Lww {
                path: bad_path.into(),
                version: u64::MAX,
                bytes: b"escaped".to_vec(),
            };
            broadcast_mesh_msg(
                &rogue_sender,
                &rogue_cipher,
                &rogue_seal_sync(&rogue_key, &rogue_peer, &msg),
            )
            .await;
        }

        // 6. Rogue read probes -> zero content replies sent by Host.
        // Drain any stale auth/presence messages first.
        while tokio::time::timeout(Duration::from_millis(100), rogue_receiver.next())
            .await
            .is_ok()
        {}

        for probe in [
            SyncMsg::Hello {
                versions: vec![],
                lww_versions: vec![],
            },
            SyncMsg::ScopedHello {
                inbound: WirePathFilter::All,
                versions: vec![],
                lww_versions: vec![],
            },
            SyncMsg::Resync {
                path: "host-secret.txt".into(),
            },
            SyncMsg::ResyncRequest,
            SyncMsg::StateDigest { digest: [0xAB; 32] },
            SyncMsg::StratAdvert {
                path: format!("{prefix}img.png"),
                sv: vec![],
                reply: true,
            },
        ] {
            broadcast_mesh_msg(
                &rogue_sender,
                &rogue_cipher,
                &rogue_seal_sync(&rogue_key, &rogue_peer, &probe),
            )
            .await;
        }

        // Send a final valid sentinel file under the drop prefix and wait for it to land,
        // confirming Host processed all prior frames while observing any sealed replies.
        let sentinel = SyncMsg::Lww {
            path: sentinel_rel.clone(),
            version: 1001,
            bytes: b"sentinel-ok".to_vec(),
        };
        broadcast_mesh_msg(
            &rogue_sender,
            &rogue_cipher,
            &rogue_seal_sync(&rogue_key, &rogue_peer, &sentinel),
        )
        .await;

        let mut assembler = MeshAssembler::new();
        let mut sealed_content_replies = 0usize;
        let sentinel_path = host_dir.join(&sentinel_rel);
        let wait_deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if std::fs::read(&sentinel_path).ok().as_deref() == Some(b"sentinel-ok") {
                break;
            }
            assert!(
                Instant::now() < wait_deadline,
                "timed out waiting for drop sentinel.bin"
            );
            if let Ok(Some(Ok(Event::Received(m)))) =
                tokio::time::timeout(Duration::from_millis(50), rogue_receiver.next()).await
            {
                if let Some(plain) = rogue_cipher.open(&m.content) {
                    if let Some(MeshMsg::Sealed(_)) = assembler.feed(&plain) {
                        sealed_content_replies += 1;
                    }
                }
            }
        }
        // Check a brief extra window for any late sealed replies.
        let quiet_until = Instant::now() + Duration::from_millis(400);
        while Instant::now() < quiet_until {
            if let Ok(Some(Ok(Event::Received(m)))) =
                tokio::time::timeout(Duration::from_millis(50), rogue_receiver.next()).await
            {
                if let Some(plain) = rogue_cipher.open(&m.content) {
                    if let Some(MeshMsg::Sealed(_)) = assembler.feed(&plain) {
                        sealed_content_replies += 1;
                    }
                }
            }
        }
        assert_eq!(
            sealed_content_replies, 0,
            "Host must send zero sealed content replies to Role::Drop read probes"
        );

        // Verify disk state: valid writes intact, all rogue writes rejected.
        assert_eq!(std::fs::read(host_dir.join(&file_rel)).unwrap(), b"v1");
        assert_eq!(std::fs::read_to_string(host_dir.join(&log_rel)).unwrap(), "line1\nline2\n");
        assert_eq!(
            std::fs::read_to_string(host_dir.join("host-secret.txt")).unwrap(),
            host_secret
        );
        assert!(!host_dir.join("drop-deadbeef").exists());
        assert!(!host_dir.join("escape.txt").exists());

        // 7. Rogue BLOB_ALPN download request from Dropper to Host -> Denied(Unauthorized).
        let (active_gen, active_id) = rogue_peer.epochs().unwrap().latest_held().unwrap();
        let active_key = *rogue_peer.epochs().unwrap().epoch_key(active_id).unwrap();
        let drop_blob_auth = BlobFetchAuth {
            board_secret: decoded.board,
            board_binding: BoardBinding::from_secret(&decoded.board),
            cipher: decoded.board.mesh_cipher(),
            is_restricted: true,
            device_key: Some(clone_key(&rogue_key)),
            active_epoch_gen: Some(active_gen),
            active_epoch_key: Some(active_key),
        };
        let blob_res = probe_blob_request(
            rogue_node.endpoint(),
            decoded.addr.id,
            &drop_blob_auth,
            known_blob_hash,
            vec![0],
        )
        .await;
        assert!(
            matches!(blob_res, Err(BlobFetchError::Denied(BlobDenyReason::Unauthorized))),
            "expected Dropper BLOB_ALPN fetch to be Denied(Unauthorized), got {blob_res:?}"
        );

        rogue_node.shutdown().await;
        dropbox.shutdown().await;
        host_node.shutdown().await;
        drop(pkarr);
        relay.shutdown().await.ok();
    })
    .await
    .expect("drop_rogue_dropper_overwrite_delete_and_prefix_escape_rejected timed out");
}

// =============================================================================
// Test 5: Blind drop-box cryptographic isolation (Host <-> Dropper A <-> Dropper B)
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drop_blind_box_cryptographic_isolation() {
    let env = IsolatedEnv::new("drop-isolation").await;

    let host_dir = env.path("host");
    let host_state = env.path("host_state");
    let dropper_a_dir = env.path("dropper_a");
    let dropper_a_state = env.path("dropper_a_state");
    let dropper_b_dir = env.path("dropper_b");
    let dropper_b_state = env.path("dropper_b_state");
    for d in [&host_dir, &dropper_a_dir, &dropper_b_dir] {
        std::fs::create_dir_all(d).unwrap();
    }

    let top_secret = "DO-NOT-LEAK-12345";
    let secret_bin = deterministic_bytes(300 * 1024, 0x99);
    std::fs::write(host_dir.join("top-secret.txt"), top_secret).unwrap();
    std::fs::write(host_dir.join("secret.bin"), &secret_bin).unwrap();

    tokio::time::timeout(Duration::from_secs(90), async {
        let (relay, relay_url) = local_relay().await;
        let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn pkarr");
        let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());

        let mut host_opts = ShareHostOptions::new(ContentTarget::Dir(host_dir.clone()));
        host_opts.mode = ShareMode::Drop;
        host_opts.name = Some("blind-box".into());
        host_opts.state_dir = Some(host_state.clone());
        host_opts.discovery = discovery.clone();
        host_opts.iroh_net = Some(iroh_net.clone());
        host_opts.ttl_ms = 60_000;
        host_opts.max_uses = Some(1);
        host_opts.auto_approve = true;

        let mut host = ShareHostSession::start(host_opts)
            .await
            .expect("start ShareMode::Drop host");
        let invite_a_str = host.info().invite_link.clone();
        let invite_a = InviteLink::parse(&invite_a_str).expect("parse invite A");

        let (invite_b, _) = host
            .dropbox_host_mut()
            .expect("drop mode uses DropBoxHost")
            .create_drop_invite(CreateInviteOpts {
                ttl_ms: 60_000,
                target: None,
                title: Some("drop-b"),
                by_name: Some("host"),
                max_uses: Some(1),
                approval: ApprovalPolicy::Auto,
                grant_role: Role::Drop,
                drop_prefix: None,
            })
            .await
            .expect("create invite B via DropBoxHost::create_drop_invite");

        // Each drop invite MUST have a distinct board id (distinct isolated topic + epoch keys).
        assert_ne!(
            invite_a.board, invite_b.board,
            "Dropper A and Dropper B must receive distinct isolated board topics"
        );

        let mut join_a_opts = ShareJoinOptions::new(
            Some(invite_a_str),
            ContentTarget::Dir(dropper_a_dir.clone()),
        );
        join_a_opts.name = Some("dropper-a".into());
        join_a_opts.state_dir = Some(dropper_a_state.clone());
        join_a_opts.discovery = discovery.clone();
        join_a_opts.iroh_net = Some(iroh_net.clone());

        let mut join_b_opts = ShareJoinOptions::new(
            Some(invite_b.encode()),
            ContentTarget::Dir(dropper_b_dir.clone()),
        );
        join_b_opts.name = Some("dropper-b".into());
        join_b_opts.state_dir = Some(dropper_b_state.clone());
        join_b_opts.discovery = discovery.clone();
        join_b_opts.iroh_net = Some(iroh_net.clone());

        let dropper_a = ShareJoinSession::join_and_sync(join_a_opts, |_| {})
            .await
            .expect("dropper A join");
        let dropper_b = ShareJoinSession::join_and_sync(join_b_opts, |_| {})
            .await
            .expect("dropper B join");

        // Dropper A uploads from-a.txt; Dropper B uploads from-b.txt.
        let from_a_content = "confidential payload from dropper A\n";
        let from_b_content = "confidential payload from dropper B\n";
        std::fs::write(dropper_a_dir.join("from-a.txt"), from_a_content).unwrap();
        std::fs::write(dropper_b_dir.join("from-b.txt"), from_b_content).unwrap();

        // Wait until Host has received both files in two distinct drop-<hex8> subdirectories.
        let deadline = Instant::now() + Duration::from_secs(30);
        let (path_a, path_b) = loop {
            let mut found_a = None;
            let mut found_b = None;
            if let Ok(rd) = std::fs::read_dir(&host_dir) {
                for entry in rd.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name.starts_with("drop-") && entry.path().is_dir() {
                        let fa = entry.path().join("from-a.txt");
                        if std::fs::read_to_string(&fa).ok().as_deref() == Some(from_a_content) {
                            found_a = Some(fa);
                        }
                        let fb = entry.path().join("from-b.txt");
                        if std::fs::read_to_string(&fb).ok().as_deref() == Some(from_b_content) {
                            found_b = Some(fb);
                        }
                    }
                }
            }
            if let (Some(a), Some(b)) = (found_a, found_b) {
                break (a, b);
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for both dropper A and dropper B files on host"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };

        assert_ne!(
            path_a.parent(),
            path_b.parent(),
            "Dropper A and Dropper B must land in separate drop-<hex8> directories"
        );

        // Give any accidental leakage a chance to surface.
        tokio::time::sleep(Duration::from_millis(400)).await;

        // Assert Dropper A never received Host secrets or Dropper B's file.
        assert!(!dropper_a_dir.join("top-secret.txt").exists());
        assert!(!dropper_a_dir.join("secret.bin").exists());
        assert!(!dropper_a_dir.join("from-b.txt").exists());
        // Assert Dropper B never received Host secrets or Dropper A's file.
        assert!(!dropper_b_dir.join("top-secret.txt").exists());
        assert!(!dropper_b_dir.join("secret.bin").exists());
        assert!(!dropper_b_dir.join("from-a.txt").exists());

        // Cryptographic isolation check: Dropper A's epoch key cannot decrypt a frame sealed
        // under Dropper B's epoch key, and vice versa.
        let channel_secrets = host
            .dropbox_host()
            .expect("drop mode uses DropBoxHost")
            .channel_board_secrets();
        assert_eq!(channel_secrets.len(), 2);
        let key_a = mesh::load_or_create_device(&dropper_a_state).expect("dropper A key");
        let key_b = mesh::load_or_create_device(&dropper_b_state).expect("dropper B key");

        let board_a = channel_secrets
            .iter()
            .find(|(_, s)| riftpipe_core::security::invite::board_id_of(&s.topic()) == invite_a.board)
            .expect("board A")
            .1;
        let board_b = channel_secrets
            .iter()
            .find(|(_, s)| riftpipe_core::security::invite::board_id_of(&s.topic()) == invite_b.board)
            .expect("board B")
            .1;

        let auth_a = load_auth_session(&dropper_a_state, &board_a, &key_a).expect("auth A");
        let mut auth_b = load_auth_session(&dropper_b_state, &board_b, &key_b).expect("auth B");
        let (_, id_a) = auth_a.epochs().and_then(|e| e.latest_held()).expect("epoch A");
        let (_, id_b) = auth_b.epochs().and_then(|e| e.latest_held()).expect("epoch B");
        assert_ne!(
            auth_a.epochs().unwrap().epoch_key(id_a).unwrap(),
            auth_b.epochs().unwrap().epoch_key(id_b).unwrap(),
            "Dropper A and Dropper B must hold distinct epoch keys"
        );

        let sealed_by_a = auth_a
            .epochs()
            .unwrap()
            .seal(
                &MeshMsg::SignedSync(key_a.sign_write(b"from-a".to_vec())),
                auth_a.trust(),
            )
            .expect("seal by A");
        let eff_b = auth_b.accept(sealed_by_a, 0);
        assert!(
            eff_b.admitted_sync.is_empty() && eff_b.drop_sync.is_empty(),
            "Dropper B's epoch book must NOT decrypt a frame sealed by Dropper A"
        );

        // Verify Host directory holds all 4 files intact.
        assert_eq!(
            std::fs::read_to_string(host_dir.join("top-secret.txt")).unwrap(),
            top_secret
        );
        assert_eq!(std::fs::read(host_dir.join("secret.bin")).unwrap(), secret_bin);
        assert_eq!(std::fs::read_to_string(&path_a).unwrap(), from_a_content);
        assert_eq!(std::fs::read_to_string(&path_b).unwrap(), from_b_content);

        dropper_a.shutdown().await;
        dropper_b.shutdown().await;
        host.shutdown().await;
        drop(pkarr);
        relay.shutdown().await.ok();
    })
    .await
    .expect("drop_blind_box_cryptographic_isolation timed out");
}

// =============================================================================
// Test 6: Server pod enforces Role::Viewer and Role::Drop and persists safely
// =============================================================================

#[cfg(feature = "server")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn server_pod_enforces_viewer_and_drop_roles() {
    use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
    use iroh::{EndpointAddr, SecretKey};
    use riftpipe::server::bundle::{load_or_create_identity, BoardStore, StorageCrypto};
    use riftpipe::server::http::{router, ServerConfig, ServerState, StubWakeManager};
    use riftpipe::server::storage::LocalDirStorage;
    use riftpipe::server::wake_loop::SharedWakeCoordinator;
    use riftpipe_core::network::wake::{sign_wake_device, WakeAuth, WakeReason};
    use riftpipe_core::security::crypto::BoardSecret;
    use riftpipe_core::security::ticket;
    use serde_json::json;
    use std::time::{SystemTime, UNIX_EPOCH};
    use url::Url;

    const ADMIN_TOKEN: &str = "dir-roles-server-test-token-0123456789";

    let env = IsolatedEnv::new("server-pod-roles").await;
    let server_data_dir = env.path("server_data");
    let admin_dir = env.path("admin_dir");
    let viewer_scratch = env.path("viewer_scratch");
    let drop_scratch = env.path("drop_scratch");
    for d in [&server_data_dir, &admin_dir, &viewer_scratch, &drop_scratch] {
        std::fs::create_dir_all(d).unwrap();
    }

    tokio::time::timeout(Duration::from_secs(90), async {
        let (relay, relay_url) = local_relay().await;
        let relay_http_url: Url = relay_url.to_string().parse().expect("relay url");
        let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn pkarr");
        let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());

        // Start in-process server pod backed by LocalDirStorage.
        let storage = Arc::new(LocalDirStorage::new(&server_data_dir).expect("local storage"));
        let crypto = StorageCrypto::new([0x5C; 32], None);
        let store = Arc::new(BoardStore::new(storage, crypto).with_allow_dev_urls(true));
        let (identity, _) = load_or_create_identity(store.storage(), store.crypto())
            .await
            .expect("load server identity");

        let mut cfg = ServerConfig::new(ADMIN_TOKEN.to_string()).expect("server config");
        cfg.allow_dev_urls = true;
        cfg.allowed_relays = vec![relay_http_url];
        cfg.wake_grace_secs = 2;
        cfg.wake_no_peer_secs = 15;
        cfg.wake_cap_secs = 30;
        cfg.cooldown_member_secs = 1;
        cfg.cooldown_restricted_secs = 1;

        let stub = Arc::new(StubWakeManager);
        let state = Arc::new(
            ServerState::new(cfg, store, identity, stub)
                .await
                .expect("server state"),
        );
        let shared = Arc::new(SharedWakeCoordinator::new(state.clone()));
        let coord = shared.inner().clone();
        state.set_session_manager(shared).await;

        let app = router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_addr = listener.local_addr().unwrap();
        let base_url = format!("http://{server_addr}");
        let server_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // Create Restricted board with Admin, Server (Member), Viewer, and Drop devices.
        let admin_key = DeviceKey::from_seed(&[0x61; 32]);
        let viewer_key = DeviceKey::from_seed(&[0x62; 32]);
        let dropper_key = DeviceKey::from_seed(&[0x63; 32]);
        let server_dev_id = state.identity().device_key().id();

        let board = BoardSecret::CreatorBound {
            nonce: [0x64; 32],
            creator: admin_key.id(),
        };
        let binding = BoardBinding::from_secret(&board);
        let cipher = board.mesh_cipher();
        let topic = TopicId::from_bytes(board.topic());

        let genesis = admin_key.bound_genesis(&board.topic(), None);
        let grant_server = admin_key.grant(server_dev_id, Role::Member, [1; 16]);
        let grant_viewer = admin_key.grant(viewer_key.id(), Role::Viewer, [2; 16]);
        let grant_drop =
            admin_key.grant_drop(dropper_key.id(), "drop-aabbccdd/".to_string(), [3; 16]);
        let trust_entries = vec![
            genesis.clone(),
            grant_server.clone(),
            grant_viewer.clone(),
            grant_drop.clone(),
        ];

        // Build Admin AuthSession + Syncer with initial board content and epoch wrapped for Server, Viewer, Drop.
        let mut admin_auth = AuthSession::with_identity(
            clone_key(&admin_key),
            binding,
            AuthConfig::native(),
        );
        let t_now = now_ms();
        for entry in &trust_entries {
            let _ = admin_auth.accept(MeshMsg::Trust(entry.clone()), t_now);
        }
        for req in [
            JoinRequest::create(&state.identity().device_key(), "server"),
            JoinRequest::create(&viewer_key, "viewer"),
            JoinRequest::create(&dropper_key, "dropper"),
        ] {
            let _ = admin_auth.ingest_request(req, t_now);
        }
        let _ = admin_auth.maintain();

        let mut admin_syncer = Syncer::new("admin");
        let _ = admin_syncer.local_lww("board.bin", b"original-from-admin".to_vec(), 1);
        let _ = admin_syncer.local_text("readme.md", "admin readme\n");
        let _ = (&admin_dir, &viewer_scratch, &drop_scratch);

        // Build Viewer and Drop AuthSessions with the same TrustLog + Epoch announces so they can
        // sign and seal valid wire frames under the active epoch.
        let mut viewer_auth = AuthSession::with_identity(
            clone_key(&viewer_key),
            binding,
            AuthConfig::native(),
        );
        let mut drop_auth = AuthSession::with_identity(
            clone_key(&dropper_key),
            binding,
            AuthConfig::native(),
        );
        for entry in &trust_entries {
            let _ = viewer_auth.accept(MeshMsg::Trust(entry.clone()), t_now);
            let _ = drop_auth.accept(MeshMsg::Trust(entry.clone()), t_now);
        }
        for ann in admin_auth.epochs().unwrap().announces() {
            let _ = viewer_auth.accept(MeshMsg::Epoch(ann.clone()), t_now);
            let _ = drop_auth.accept(MeshMsg::Epoch(ann.clone()), t_now);
        }

        // Enroll claimed board on the test server.
        let client = reqwest::Client::new();
        let placeholder_sk = SecretKey::from_bytes(&rand::random());
        let host_bytes =
            postcard::to_allocvec(&EndpointAddr::new(placeholder_sk.public())).unwrap();
        let enroll_ticket = ticket::encode(&board, &host_bytes, &[]).unwrap();
        let resp = client
            .post(format!("{base_url}/admin/boards"))
            .header("authorization", format!("Bearer {ADMIN_TOKEN}"))
            .json(&json!({
                "ticket": enroll_ticket,
                "claimed": true,
                "trust_entries": trust_entries,
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);

        // Bind a live gossip node hosting Admin + injecting rogue Viewer & Drop frames as soon as
        // the server pod joins the topic.
        let peer_node = bind_hermetic_node(&discovery, &iroh_net).await;
        let peer_addr = EndpointAddr::from_parts(
            peer_node.endpoint_id(),
            vec![iroh::TransportAddr::Relay(relay_url.clone())],
        );
        let (sender, mut receiver) = peer_node
            .gossip()
            .subscribe(topic, Vec::new())
            .await
            .expect("subscribe board topic")
            .split();

        let admin_cipher = cipher;
        let admin_sender = sender.clone();
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let gossip_task = tokio::spawn(async move {
            let mut assembler = MeshAssembler::new();
            let mut injected = false;
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => break,
                    ev = receiver.next() => {
                        let Some(Ok(ev)) = ev else { break };
                        match ev {
                            Event::NeighborUp(_) => {
                                // Send Trust + Epoch + full Admin state to server pod.
                                for t in &trust_entries {
                                    broadcast_mesh_msg(&admin_sender, &admin_cipher, &MeshMsg::Trust(t.clone())).await;
                                }
                                if let Some(ep) = admin_auth.epochs() {
                                    for ann in ep.announces() {
                                        broadcast_mesh_msg(&admin_sender, &admin_cipher, &MeshMsg::Epoch(ann.clone())).await;
                                    }
                                }
                                for m in admin_syncer.full_state() {
                                    if let Some(mm) = admin_auth.sign_mesh(m) {
                                        broadcast_mesh_msg(&admin_sender, &admin_cipher, &mm).await;
                                    }
                                }
                                if !injected {
                                    injected = true;
                                    // Give server pod a moment to ingest Trust + Epoch + Admin state.
                                    tokio::time::sleep(Duration::from_millis(300)).await;

                                    // 1. Rogue Viewer writes (create, overwrite, delete) -> must be rejected.
                                    for bad_viewer in [
                                        SyncMsg::Lww {
                                            path: "rogue-viewer.bin".into(),
                                            version: 1000,
                                            bytes: b"pwned-by-viewer".to_vec(),
                                        },
                                        SyncMsg::Lww {
                                            path: "board.bin".into(),
                                            version: u64::MAX,
                                            bytes: b"viewer-overwrite".to_vec(),
                                        },
                                        SyncMsg::Delete {
                                            path: "readme.md".into(),
                                            ids: vec![9],
                                            seen: vec![*blake3::hash(b"admin readme\n").as_bytes()],
                                            origin: None,
                                            vv: vec![],
                                            version: u64::MAX,
                                        },
                                    ] {
                                        let sealed = rogue_seal_sync(&viewer_key, &viewer_auth, &bad_viewer);
                                        broadcast_mesh_msg(&admin_sender, &admin_cipher, &sealed).await;
                                    }

                                    // 2. Dropper valid create under prefix -> accepted & persisted.
                                    let valid_drop = SyncMsg::Lww {
                                        path: "drop-aabbccdd/valid.bin".into(),
                                        version: 1000,
                                        bytes: b"drop-v1".to_vec(),
                                    };
                                    broadcast_mesh_msg(
                                        &admin_sender,
                                        &admin_cipher,
                                        &rogue_seal_sync(&dropper_key, &drop_auth, &valid_drop),
                                    )
                                    .await;

                                    tokio::time::sleep(Duration::from_millis(200)).await;

                                    // 3. Rogue Dropper overwrite, delete, and out-of-prefix escape -> must be rejected.
                                    for bad_drop in [
                                        SyncMsg::Lww {
                                            path: "drop-aabbccdd/valid.bin".into(),
                                            version: u64::MAX,
                                            bytes: b"drop-overwritten".to_vec(),
                                        },
                                        SyncMsg::Delete {
                                            path: "drop-aabbccdd/valid.bin".into(),
                                            ids: vec![11],
                                            seen: vec![*blake3::hash(b"drop-v1").as_bytes()],
                                            origin: None,
                                            vv: vec![],
                                            version: u64::MAX,
                                        },
                                        SyncMsg::Lww {
                                            path: "escape.bin".into(),
                                            version: 1000,
                                            bytes: b"escaped-prefix".to_vec(),
                                        },
                                        SyncMsg::Lww {
                                            path: "drop-aabbccdd/../escape2.bin".into(),
                                            version: 1000,
                                            bytes: b"escaped-traversal".to_vec(),
                                        },
                                    ] {
                                        let sealed = rogue_seal_sync(&dropper_key, &drop_auth, &bad_drop);
                                        broadcast_mesh_msg(&admin_sender, &admin_cipher, &sealed).await;
                                    }
                                    // 4. Post-rogue sentinel from Dropper under prefix -> proves server pod processed
                                    //    (and rejected) all preceding rogue Dropper frames before flushing the bundle.
                                    let sentinel_drop = SyncMsg::Lww {
                                        path: "drop-aabbccdd/sentinel.bin".into(),
                                        version: 1001,
                                        bytes: b"post-rogue-sentinel".to_vec(),
                                    };
                                    broadcast_mesh_msg(
                                        &admin_sender,
                                        &admin_cipher,
                                        &rogue_seal_sync(&dropper_key, &drop_auth, &sentinel_drop),
                                    )
                                    .await;
                                }
                            }
                            Event::Received(m) => {
                                let Some(plain) = admin_cipher.open(&m.content) else { continue };
                                let Some(gm) = assembler.feed(&plain) else { continue };
                                let eff = admin_auth.accept(gm, now_ms());
                                for (_, r) in eff.send {
                                    broadcast_mesh_msg(&admin_sender, &admin_cipher, &r).await;
                                }
                                for (sm, _) in eff.admitted_sync {
                                    let applied = admin_syncer.receive(sm);
                                    for r in applied.replies {
                                        if let Some(mm) = admin_auth.sign_mesh(r) {
                                            broadcast_mesh_msg(&admin_sender, &admin_cipher, &mm).await;
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        });

        // Wake the server pod as Admin and wait for the wake session to settle and flush bundle.
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let nonce: [u8; 16] = rand::random();
        let peer_addr_bytes = postcard::to_allocvec(&peer_addr).unwrap();
        let auth = sign_wake_device(
            &admin_key,
            &board.topic(),
            &state.endpoint_id_bytes(),
            ts,
            nonce,
            &peer_addr_bytes,
            WakeReason::Edit,
        );
        let (dev_id, sig) = match auth {
            WakeAuth::Device { device_id, sig } => (device_id, sig),
            _ => unreachable!(),
        };
        let wake_resp = client
            .post(format!("{base_url}/wake"))
            .json(&json!({
                "topic": HEXLOWER.encode(&board.topic()),
                "ts": ts,
                "nonce": HEXLOWER.encode(&nonce),
                "peer_addr": BASE64URL_NOPAD.encode(&peer_addr_bytes),
                "reason": "edit",
                "auth": {
                    "type": "device",
                    "device_id": HEXLOWER.encode(&dev_id),
                    "sig": HEXLOWER.encode(&sig),
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(wake_resp.status(), reqwest::StatusCode::OK);
        let wake_text = wake_resp.text().await.unwrap();
        let last_line: serde_json::Value = serde_json::from_str(
            wake_text.lines().last().expect("at least one NDJSON line"),
        )
        .expect("parse final wake NDJSON line");
        assert_eq!(
            last_line["saved"], true,
            "expected server pod wake to persist bundle; wake log: {wake_text}"
        );

        // Load persisted BoardBundleV1 from BoardStore and verify exact enforcement.
        let (meta, _) = state
            .store()
            .load_meta(&board)
            .await
            .expect("load persisted board meta");
        let (bundle, _etag) = state
            .store()
            .load_bundle(&board, &meta, &state.identity().enc_key())
            .await
            .expect("load persisted bundle");

        let files: BTreeMap<&str, &[u8]> = bundle
            .files
            .iter()
            .map(|(p, b)| (p.as_str(), b.as_slice()))
            .collect();

        assert_eq!(
            files.get("board.bin").copied(),
            Some(b"original-from-admin".as_slice()),
            "board.bin must remain untouched by rogue Viewer"
        );
        assert!(
            bundle.durable_paths.iter().any(|d| d.path == "readme.md"
                && matches!(d.kind, riftpipe_core::sync::DurableKind::Text { .. })),
            "readme.md must remain untouched in bundle.durable_paths (not tombstoned by rogue Viewer)"
        );
        // Also verify full round-trip materialization of the persisted bundle.
        let verify_dir = env.path("verify_bundle");
        std::fs::create_dir_all(&verify_dir).unwrap();
        let mut verify_peer = TreePeer::new();
        verify_peer.restore_bundle_state(&bundle);
        verify_peer.materialize_bundle_dir(&verify_dir).expect("materialize bundle");
        assert_eq!(
            std::fs::read_to_string(verify_dir.join("readme.md")).unwrap(),
            "admin readme\n",
            "materialized readme.md must remain untouched by rogue Viewer Delete"
        );
        assert!(
            !files.contains_key("rogue-viewer.bin"),
            "rogue-viewer.bin must never be persisted to bundle"
        );
        assert_eq!(
            files.get("drop-aabbccdd/valid.bin").copied(),
            Some(b"drop-v1".as_slice()),
            "valid Drop create must be persisted intact (overwrite & delete rejected)"
        );
        assert_eq!(
            files.get("drop-aabbccdd/sentinel.bin").copied(),
            Some(b"post-rogue-sentinel".as_slice()),
            "post-rogue sentinel must be persisted, proving all preceding rogue Dropper frames were processed and rejected"
        );
        assert!(
            !files.contains_key("escape.bin"),
            "out-of-prefix Drop write must never be persisted to bundle"
        );
        assert!(
            !files.contains_key("escape2.bin")
                && !files.contains_key("drop-aabbccdd/../escape2.bin"),
            "traversal Drop write must never be persisted to bundle"
        );

        let _ = stop_tx.send(true);
        let _ = gossip_task.await;
        peer_node.shutdown().await;
        coord.shutdown().await;
        server_handle.abort();
        drop(pkarr);
        relay.shutdown().await.ok();
    })
    .await
    .expect("server_pod_enforces_viewer_and_drop_roles timed out");
}

// =============================================================================
// Test 7: Revoked Role::Viewer loses read & BLOB_ALPN access after epoch rotation
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ro_revoked_viewer_loses_read_and_blob_access_after_epoch_rotation() {
    let env = IsolatedEnv::new("ro-viewer-revoke").await;

    let host_dir = env.path("host");
    let host_state = env.path("host_state");
    let viewer_dir = env.path("viewer");
    let viewer_state = env.path("viewer_state");
    let editor_dir = env.path("editor");
    let editor_state = env.path("editor_state");
    for d in [&host_dir, &viewer_dir, &editor_dir] {
        std::fs::create_dir_all(d).unwrap();
    }

    let before_text = "# Read-Only Share\nInitial text before Viewer revocation.\n";
    let before_big_len = (DEFAULT_LARGE_FILE_THRESHOLD as usize) + 44 * 1024; // 300 KiB
    assert!(before_big_len > DEFAULT_LARGE_FILE_THRESHOLD as usize);
    let before_big_bytes = deterministic_bytes(before_big_len, 0x4B);

    std::fs::write(host_dir.join("before.md"), before_text).unwrap();
    std::fs::write(host_dir.join("before_big.bin"), &before_big_bytes).unwrap();

    tokio::time::timeout(Duration::from_secs(90), async {
        let (relay, relay_url) = local_relay().await;
        let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn pkarr");
        let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());

        let mut host_opts = ShareHostOptions::new(ContentTarget::Dir(host_dir.clone()));
        host_opts.mode = ShareMode::Ro;
        host_opts.name = Some("ro-revoke-share".into());
        host_opts.state_dir = Some(host_state.clone());
        host_opts.discovery = discovery.clone();
        host_opts.iroh_net = Some(iroh_net.clone());
        host_opts.ttl_ms = 60_000;
        host_opts.max_uses = Some(1);
        host_opts.auto_approve = true;

        let host = ShareHostSession::start(host_opts)
            .await
            .expect("start ShareMode::Ro host");
        let invite_link = host.info().invite_link.clone();
        assert!(invite_link.starts_with("inv1."));

        // 1. Join Role::Viewer via ShareMode::Ro and verify initial text + large blob sync.
        let mut join_opts =
            ShareJoinOptions::new(Some(invite_link), ContentTarget::Dir(viewer_dir.clone()));
        join_opts.name = Some("revokable-viewer".into());
        join_opts.state_dir = Some(viewer_state.clone());
        join_opts.discovery = discovery.clone();
        join_opts.iroh_net = Some(iroh_net.clone());

        let mut viewer = ShareJoinSession::join_and_sync(join_opts, |_| {})
            .await
            .expect("viewer join ShareMode::Ro");

        let converge = ConvergeOpts {
            min_peers: 1,
            quiet_window: Duration::from_millis(500),
            timeout: Some(Duration::from_secs(45)),
        };
        let snap = viewer
            .wait_converged(&converge)
            .await
            .expect("viewer should converge");
        assert!(snap.converged);

        wait_for_file_str(
            &viewer_dir.join("before.md"),
            before_text,
            Duration::from_secs(20),
        )
        .await;
        wait_for_file_bytes(
            &viewer_dir.join("before_big.bin"),
            &before_big_bytes,
            Duration::from_secs(30),
        )
        .await;

        let restricted_host = host.restricted_host().expect("ro uses RestrictedHost");
        let host_board = restricted_host.board_secret();
        let host_addr = restricted_host.endpoint_addr().clone();

        let viewer_key = mesh::load_or_create_device(&viewer_state).expect("viewer device key");
        let viewer_auth = load_auth_session(&viewer_state, &host_board, &viewer_key)
            .expect("load viewer auth session");
        assert_eq!(
            viewer_auth.trust().role(&viewer_key.id()),
            Some(Role::Viewer)
        );
        let (viewer_ep_gen, viewer_ep_id) = viewer_auth
            .epochs()
            .and_then(|e| e.latest_held())
            .expect("viewer holds initial epoch");
        let viewer_ep_key = *viewer_auth
            .epochs()
            .unwrap()
            .epoch_key(viewer_ep_id)
            .expect("viewer epoch key");
        let viewer_id_hex = data_encoding::HEXLOWER.encode(&viewer_key.id());

        // 2. Invite and connect a valid Editor (Role::Member) sentinel to prove post-rotation sync.
        let (editor_inv, _) = restricted_host
            .create_invite_with_opts(CreateInviteOpts {
                ttl_ms: 60_000,
                target: None,
                title: Some("sentinel-editor"),
                by_name: Some("host"),
                max_uses: Some(1),
                approval: ApprovalPolicy::Auto,
                grant_role: Role::Member,
                drop_prefix: None,
            })
            .expect("create editor invite");

        let editor_key = DeviceKey::generate();
        let editor_joiner = InviteJoiner::start(InviteJoinConfig {
            link: editor_inv.encode(),
            device_key: clone_key(&editor_key),
            name: "sentinel-editor".into(),
            discovery: discovery.clone(),
            iroh_net: Some(iroh_net.clone()),
        })
        .await
        .expect("start editor invite joiner");
        let editor_ticket = match editor_joiner.wait().await {
            InviteOutcome::Approved { link, .. } => link,
            other => panic!("expected editor approval, got {other:?}"),
        };

        let editor = spawn_restricted_member(
            &editor_ticket,
            editor_dir.clone(),
            editor_state.clone(),
            clone_key(&editor_key),
            &discovery,
            &iroh_net,
        )
        .await;
        wait_for_file_str(
            &editor_dir.join("before.md"),
            before_text,
            Duration::from_secs(20),
        )
        .await;
        wait_for_file_bytes(
            &editor_dir.join("before_big.bin"),
            &before_big_bytes,
            Duration::from_secs(30),
        )
        .await;

        // 3. Revoke the Role::Viewer device on the live host and verify epoch rotation >= 2.
        let wait_peer_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(peers) = list_share_peers(None, Some(&host_state), None) {
                if peers.members.iter().any(|m| m.device_id == viewer_id_hex) {
                    break;
                }
            }
            assert!(
                Instant::now() < wait_peer_deadline,
                "viewer never appeared in live host peer list"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        let outcome = revoke_share_peer(
            &viewer_id_hex,
            None,
            Some(&host_state),
            None,
            Duration::from_secs(15),
        )
        .await
        .expect("live revoke_share_peer for Role::Viewer should succeed");
        assert!(outcome.live, "Viewer revocation should execute live");
        assert_eq!(outcome.device_id, viewer_id_hex);
        assert!(
            outcome.new_epoch >= 2 && outcome.new_epoch > outcome.old_epoch,
            "expected epoch rotation to >= 2, got old={} new={}",
            outcome.old_epoch,
            outcome.new_epoch
        );

        // 4. Write a new host text file AND a new large blob (> DEFAULT_LARGE_FILE_THRESHOLD)
        //    under the rotated epoch.
        let after_text = "# Post-Revoke\nSecret text under rotated epoch.\n";
        let after_big_len = (DEFAULT_LARGE_FILE_THRESHOLD as usize) + 48 * 1024; // 304 KiB
        assert!(after_big_len > DEFAULT_LARGE_FILE_THRESHOLD as usize);
        let after_big_bytes = deterministic_bytes(after_big_len, 0x9E);
        let after_blob_hash = *blake3::hash(&after_big_bytes).as_bytes();

        std::fs::write(host_dir.join("after.md"), after_text).unwrap();
        std::fs::write(host_dir.join("after_big.bin"), &after_big_bytes).unwrap();

        // Confirm the valid Editor sentinel receives both post-rotation writes, proving
        // the new epoch is live and the post-revoke blob is hosted.
        wait_for_file_str(
            &editor_dir.join("after.md"),
            after_text,
            Duration::from_secs(20),
        )
        .await;
        wait_for_file_bytes(
            &editor_dir.join("after_big.bin"),
            &after_big_bytes,
            Duration::from_secs(30),
        )
        .await;

        tokio::time::sleep(Duration::from_millis(500)).await;

        // 5. Revoked Viewer must NOT receive or decrypt either post-rotation file.
        assert!(
            !viewer_dir.join("after.md").exists(),
            "revoked Viewer must not receive or decrypt post-rotation text file"
        );
        assert!(
            !viewer_dir.join("after_big.bin").exists(),
            "revoked Viewer must not receive or decrypt post-rotation large blob"
        );

        // 6. Revoked Viewer BLOB_ALPN request for the post-revoke blob must be Denied
        //    with Unauthorized (or EpochMismatch).
        let probe_node = bind_hermetic_node(&discovery, &iroh_net).await;
        probe_node.lookup().add_endpoint_addr(host_addr.clone());
        let revoked_blob_auth = BlobFetchAuth {
            board_secret: host_board,
            board_binding: BoardBinding::from_secret(&host_board),
            cipher: host_board.mesh_cipher(),
            is_restricted: true,
            device_key: Some(clone_key(&viewer_key)),
            active_epoch_gen: Some(viewer_ep_gen),
            active_epoch_key: Some(viewer_ep_key),
        };
        let blob_res = probe_blob_request(
            probe_node.endpoint(),
            host_addr.id,
            &revoked_blob_auth,
            after_blob_hash,
            vec![0],
        )
        .await;
        assert!(
            matches!(
                blob_res,
                Err(BlobFetchError::Denied(
                    BlobDenyReason::Unauthorized | BlobDenyReason::EpochMismatch
                ))
            ),
            "expected revoked Viewer BLOB_ALPN fetch to be Denied(Unauthorized | EpochMismatch), got {blob_res:?}"
        );

        probe_node.shutdown().await;
        let _ = editor.shutdown_and_take_peer().await;
        viewer.shutdown().await;
        host.shutdown().await;
        drop(pkarr);
        relay.shutdown().await.ok();
    })
    .await
    .expect("ro_revoked_viewer_loses_read_and_blob_access_after_epoch_rotation timed out");
}
