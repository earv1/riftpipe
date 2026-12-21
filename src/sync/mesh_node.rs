//! Shared [`MeshNode`] multiplexing multiple gossip topics ([`MeshConn`]) and
//! [`crate::security::invite::InviteHost`] instances over a single `iroh::Endpoint`
//! and `iroh::protocol::Router`.
//!
//! Shutting down an individual topic or `InviteHost` unsubscribes its gossip channel
//! while leaving the shared `MeshNode` running for sibling shares and invite hosts.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use iroh::protocol::Router;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayUrl, SecretKey};
use iroh_gossip::Gossip;
use url::Url;

use riftpipe_core::network::reconnect::PeerBook;
use riftpipe_core::security::crypto::BoardSecret;
use riftpipe_core::sync::blob::BLOB_ALPN;

use crate::net::mesh_address_lookup::MeshAddressLookup;
use crate::net::rendezvous::{self, DiscoveryConfig};
use crate::net::transport::IrohNet;
use crate::net::{anyerr, Result};
use crate::sync::blob_transport::BlobRouter;
use crate::sync::mesh::{encode_ticket, load_peer_book, HostFile, HostSession, MeshConn};

/// Configuration for binding a shared [`MeshNode`].
#[derive(Clone, Debug)]
pub struct MeshNodeConfig {
    /// Persisted or ephemeral endpoint identity. `None` generates a fresh key.
    pub secret_key: Option<SecretKey>,
    /// Discovery configuration (pkarr relays / DHT / none).
    pub discovery: DiscoveryConfig,
    /// Optional explicit iroh relay/network override (hermetic tests & custom relays).
    pub iroh_net: Option<IrohNet>,
    /// Server/relay-only transport mode (same semantics as `JoinOpts::relay_only`).
    pub relay_only: bool,
    /// Allowlisted relay origins when `relay_only` is true.
    pub allowed_relays: Vec<Url>,
    /// Max time `MeshNode::bind` waits for `endpoint.online()` (default 5s).
    pub online_timeout: Duration,
}

impl Default for MeshNodeConfig {
    fn default() -> Self {
        Self {
            secret_key: None,
            discovery: DiscoveryConfig::default(),
            iroh_net: None,
            relay_only: false,
            allowed_relays: Vec::new(),
            online_timeout: Duration::from_secs(5),
        }
    }
}

/// Options for subscribing a single gossip topic on an existing [`MeshNode`].
pub struct TopicJoinOpts {
    pub board: BoardSecret,
    pub bootstrap: Option<EndpointAddr>,
    /// Peers seen on earlier sessions of this board: dialed now and on total loss.
    pub peers: PeerBook,
    /// Optional discovery override; `None` uses the [`MeshNode`]'s configured discovery.
    pub discovery: Option<DiscoveryConfig>,
}

/// A shared `iroh::Endpoint` + `Gossip` + `Router` capable of hosting and joining
/// multiple board topics and [`crate::security::invite::InviteHost`] instances
/// concurrently on one endpoint identity.
#[derive(Clone)]
pub struct MeshNode {
    inner: Arc<MeshNodeInner>,
}

struct MeshNodeInner {
    endpoint: Endpoint,
    gossip: Gossip,
    blob_router: BlobRouter,
    router: tokio::sync::Mutex<Option<Router>>,
    lookup: MeshAddressLookup,
    discovery: DiscoveryConfig,
    relay_only: bool,
    allowed_relays: Vec<Url>,
}

