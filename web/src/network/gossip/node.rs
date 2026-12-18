//! iroh-gossip endpoint (`Node`), channel mesh handle, and topic subscription (`Mesh`).

use futures_util::StreamExt;
use iroh::address_lookup::MemoryLookup;
use iroh::protocol::Router;
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey};
use iroh_gossip::{Event, Gossip, GossipReceiver, GossipSender, TopicId};

/// The gossip topic for a board secret — `H(secret)`, underivable without the
/// share link. Identical to the native `sync::mesh::topic_of`.
pub fn topic_of(secret: &[u8; 32]) -> TopicId {
    TopicId::from_bytes(riftpipe_core::security::crypto::topic_from_secret(secret))
}

/// A page-lifetime iroh endpoint with gossip mounted — bound ONCE per identity and
/// reused across board switches: a reconnect re-subscribes a topic and never rebinds
/// the persisted key (an immediate same-key rebind raced the relay's re-registration).
#[derive(Clone)]
pub struct Node {
    endpoint: Endpoint,
    _router: Router,
    gossip: Gossip,
    /// Shared by every board joined on this endpoint: a joiner seeds its host's
    /// address here so it can dial it without waiting on discovery.
    lookup: MemoryLookup,
    /// How this endpoint was bound to find peers; each joined board's
    /// rendezvous task follows it.
    discovery: crate::network::rendezvous::WebDiscovery,
}

impl Node {
    /// Bind the endpoint under `sk` with the page's discovery settings
    /// (`setDiscovery`) and mount gossip on it.
    pub async fn bind(sk: SecretKey) -> Result<Node, String> {
        Node::bind_with(sk, &crate::network::rendezvous::current()).await
    }

    /// Bind the endpoint under `sk` with discovery `cfg` and mount gossip on it.
    pub async fn bind_with(sk: SecretKey, cfg: &crate::network::rendezvous::WebDiscovery) -> Result<Node, String> {
        let lookup = MemoryLookup::new();
        let endpoint = crate::network::rendezvous::endpoint_builder(cfg)
            .secret_key(sk)
            .address_lookup(lookup.clone())
            .bind()
            .await
            .map_err(|e| e.to_string())?;
        // The library's 4 KiB frame limit stays at its default: big messages are
        // chunked (`core::sync::encode_mesh_frames`) so no peer — however old —
        // ever receives an over-limit frame.
        let gossip = Gossip::builder().spawn(endpoint.clone());
        let router = Router::builder(endpoint.clone())
            .accept(iroh_gossip::ALPN, gossip.clone())
            .spawn();
        Ok(Node { endpoint, _router: router, gossip, lookup, discovery: cfg.clone() })
    }

    pub fn id(&self) -> EndpointId {
        self.endpoint.id()
    }

    /// This endpoint's dialable address (share it as the bootstrap ticket).
    pub fn addr(&self) -> EndpointAddr {
        self.endpoint.addr()
    }

    /// Wait until this endpoint has a dialable (relay) address to share.
    pub async fn wait_for_addr(&self) -> EndpointAddr {
        for _ in 0..400 {
            let a = self.endpoint.addr();
            if !a.addrs.is_empty() {
                return a;
            }
            gloo_timers::future::TimeoutFuture::new(50).await;
        }
        self.endpoint.addr()
    }

    /// Subscribe to board `board`'s topic on this endpoint. `bootstrap` is the host's
    /// address (joiner) or None (host); `known` = remembered peers to dial too.
    /// The `board` secret both names the topic (`H(secret)`) and keys the frame cipher, so
    /// only link-holders find and can read the board.
    pub async fn join(
        &self,
        board: riftpipe_core::security::crypto::BoardSecret,
        bootstrap: Option<EndpointAddr>,
        known: &[EndpointId],
    ) -> Result<Mesh, String> {
        let my_id = self.id();
        let bootstrap_id = bootstrap.as_ref().map(|a| a.id);
        let mut boot = Vec::new();
        if let Some(addr) = bootstrap {
            boot.push(addr.id);
            self.lookup.add_endpoint_info(addr);
        }
        for id in known {
            if *id != my_id && !boot.contains(id) {
                boot.push(*id);
            }
        }
        let topic = self
            .gossip
            .subscribe(TopicId::from_bytes(board.topic()), boot)
            .await
            .map_err(|e| e.to_string())?;
        let (sender, receiver) = topic.split();
        let rendezvous = crate::network::rendezvous::Rendezvous::spawn(
            self.endpoint.clone(),
            self.lookup.clone(),
            sender.clone(),
            board,
            &self.discovery,
        );
        Ok(Mesh {
            node: self.clone(),
            sender,
            receiver,
            my_id,
            bootstrap: bootstrap_id,
            cipher: board.mesh_cipher(),
            rendezvous,
        })
    }
}

/// A joined invite channel (`crate::security::invite`): its sender and receiver, and the
/// channel-record task that finds (and, for an owner device, lists) its peers.
pub(crate) struct ChannelMesh {
    pub sender: GossipSender,
    pub receiver: GossipReceiver,
    pub rendezvous: Option<crate::network::rendezvous::Rendezvous>,
}

impl Node {
    /// Subscribe to the invite channel whose stand-in board secret is `secret`
    /// (`core::invite::InviteLink::channel_secret`) on this endpoint. Its peers come from
    /// the channel record only; an owner device `publish`es itself there, a requester
    /// only resolves.
    pub(crate) async fn join_channel(&self, secret: [u8; 32], publish: bool) -> Result<ChannelMesh, String> {
        let topic = self.gossip.subscribe(topic_of(&secret), Vec::new()).await.map_err(|e| e.to_string())?;
        let (sender, receiver) = topic.split();
        let rendezvous = crate::network::rendezvous::Rendezvous::spawn_channel(
            self.endpoint.clone(),
            self.lookup.clone(),
            sender.clone(),
            secret,
            &self.discovery,
            publish,
        );
        Ok(ChannelMesh { sender, receiver, rendezvous })
    }
}

/// A joined gossip mesh for one shared tree: broadcast bytes to everyone, receive a
/// stream of events (messages + membership changes).
pub struct Mesh {
    node: Node,
    sender: GossipSender,
    receiver: GossipReceiver,
    my_id: EndpointId,
    /// The peer we bootstrapped off (`None` when we host) — kept so a TOTAL
    /// neighbor loss can re-join it: hyparview heals only from its passive
    /// view and never re-dials the original bootstrap on its own.
    bootstrap: Option<EndpointId>,
    /// Seals/opens every gossip frame with the key derived from the board
    /// secret — the relay and non-holders see only ciphertext.
    cipher: riftpipe_core::security::crypto::MeshCipher,
    /// The board-record publish/resolve task (`dht`/`both` discovery only).
    pub(super) rendezvous: Option<crate::network::rendezvous::Rendezvous>,
}

impl Mesh {
    /// Join the board identified by `board` on a freshly bound endpoint under `sk`.
    /// `bootstrap` is the host's address (from the ticket) for a joiner, or `None`
    /// for the host itself (it starts the swarm).
    pub async fn join(
        sk: SecretKey,
        board: riftpipe_core::security::crypto::BoardSecret,
        bootstrap: Option<EndpointAddr>,
    ) -> Result<Mesh, String> {
        Node::bind(sk).await?.join(board, bootstrap, &[]).await
    }

    pub fn my_id(&self) -> EndpointId {
        self.my_id
    }

    /// This peer's dialable address (share it as the bootstrap ticket).
    pub fn addr(&self) -> EndpointAddr {
        self.node.addr()
    }

    /// Wait until this peer has a dialable (relay) address to share.
    pub async fn wait_for_addr(&self) -> EndpointAddr {
        self.node.wait_for_addr().await
    }

    /// Broadcast `bytes` to every peer in the mesh.
    pub async fn broadcast(&self, bytes: Vec<u8>) -> Result<(), String> {
        self.sender
            .broadcast(bytes.into())
            .await
            .map_err(|e| e.to_string())
    }

    /// The next mesh event (a received message, or a neighbor up/down).
    pub async fn next(&mut self) -> Option<Event> {
        match self.receiver.next().await {
            Some(Ok(ev)) => Some(ev),
            _ => None,
        }
    }

    /// Split into a broadcast sender, an event receiver, the bootstrap peer
    /// (for a re-join after total neighbor loss), the frame cipher (shared —
    /// the recv task and the push path both seal/open with it), the `Node`
    /// (the endpoint/router/gossip must outlive both), and the board-record task.
    #[allow(clippy::type_complexity)]
    pub(super) fn into_parts(
        self,
    ) -> (
        GossipSender,
        GossipReceiver,
        Option<EndpointId>,
        std::rc::Rc<riftpipe_core::security::crypto::MeshCipher>,
        Node,
        Option<crate::network::rendezvous::Rendezvous>,
    ) {
        (
            self.sender,
            self.receiver,
            self.bootstrap,
            std::rc::Rc::new(self.cipher),
            self.node,
            self.rendezvous,
        )
    }
}