impl MeshNode {
    /// Bind one `iroh::Endpoint`, wait up to `cfg.online_timeout` for `online()`,
    /// and spawn one `Gossip` + `Router` accepting `iroh_gossip::ALPN`.
    pub async fn bind(cfg: MeshNodeConfig) -> Result<Self> {
        let lookup = MeshAddressLookup::default();
        let mut b = if cfg.relay_only {
            let map: iroh::RelayMap = cfg
                .allowed_relays
                .iter()
                .cloned()
                .map(|u| iroh::RelayConfig::new(RelayUrl::from(u), None))
                .collect();
            iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
                .relay_mode(iroh::RelayMode::Custom(map))
                .transport_config(crate::net::transport::mesh_quic_config())
                .address_lookup(lookup.clone())
                .portmapper_config(iroh::endpoint::PortmapperConfig::Disabled)
                .clear_ip_transports()
        } else if let Some(net) = &cfg.iroh_net {
            net.builder(cfg.discovery.mode.uses_n0())
                .portmapper_config(crate::net::transport::portmapper_config())
                .transport_config(crate::net::transport::mesh_quic_config())
                .address_lookup(lookup.clone())
        } else {
            rendezvous::endpoint_builder(&cfg.discovery).address_lookup(lookup.clone())
        };
        if let Some(sk) = cfg.secret_key {
            b = b.secret_key(sk);
        }
        let endpoint = b.bind().await.map_err(anyerr)?;
        if !cfg.online_timeout.is_zero() {
            let _ = tokio::time::timeout(cfg.online_timeout, endpoint.online()).await;
        }
        let gossip = Gossip::builder().spawn(endpoint.clone());
        let blob_router = BlobRouter::new(endpoint.id());
        let router = Router::builder(endpoint.clone())
            .accept(iroh_gossip::ALPN, gossip.clone())
            .accept(BLOB_ALPN, blob_router.clone())
            .spawn();
        Ok(Self {
            inner: Arc::new(MeshNodeInner {
                endpoint,
                gossip,
                blob_router,
                router: tokio::sync::Mutex::new(Some(router)),
                lookup,
                discovery: cfg.discovery,
                relay_only: cfg.relay_only,
                allowed_relays: cfg.allowed_relays,
            }),
        })
    }

    /// The shared underlying `iroh::Endpoint`.
    pub fn endpoint(&self) -> &Endpoint {
        &self.inner.endpoint
    }

    /// The shared `EndpointId` advertised by every topic and `InviteHost` on this node.
    pub fn endpoint_id(&self) -> EndpointId {
        self.inner.endpoint.id()
    }

    /// The shared `iroh_gossip::Gossip` instance.
    pub fn gossip(&self) -> &Gossip {
        &self.inner.gossip
    }

    /// The shared [`BlobRouter`] handling `BLOB_ALPN` streams for all boards on this node.
    pub fn blob_router(&self) -> &BlobRouter {
        &self.inner.blob_router
    }

    /// The shared in-memory [`MeshAddressLookup`] used to seed peer addresses.
    pub fn lookup(&self) -> &MeshAddressLookup {
        &self.inner.lookup
    }

    /// The default [`DiscoveryConfig`] configured on this node.
    pub fn discovery(&self) -> &DiscoveryConfig {
        &self.inner.discovery
    }

    pub(crate) fn relay_only(&self) -> bool {
        self.inner.relay_only
    }

    pub(crate) fn allowed_relays(&self) -> &[Url] {
        &self.inner.allowed_relays
    }

    /// Compute the node's current best-effort [`EndpointAddr`].
    pub async fn addr(&self) -> EndpointAddr {
        crate::net::transport::local_addr(&self.inner.endpoint).await
    }

    /// Subscribe to a single board topic on this shared node without binding a new endpoint.
    pub async fn join_topic(&self, opts: TopicJoinOpts) -> Result<MeshConn> {
        MeshConn::attach_to_node(self.clone(), opts).await
    }

    /// Open a host session for `host` on this shared node, loading the peer book from
    /// `state_dir` and encoding a ticket pointing to `self.addr().await` (no new endpoint bound).
    pub async fn open_host_topic(&self, state_dir: &Path, host: HostFile) -> Result<HostSession> {
        let peers = load_peer_book(state_dir, host.board.topic());
        let conn = self
            .join_topic(TopicJoinOpts {
                board: host.board,
                bootstrap: None,
                peers,
                discovery: None,
            })
            .await?;
        let addr = self.addr().await;
        let ticket = encode_ticket(&host.board, &addr, &[]);
        Ok(HostSession { host, conn, addr, ticket })
    }

    /// Shut down the shared router and close the underlying endpoint. Idempotent.
    pub async fn shutdown(&self) {
        let router = self.inner.router.lock().await.take();
        if let Some(router) = router {
            let _ = router.shutdown().await;
            self.inner.endpoint.close().await;
        }
    }
}

#[cfg(all(test, feature = "http-server"))]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use std::path::PathBuf;

    use iroh_relay::server::{RelayConfig, Server, ServerConfig};
    use riftpipe_core::security::epoch::AccessMode;
    use riftpipe_core::security::identity::{BoardBinding, DeviceKey};
    use riftpipe_core::security::invite::{InviteOutcome, INVITE_TTL_MS};

    use crate::net::pkarr_relay::LocalPkarrRelay;
    use crate::security::invite::{
        create_invite_on_disk, load_auth_session, now_ms, InviteHost, InviteHostConfig,
        InviteJoinConfig, InviteJoiner,
    };
    use crate::sync::mesh::{
        decode_ticket, found_restricted_host, load_or_create_device, load_or_create_host,
        run_with, RunOpts,
    };
    use crate::sync::tree::TreePeer;

    async fn local_relay() -> (Server, RelayUrl) {
        let mut config = ServerConfig::default();
        config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
        let server = Server::spawn(config).await.expect("spawn local iroh relay");
        let url = format!("http://{}", server.http_addr().expect("http addr"))
            .parse()
            .expect("relay url");
        (server, url)
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "riftpipe-mesh-node-{tag}-{}",
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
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

    fn setup_restricted_host_dir(dir: &Path) -> (HostFile, DeviceKey) {
        let dev = load_or_create_device(dir).expect("device key");
        let host = load_or_create_host(dir, false).expect("host file");
        found_restricted_host(dir, AccessMode::Restricted).expect("found restricted host");
        (host, dev)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mesh_node_multiplexes_two_boards_and_invite_hosts_on_one_endpoint() {
        let (_relay, relay_url) = local_relay().await;
        let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn local pkarr relay");
        let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());

        let dir1 = temp_dir("share1");
        let dir2 = temp_dir("share2");
        let joiner_dir = temp_dir("joiner2");
        std::fs::write(dir2.join("hello.md"), "from share 2\n").expect("write hello.md");

        let (host1, dev1) = setup_restricted_host_dir(&dir1);
        let (host2, dev2) = setup_restricted_host_dir(&dir2);

        tokio::time::timeout(Duration::from_secs(30), async {
            let node = MeshNode::bind(MeshNodeConfig {
                secret_key: None,
                discovery: discovery.clone(),
                iroh_net: Some(iroh_net.clone()),
                relay_only: false,
                allowed_relays: Vec::new(),
                online_timeout: Duration::from_secs(5),
            })
            .await
            .expect("bind shared MeshNode");

            let shared_id = node.endpoint_id();

            let session1 = node
                .open_host_topic(&dir1, host1.clone())
                .await
                .expect("open host topic 1");
            let session2 = node
                .open_host_topic(&dir2, host2.clone())
                .await
                .expect("open host topic 2");

            let ih1 = InviteHost::start_on_node(
                &node,
                InviteHostConfig {
                    dir: dir1.clone(),
                    board: host1.board,
                    exts: Vec::new(),
                    discovery: discovery.clone(),
                    iroh_net: Some(iroh_net.clone()),
                    endpoint_key: None,
                    device_key: Some(DeviceKey::from_seed(&dev1.seed())),
                    by_name: "host1".into(),
                    grant_notify: None,
                },
                Some(session1.ticket.clone()),
            )
            .await
            .expect("start InviteHost 1 on shared node");

            let ih2 = InviteHost::start_on_node(
                &node,
                InviteHostConfig {
                    dir: dir2.clone(),
                    board: host2.board,
                    exts: Vec::new(),
                    discovery: discovery.clone(),
                    iroh_net: Some(iroh_net.clone()),
                    endpoint_key: None,
                    device_key: Some(DeviceKey::from_seed(&dev2.seed())),
                    by_name: "host2".into(),
                    grant_notify: None,
                },
                Some(session2.ticket.clone()),
            )
            .await
            .expect("start InviteHost 2 on shared node");

            // All 4 components share the exact same EndpointId.
            assert_eq!(session1.addr.id, shared_id);
            assert_eq!(session2.addr.id, shared_id);
            assert_eq!(ih1.endpoint_addr().id, shared_id);
            assert_eq!(ih2.endpoint_addr().id, shared_id);
            assert_ne!(host1.board.topic(), host2.board.topic());

            let (stop1_tx, stop1_rx) = tokio::sync::oneshot::channel();
            let (stop2_tx, stop2_rx) = tokio::sync::oneshot::channel();

            let dir1_task = dir1.clone();
            let host1_board = host1.board;
            let dev1_seed = dev1.seed();
            let mesh1_task = tokio::spawn(async move {
                let mut peer = TreePeer::new();
                peer.set_board(BoardBinding::from_secret(&host1_board));
                peer.set_identity(DeviceKey::from_seed(&dev1_seed), true);
                let _ = peer.restore_auth(&dir1_task);
                run_with(
                    session1.conn,
                    &dir1_task,
                    &mut peer,
                    RunOpts::new().with_shutdown(stop1_rx),
                )
                .await
            });

            let dir2_task = dir2.clone();
            let host2_board = host2.board;
            let dev2_seed = dev2.seed();
            let mesh2_task = tokio::spawn(async move {
                let mut peer = TreePeer::new();
                peer.set_board(BoardBinding::from_secret(&host2_board));
                peer.set_identity(DeviceKey::from_seed(&dev2_seed), true);
                let _ = peer.restore_auth(&dir2_task);
                run_with(
                    session2.conn,
                    &dir2_task,
                    &mut peer,
                    RunOpts::new().with_shutdown(stop2_rx),
                )
                .await
            });

            // Shut down share 1 (both mesh topic and InviteHost); share 2 must keep running.
            let _ = stop1_tx.send(());
            mesh1_task.await.expect("mesh1 join").expect("mesh1 ok");
            ih1.shutdown().await;

            // Create an invite on share 2 and join via InviteJoiner + MeshNode.
            let auth2 = load_auth_session(&dir2, &host2.board, &dev2).expect("load auth2");
            let (link, _rec) = create_invite_on_disk(
                &dir2,
                &host2.board,
                &auth2,
                &dev2,
                INVITE_TTL_MS,
                Some("joiner2"),
                Some("share2"),
                Some("host2"),
                now_ms(),
            )
            .expect("create invite on share 2");
            ih2.wake();

            let mut req_rx = ih2.subscribe_requests();
            let joiner_key = DeviceKey::generate();
            let joiner_id = joiner_key.id();
            let joiner_seed = joiner_key.seed();
            let joiner = InviteJoiner::start(InviteJoinConfig {
                link: link.encode(),
                name: "joiner2".into(),
                device_key: joiner_key,
                discovery: discovery.clone(),
                iroh_net: Some(iroh_net.clone()),
            })
            .await
            .expect("start InviteJoiner");

            req_rx
                .wait_for(|reqs| reqs.iter().any(|r| r.device == joiner_id))
                .await
                .expect("wait for joiner2 request");
            assert!(ih2.approve(joiner_id, Some("host2")).await.expect("approve"));

            let outcome = joiner.wait().await;
            let board_link = match outcome {
                InviteOutcome::Approved { link, .. } => link,
                other => panic!("expected Approved, got {other:?}"),
            };
            let decoded = decode_ticket(&board_link).expect("decode board_link");
            assert_eq!(decoded.addr.id, shared_id);

            // Connect joiner to share 2's mesh and verify hello.md syncs cleanly.
            let joiner_node = MeshNode::bind(MeshNodeConfig {
                secret_key: None,
                discovery: discovery.clone(),
                iroh_net: Some(iroh_net.clone()),
                relay_only: false,
                allowed_relays: Vec::new(),
                online_timeout: Duration::from_secs(5),
            })
            .await
            .expect("bind joiner MeshNode");

            let joiner_conn = joiner_node
                .join_topic(TopicJoinOpts {
                    board: decoded.board,
                    bootstrap: Some(decoded.addr),
                    peers: PeerBook::new(decoded.board.topic()),
                    discovery: None,
                })
                .await
                .expect("join share 2 topic");

            let (stop_j_tx, stop_j_rx) = tokio::sync::oneshot::channel();
            let jdir = joiner_dir.clone();
            let jboard = decoded.board;
            let joiner_task = tokio::spawn(async move {
                let mut peer = TreePeer::new();
                peer.set_board(BoardBinding::from_secret(&jboard));
                peer.set_identity(DeviceKey::from_seed(&joiner_seed), true);
                run_with(
                    joiner_conn,
                    &jdir,
                    &mut peer,
                    RunOpts::new().with_shutdown(stop_j_rx),
                )
                .await
            });

            loop {
                if let Ok(text) = std::fs::read_to_string(joiner_dir.join("hello.md")) {
                    if text == "from share 2\n" {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }

            let _ = stop_j_tx.send(());
            joiner_task.await.expect("joiner task").expect("joiner ok");
            joiner_node.shutdown().await;

            let _ = stop2_tx.send(());
            mesh2_task.await.expect("mesh2 task").expect("mesh2 ok");
            ih2.shutdown().await;
            node.shutdown().await;
        })
        .await
        .expect("multiplexing test timed out");

        let _ = std::fs::remove_dir_all(&dir1);
        let _ = std::fs::remove_dir_all(&dir2);
        let _ = std::fs::remove_dir_all(&joiner_dir);
    }
}
