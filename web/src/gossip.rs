//! Gossip-mesh transport for the browser: a shared file tree is an **iroh-gossip topic**, and
//! peers broadcast `SyncMsg`s epidemically — no fixed hub, the swarm self-organizes
//! and survives any peer leaving. The N-peer-safe merge in `riftpipe_core::sync`
//! handles convergence; this module is just the transport + membership.
//!
//! Topology: the topic is `H(board secret)` (32 bytes), so everyone opening the
//! same share link lands on the same topic — and a stranger who only knows the
//! host's public key cannot derive it (see `core::crypto` / `SECURITY.md`). A
//! joiner seeds the host's address (from the ticket) into a memory lookup and
//! bootstraps off it; after that, gossip membership spreads and the host is no
//! longer special. Every frame is AEAD-sealed with a key derived from the same
//! secret, so the relay and non-holders see only ciphertext.
//!
//! A restarted peer re-dials its remembered peers; total neighbor loss retries
//! with backoff; NeighborUp sends a swarm-wide Hello so a one-sided reconnect
//! pulls the other side's missed edits (`neighbor_up_catchup`).
//!
//! Discovery (`setDiscovery`, see `crate::rendezvous`): in `n0` mode (default) the
//! endpoint publishes/resolves via n0 DNS; in `dht`/`both` a board-record task
//! publishes this peer into the sealed board record on pkarr relays and resolves
//! it at join time and on total neighbor loss.
//!
//! Periodic anti-entropy (`core::antientropy`): a jittered, backing-off `Hello`
//! to direct neighbors repairs any dropped broadcast; gossip `Lagged`, a dropped
//! partial chunked message, or a shed queued message force a round, and a round
//! goes swarm-wide once a neighbor left `AE_ESCALATE_AFTER` rounds unanswered.
//! Replies to a `Hello` go swarm-wide (see `SyncMsg::Hello`). Every send
//! goes through ONE ordered outbound queue (`core::outqueue`) drained by one
//! task, so a message's chunk frames go out back-to-back and a queued LWW update
//! is replaced by a newer one for the same path. `meshStats()` reports both.

use futures_util::{FutureExt, StreamExt};
use iroh::address_lookup::MemoryLookup;
use iroh::protocol::Router;
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey};
use iroh_gossip::{Event, Gossip, GossipReceiver, GossipSender, TopicId};
use riftpipe_core::antientropy::{AeStats, AntiEntropy, AE_TICK_MS};
use riftpipe_core::outqueue::{coalesce_key, OutQueue, Scope};
use riftpipe_core::reconnect::{link_state, rejoin_targets, LinkState, PeerBook, Rejoin};

/// The gossip topic for a board secret — `H(secret)`, underivable without the
/// share link. Identical to the native `sync::mesh::topic_of`.
pub fn topic_of(secret: &[u8; 32]) -> TopicId {
    TopicId::from_bytes(riftpipe_core::crypto::topic_from_secret(secret))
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
    discovery: crate::rendezvous::WebDiscovery,
}

impl Node {
    /// Bind the endpoint under `sk` with the page's discovery settings
    /// (`setDiscovery`) and mount gossip on it.
    pub async fn bind(sk: SecretKey) -> Result<Node, String> {
        Node::bind_with(sk, &crate::rendezvous::current()).await
    }

    /// Bind the endpoint under `sk` with discovery `cfg` and mount gossip on it.
    pub async fn bind_with(sk: SecretKey, cfg: &crate::rendezvous::WebDiscovery) -> Result<Node, String> {
        let lookup = MemoryLookup::new();
        let endpoint = crate::rendezvous::endpoint_builder(cfg)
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

    /// Subscribe to board `secret`'s topic on this endpoint. `bootstrap` is the host's
    /// address (joiner) or None (host); `known` = remembered peers to dial too.
    /// The `secret` both names the topic (`H(secret)`) and keys the frame cipher, so
    /// only link-holders find and can read the board.
    pub async fn join(
        &self,
        secret: [u8; 32],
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
            .subscribe(topic_of(&secret), boot)
            .await
            .map_err(|e| e.to_string())?;
        let (sender, receiver) = topic.split();
        let rendezvous = crate::rendezvous::Rendezvous::spawn(
            self.endpoint.clone(),
            self.lookup.clone(),
            sender.clone(),
            secret,
            &self.discovery,
        );
        Ok(Mesh {
            node: self.clone(),
            sender,
            receiver,
            my_id,
            bootstrap: bootstrap_id,
            cipher: riftpipe_core::crypto::MeshCipher::from_secret(&secret),
            rendezvous,
        })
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
    cipher: riftpipe_core::crypto::MeshCipher,
    /// The board-record publish/resolve task (`dht`/`both` discovery only).
    rendezvous: Option<crate::rendezvous::Rendezvous>,
}

impl Mesh {
    /// Join the board identified by `secret` on a freshly bound endpoint under `sk`.
    /// `bootstrap` is the host's address (from the ticket) for a joiner, or `None`
    /// for the host itself (it starts the swarm).
    pub async fn join(
        sk: SecretKey,
        secret: [u8; 32],
        bootstrap: Option<EndpointAddr>,
    ) -> Result<Mesh, String> {
        Node::bind(sk).await?.join(secret, bootstrap, &[]).await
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
    fn into_parts(
        self,
    ) -> (
        GossipSender,
        GossipReceiver,
        Option<EndpointId>,
        std::rc::Rc<riftpipe_core::crypto::MeshCipher>,
        Node,
        Option<crate::rendezvous::Rendezvous>,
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

struct MeshEventSource {
    receiver: GossipReceiver,
    #[cfg(test)]
    topic: [u8; 32],
    #[cfg(test)]
    injected: Option<futures_channel::mpsc::UnboundedReceiver<Event>>,
    #[cfg(test)]
    observation: Option<IngressObservation>,
}

impl MeshEventSource {
    fn new(receiver: GossipReceiver, _topic: [u8; 32]) -> Self {
        Self {
            receiver,
            #[cfg(test)]
            topic: _topic,
            #[cfg(test)]
            injected: EVENT_INJECTORS.with(|hooks| hooks.borrow_mut().remove(&_topic)),
            #[cfg(test)]
            observation: None,
        }
    }

    async fn next(&mut self) -> Option<Result<Event, iroh_gossip::Error>> {
        #[cfg(not(test))]
        let event = self.receiver.next().await;
        #[cfg(test)]
        let event = {
            let next = match &mut self.injected {
                Some(injected) => injected.next().await.map(Ok),
                None => self.receiver.next().await,
            };
            if matches!(next, Some(Ok(_))) {
                if let Some(observation) = &self.observation {
                    observation.counts.read.set(observation.counts.read.get() + 1);
                }
            }
            next
        };
        event
    }

    #[cfg(test)]
    fn take_receipt(&self, event: &Event) -> Option<oneshot::Sender<()>> {
        let Event::Received(message) = event else { return None; };
        INGRESS_RECEIPTS.with(|receipts| {
            let mut receipts = receipts.borrow_mut();
            if receipts.get(&self.topic).is_some_and(|(frame, _)| frame.as_slice() == message.content.as_ref()) {
                return receipts.remove(&self.topic).map(|(_, receipt)| receipt);
            }
            None
        })
    }

    fn neighbors(&self) -> impl Iterator<Item = EndpointId> + '_ {
        self.receiver.neighbors()
    }
}

#[cfg(test)]
#[derive(Default)]
struct IngressCounts {
    read: Cell<usize>,
    forwarded: Cell<usize>,
}

#[cfg(test)]
struct IngressObservation {
    counts: Rc<IngressCounts>,
    at_capacity: Option<oneshot::Sender<()>>,
}

#[cfg(test)]
impl IngressObservation {
    fn forwarded(&mut self) {
        let forwarded = self.counts.forwarded.get() + 1;
        self.counts.forwarded.set(forwarded);
        if forwarded == 128 {
            if let Some(signal) = self.at_capacity.take() { let _ = signal.send(()); }
        }
    }
}

#[cfg(test)]
type IngressReceipt = (Vec<u8>, oneshot::Sender<()>);

#[cfg(test)]
thread_local! {
    static INGRESS_RECEIPTS: RefCell<std::collections::BTreeMap<[u8; 32], IngressReceipt>> =
        const { RefCell::new(std::collections::BTreeMap::new()) };
    static EVENT_INJECTORS: RefCell<std::collections::BTreeMap<[u8; 32], futures_channel::mpsc::UnboundedReceiver<Event>>> =
        const { RefCell::new(std::collections::BTreeMap::new()) };
}

/// What travels over the gossip topic — the shared wire type, single-sourced in
/// core so native and browser peers speak the same layout.
use riftpipe_core::sync::MeshMsg;

use riftpipe_core::epoch::{board_mode, AccessMode, AccessResend, Admit, AuthResend, EpochAnnounce, EpochBook, Ingested, Writer};
use riftpipe_core::identity::{passkey_link_challenge, DeviceKey, Role, TrustEntry, TrustLog};
use riftpipe_core::passkey::{PasskeyAssertion, PasskeyCredential};
use riftpipe_core::onboard::{clean_name, is_canonical_name, JoinRequest};
use riftpipe_core::recovery::{Lookup, RecoveryState, RevokeIntent};
use crate::recovery::{with_recovery_lock, RecoveryLock, SessionRebirths, TextInput};
mod text_recovery;
use text_recovery::{DirectHello, LaneOwner, MeshText, Publish};
use std::{cell::{Cell, RefCell}, rc::{Rc, Weak}};
use futures_channel::{mpsc, oneshot};
use futures_util::future::{LocalBoxFuture, Shared};
use gloo_timers::future::TimeoutFuture;
use wasm_bindgen::JsValue;
use riftpipe_core::sync::SyncMsg;

/// localStorage key prefix: `riftpipe:trust:v2:<hex topic>` = `hex(postcard(Vec<TrustEntry>))`.
/// One entry per board, so opening another board never overwrites (or unlocks)
/// this one, and a stale genesis from another board can't lock you out.
const TRUST_STORE_PREFIX: &str = "riftpipe:trust:v2:";
/// localStorage: the pre-v2, board-unscoped `hex(postcard(Vec<TrustEntry>))`.
/// Migrated once, and only into this browser's own hosted board (see
/// [`load_trust_entries`]).
pub(crate) const LEGACY_TRUST_STORE_KEY: &str = "riftpipe:trust";
/// localStorage key prefix: `riftpipe:epochs:<hex topic>` = `hex(postcard(Vec<EpochAnnounce>))`
/// — verified announces only (wraps are ciphertext to their recipients); raw
/// epoch keys are never stored, they're re-opened with the device seed on load.
const EPOCH_STORE_PREFIX: &str = "riftpipe:epochs:";

/// What handling a message (or an auth action) produced, for the driver to act
/// on: content to apply to the syncer, read requests to answer without trusting
/// them, messages to broadcast to the swarm, and whether to broadcast our full
/// state too (we just gained a read key, an admin just wrapped a newcomer in, or
/// the access dial moved).
#[derive(Default)]
struct Accepted {
    apply: Vec<SyncMsg>,
    /// Read requests from a reader that may not write: answered via Syncer::receive_untrusted_read, never applied.
    read_only: Vec<SyncMsg>,
    send: Vec<MeshMsg>,
    send_full_state: bool,
}

impl Accepted {
    fn merge(&mut self, o: Accepted) {
        self.apply.extend(o.apply);
        self.read_only.extend(o.read_only);
        self.send.extend(o.send);
        self.send_full_state |= o.send_full_state;
    }
}

/// Device-linking auth for a browser mesh session. The model is **lock =
/// authorship**: a board is *locked* (claimed) exactly when it has an author (a
/// genesis in the trust log). The first opener locks it by adding their genesis,
/// which broadcasts live. Before that (no author) the board is open — plain
/// unsigned writes, anyone with the link reads and edits. A claimed board is
/// **Restricted**: every peer signs its writes and rejects unsigned or
/// unauthorized ones, and content is sealed under the current epoch key, wrapped
/// only to approved devices — so an un-approved device can't read, and a removed
/// device is rotated out of new content. The device identity is always present
/// (persisted); the trust log and the epoch announces persist too, scoped to the
/// board, so a claimed board stays claimed (and readable) across reloads. See
/// `docs/security/`.
pub struct Auth {
    identity: DeviceKey,
    /// The board's gossip topic (`H(secret)`) — scopes the persisted trust log
    /// and epochs to this board.
    topic: [u8; 32],
    trust: TrustLog,
    entries: Vec<TrustEntry>,
    seen: std::collections::HashSet<[u8; 32]>,
    /// Epoch keys this device can open, and (as owner) whom to wrap next.
    epochs: EpochBook,
    /// Access requests received from would-be writers (owner side), deduped by
    /// requesting device id — the "someone asked" inbox the UI renders.
    requests: Vec<JoinRequest>,
    /// Our own outstanding access request (viewer side), re-announced to new
    /// neighbors so a late-arriving owner still sees it. Cleared once granted.
    my_request: Option<JoinRequest>,
    /// This board is known to be claimed (an OPFS marker next to its files)
    /// even if the trust log hasn't arrived — e.g. localStorage was cleared but
    /// OPFS kept. Treated as claimed: nothing goes out in plaintext and the
    /// Claim button can't race the real founder.
    claimed_hint: bool,
    /// The OPFS claimed-marker is (being) written for this board.
    claim_marked: bool,
    /// Admin: when to re-send our auth state to a wrapped member that still asks.
    auth_resend: AuthResend,
    /// When to re-send the winning `Access` entry to a member writing in another mode's format.
    access_resend: AccessResend,
    /// The mode last acted on (see note_mode_change).
    last_mode: AccessMode,
    deferred_trust: Vec<TrustEntry>,
    #[cfg(test)]
    legacy_test_storage: bool,
}

impl Auth {
    fn new(identity: DeviceKey, topic: [u8; 32]) -> Self {
        let epochs = EpochBook::new(&identity);
        let mut trust = TrustLog::new();
        trust.set_board(topic);
        Auth {
            identity,
            topic,
            trust,
            entries: Vec::new(),
            seen: Default::default(),
            epochs,
            requests: Vec::new(),
            my_request: None,
            claimed_hint: false,
            claim_marked: false,
            auth_resend: AuthResend::new(),
            access_resend: AccessResend::new(),
            last_mode: AccessMode::LinkEditor,
            deferred_trust: Vec::new(),
            #[cfg(test)]
            legacy_test_storage: false,
        }
    }

    #[cfg(test)]
    pub fn load(identity: DeviceKey, topic: [u8; 32]) -> Self {
        let mut a = Self::new(identity, topic);
        a.legacy_test_storage = true;
        for e in load_trust_entries(&topic, &a.identity.id(), true) {
            a.add_trust(e);
        }
        for an in load_epochs(&topic) {
            a.epochs.ingest(an, &a.trust);
        }
        a.last_mode = a.mode();
        // Anything this produces is in the book and goes out with the catch-up.
        let _ = a.maintain();
        a
    }

    /// Ingest a trust entry (idempotent), remember it for neighbor catch-up, and
    /// persist. The wire/load is the source; we persist our own converged view.
    pub fn add_trust(&mut self, e: TrustEntry) {
        // An equivalent of an entry already applied (a passkey link re-sent with the
        // other valid ECDSA signature) is nothing new: don't store or re-send it.
        if self.trust.holds(&e) {
            return;
        }
        // Only applied entries are stored, persisted and re-sent: one still waiting for
        // its signer stays in the (capped) trust-log buffer until it applies.
        if self.trust.apply(e.clone()) {
            self.store_entry(e);
        }
        for d in self.trust.take_newly_applied() {
            self.store_entry(d);
        }
        #[cfg(test)]
        if self.legacy_test_storage {
            persist_trust_entries(&self.topic, &self.entries);
        }
        // A grant may have resolved pending asks: drop any request whose device
        // is now authorized, and clear our own once we're in.
        let trust = &self.trust;
        self.requests.retain(|r| !trust.is_authorized(&r.device_id));
        if self.trust.is_authorized(&self.my_id()) {
            self.my_request = None;
        }
    }

    /// Remember an applied trust entry for catch-up (deduped); `true` if new.
    fn store_entry(&mut self, e: TrustEntry) -> bool {
        let fresh = self.seen.insert(trust_entry_id(&e));
        if fresh {
            self.entries.push(e);
        }
        fresh
    }

    /// Repair for a member that missed an `Access` entry (see `AccessResend`): `gm` is
    /// content an authorized peer sent in another mode's format than ours. Re-sends our
    /// winning entry.
    fn access_repair(&mut self, gm: &MeshMsg, acc: &mut Accepted) {
        let MeshMsg::SignedSync(sw) = gm else { return };
        let Some(author) = sw.author_verified() else { return };
        let me = Some(self.my_id());
        if let Some(entry) = self.access_resend.due(&author, me, &self.trust, js_sys::Date::now() as u64) {
            acc.send.push(MeshMsg::Trust(entry));
        }
    }

    /// A board is locked once it has an author (genesis) — or once we know it
    /// was claimed even before its trust log arrives ([`Self::set_claimed_hint`]).
    fn locked(&self) -> bool {
        self.trust.founder().is_some() || self.claimed_hint
    }

    /// The board's OPFS marker says it is claimed: treat it as claimed until the
    /// trust log arrives (restricted, holding no key: nothing goes out unsealed).
    pub fn set_claimed_hint(&mut self) {
        self.claimed_hint = true;
        self.claim_marked = true;
    }

    /// `true` once, when the board first has a founder and the OPFS claimed
    /// marker hasn't been written yet — the driver writes it.
    fn take_claim_to_mark(&mut self) -> bool {
        let due = self.trust.founder().is_some() && !self.claim_marked;
        self.claim_marked |= due;
        due
    }

    /// How this board gates reads and writes — the **only** place the browser
    /// decides: open until claimed (or known claimed via the OPFS hint), then the
    /// Admin-signed general-access setting, defaulting to `Restricted` (see
    /// `core::epoch::board_mode`).
    fn mode(&self) -> AccessMode {
        board_mode(&self.trust, self.claimed_hint)
    }

    /// Can we read new content? Always on an open or Viewer board; on a restricted
    /// one only while we hold the latest epoch key.
    fn can_read(&self) -> bool {
        !self.mode().seals_content() || self.epochs.holds_latest()
    }

    /// A link-holder on an Anyone-with-link Viewer board that isn't a member.
    fn view_only(&self) -> bool {
        self.mode() == AccessMode::LinkViewer && !self.authorized()
    }

    /// May this device's edits go out (UI: `canWrite`)?
    fn can_write(&self) -> bool {
        self.mode() == AccessMode::LinkEditor || self.authorized()
    }

    /// The dial moved: log it, and — unless view-only — ask for our full state wrapped for the
    /// new mode, so newly admitted readers catch up and peers that missed the switch are repaired.
    fn note_mode_change(&mut self, acc: &mut Accepted) {
        let m = self.mode();
        if m == self.last_mode {
            return;
        }
        self.last_mode = m;
        web_sys::console::info_1(&format!("[access] board access is now {} ({})", m.as_str(), m.describe()).into());
        if !self.view_only() {
            acc.send_full_state = true;
        }
    }

    fn my_id(&self) -> [u8; 32] {
        self.identity.id()
    }
    fn authorized(&self) -> bool {
        self.trust.is_authorized(&self.my_id())
    }
    fn is_author(&self) -> bool {
        self.trust.founder() == Some(self.my_id())
    }
    fn is_admin(&self) -> bool {
        self.trust.role(&self.my_id()) == Some(Role::Admin)
    }

    fn fresh_nonce() -> [u8; 16] {
        let mut nonce = [0u8; 16];
        nonce.copy_from_slice(&riftpipe_core::crypto::generate_secret()[..16]);
        nonce
    }

    /// Become the board's author (lock it) if it has none yet, minting epoch 1.
    /// Returns the genesis + epoch announce to broadcast.
    #[cfg(test)]
    fn lock_as_author(&mut self) -> Option<Accepted> {
        if self.locked() {
            return None;
        }
        let g = self.identity.genesis();
        self.add_trust(g.clone());
        self.last_mode = self.mode();
        let mut acc = self.maintain();
        acc.send.insert(0, MeshMsg::Trust(g));
        Some(acc)
    }

    /// Grant `device` Member access (we must be an Admin) and wrap it into the
    /// current epoch if we know its encryption key. Returns what to broadcast.
    #[cfg(test)]
    fn make_grant(&mut self, device: [u8; 32]) -> Option<Accepted> {
        if !self.is_admin() {
            return None;
        }
        let e = self.identity.grant(device, Role::Member, Self::fresh_nonce());
        self.add_trust(e.clone());
        let mut acc = self.maintain();
        acc.send.insert(0, MeshMsg::Trust(e));
        Some(acc)
    }

    /// Remove `device` (we must be an Admin; never the founder, never ourselves):
    /// a signed revoke, then a rotation to a new epoch it isn't wrapped into, so it
    /// can't read anything new. Returns what to broadcast.
    fn prepare_revoke(&self, device: [u8; 32]) -> Option<TrustEntry> {
        if !self.is_admin() || self.trust.founder() == Some(device) || device == self.my_id() {
            return None;
        }
        Some(self.identity.revoke(device, Self::fresh_nonce()))
    }

    #[cfg(test)]
    fn make_revoke(&mut self, device: [u8; 32]) -> Option<Accepted> {
        let e = self.prepare_revoke(device)?;
        self.add_trust(e.clone());
        let mut acc = self.maintain();
        acc.send.insert(0, MeshMsg::Trust(e));
        Some(acc)
    }

    /// Move the general-access dial to `mode` (we must be an Admin of a claimed board): a
    /// signed `Access` entry; entering Restricted from a link mode also rotates the epoch.
    /// `None` if we can't, or it's already `mode`.
    #[cfg(test)]
    fn set_access(&mut self, mode: AccessMode) -> Option<Accepted> {
        if !self.is_admin() || self.mode() == mode {
            return None;
        }
        let old = self.mode();
        let clock = self.trust.next_access_clock()?;
        let e = self.identity.set_access(mode, clock, Self::fresh_nonce());
        self.add_trust(e.clone());
        let mut acc = Accepted { send: vec![MeshMsg::Trust(e)], ..Default::default() };
        if old != AccessMode::Restricted && mode == AccessMode::Restricted {
            if let Some(a) = self.epochs.rotate(&self.identity, &self.trust) {
                web_sys::console::info_1(&format!("[epoch] rotated to epoch {} for the switch to restricted", a.seq).into());
                persist_epochs(&self.topic, self.epochs.announces());
                acc.send.push(MeshMsg::Epoch(a));
            }
        }
        acc.merge(self.maintain());
        self.note_mode_change(&mut acc);
        Some(acc)
    }

    /// Register `cred` as a board passkey conferring Admin (we must be an Admin): a
    /// device of ours presenting an assertion from it later joins with no approve click.
    /// `None` if we can't, or it's already registered.
    #[cfg(test)]
    fn register_passkey(&mut self, cred: PasskeyCredential) -> Option<Accepted> {
        if !self.is_admin() || self.trust.passkeys().iter().any(|(c, _)| c.id == cred.id) {
            return None;
        }
        let e = self.identity.register_passkey(cred, Role::Admin, Self::fresh_nonce());
        self.add_trust(e.clone());
        Some(Accepted { send: vec![MeshMsg::Trust(e)], ..Default::default() })
    }

    /// "Claim with passkey": claim the board if unclaimed, then register `cred`.
    /// `(registered, what to broadcast)` — broadcast even when registration fails
    /// (the claim itself must still go out).
    #[cfg(test)]
    fn claim_with_passkey(&mut self, cred: PasskeyCredential) -> (bool, Accepted) {
        let mut acc = Accepted::default();
        if !self.locked() {
            if let Some(l) = self.lock_as_author() {
                acc.merge(l);
            }
        }
        let reg = self.register_passkey(cred);
        let ok = reg.is_some();
        acc.merge(reg.unwrap_or_default());
        (ok, acc)
    }

    /// Registered passkeys that can link a device from relying party `rp_id`: their
    /// registrant is still an Admin, and a credential asserts only on its own RP id.
    fn passkeys_for(&self, rp_id: &str) -> Vec<PasskeyCredential> {
        self.trust.linking_passkeys().into_iter().filter(|c| c.rp_id == rp_id).collect()
    }

    /// What a passkey-link ceremony needs: `(challenge, nonce, credentials to allow)`.
    /// `None` if there's nothing to link: no genesis yet, already authorized, or no
    /// passkey registered for `rp_id`.
    fn passkey_link_ask(&self, rp_id: &str) -> Option<([u8; 32], [u8; 16], Vec<PasskeyCredential>)> {
        let founder = self.trust.founder()?;
        if self.authorized() {
            return None;
        }
        let creds = self.passkeys_for(rp_id);
        if creds.is_empty() {
            return None;
        }
        let nonce = Self::fresh_nonce();
        Some((passkey_link_challenge(&self.topic, &founder, &self.my_id(), &nonce), nonce, creds))
    }

    /// Join with a passkey assertion (from the ceremony `passkey_link_ask` set up). It
    /// is verified locally first, so an assertion that doesn't verify is neither
    /// stored nor sent. One that verifies but doesn't authorize us yet (its
    /// registrant isn't an Admin in our log) is kept in the log — it applies if that
    /// changes — but not sent. On success: the `PasskeyLink` entry, then our read
    /// request (so an online Admin wraps us into the current epoch). `None` unless
    /// it authorized us.
    #[cfg(test)]
    fn link_by_passkey(&mut self, cred_id: Vec<u8>, nonce: [u8; 16], assertion: PasskeyAssertion) -> Option<Accepted> {
        let founder = self.trust.founder()?;
        let (cred, _) = self.trust.passkeys().into_iter().find(|(c, _)| c.id == cred_id)?;
        if !cred.verify(&assertion, &passkey_link_challenge(&self.topic, &founder, &self.my_id(), &nonce)) {
            return None;
        }
        let e = TrustEntry::PasskeyLink { device: self.my_id(), cred_id, nonce, assertion };
        self.add_trust(e.clone());
        if !self.authorized() {
            return None;
        }
        let mut acc = self.maintain();
        acc.send.insert(0, MeshMsg::Trust(e));
        acc.send.extend(self.read_request());
        Some(acc)
    }

    /// Wrap an outgoing write: a `SignedSync` when the mode requires signed writes,
    /// else a plain `Sync` — then, on a restricted board, sealed under the latest
    /// epoch we hold. `None` when restricted and we hold no epoch key (the edit
    /// stays in the syncer and goes out with our full state once we're wrapped in),
    /// and for anything but a read request while view-only.
    fn sign(&self, msg: SyncMsg) -> Option<MeshMsg> {
        if self.view_only() && !msg.is_read_request() {
            return None;
        }
        let mode = self.mode();
        let signed = if mode.requires_signed_writes() {
            let payload = postcard::to_allocvec(&msg).unwrap_or_default();
            MeshMsg::SignedSync(self.identity.sign_write(payload))
        } else {
            MeshMsg::Sync(msg)
        };
        if mode.seals_content() {
            self.epochs.seal(&signed, &self.trust)
        } else {
            Some(signed)
        }
    }

    /// Ask to become a writer on a locked board: build a join request signed with
    /// display name `name` (cleaned to the canonical form every peer accepts, see
    /// `is_canonical_name`), remember it for re-announce, and return it to
    /// broadcast. `None` when there's nothing to ask (open board, or we're
    /// already authorized).
    fn request_access(&mut self, name: &str) -> Option<MeshMsg> {
        if !self.locked() || self.authorized() {
            return None;
        }
        let req = JoinRequest::create(&self.identity, clean_name(name));
        self.my_request = Some(req.clone());
        Some(MeshMsg::Request(req))
    }

    /// Our signed join request while we're approved but can't read or write yet (a
    /// gated mode, not holding the latest epoch key) — broadcast to the whole swarm
    /// so an Admin (maybe not a direct neighbor) learns our encryption key and wraps us in.
    fn read_request(&self) -> Option<MeshMsg> {
        (self.mode() != AccessMode::LinkEditor && self.authorized() && !self.epochs.holds_latest())
            .then(|| MeshMsg::Request(JoinRequest::create(&self.identity, String::new())))
    }

    /// Record an incoming access request: an authentic one with a canonical name
    /// (`is_canonical_name`: the safety code hashes the signed name, so the name
    /// shown must be exactly that) teaches the epoch book the device's encryption
    /// key (owner side: whom to wrap); it joins the inbox if the device isn't
    /// already authorized. One entry per device: a re-signed request (new name)
    /// replaces the older one, so the inbox shows the code the requester shows.
    fn ingest_request(&mut self, req: JoinRequest) {
        if !req.verify() || !is_canonical_name(&req.name) {
            return;
        }
        self.epochs.learn_request(&req);
        if self.trust.is_authorized(&req.device_id) {
            return;
        }
        match self.requests.iter_mut().find(|r| r.device_id == req.device_id) {
            Some(old) => *old = req,
            None => self.requests.push(req),
        }
    }

    /// Pending asks awaiting our approval (only meaningful when we can grant).
    fn pending(&self) -> &[JoinRequest] {
        &self.requests
    }

    /// Authorized devices with their roles, sorted by id.
    fn members(&self) -> Vec<([u8; 32], Role)> {
        self.trust.devices()
    }

    /// The messages to catch a neighbor up (gossip is ephemeral): every trust
    /// entry, then every accepted epoch announce (trust first, so their signers
    /// are known Admins), plus our own outstanding ask so a late-arriving owner
    /// sees it.
    fn catchup(&self) -> Vec<MeshMsg> {
        let mut out: Vec<MeshMsg> = self.entries.iter().cloned().map(MeshMsg::Trust).collect();
        out.extend(self.epochs.announces().iter().cloned().map(MeshMsg::Epoch));
        if !self.authorized() {
            if let Some(req) = &self.my_request {
                out.push(MeshMsg::Request(req.clone()));
            }
        }
        out
    }

    /// Classify content (already opened if it arrived sealed) through the write gate
    /// (`AccessMode::admit`): into `acc.apply`, into `acc.read_only`, or dropped. A
    /// signed write whose signature doesn't verify is dropped.
    fn admit_into(&self, gm: MeshMsg, acc: &mut Accepted) {
        let (msg, writer) = match gm {
            MeshMsg::Sync(s) => (s, Writer::Unsigned),
            MeshMsg::SignedSync(sw) => {
                let Some(author) = sw.author_verified() else { return };
                let Ok(m) = postcard::from_bytes::<SyncMsg>(&sw.payload) else { return };
                (m, Writer::Signed { authorized: self.trust.is_authorized(&author) })
            }
            _ => return,
        };
        match self.mode().admit(&msg, writer) {
            Admit::Apply => acc.apply.push(msg),
            Admit::ReadOnly => acc.read_only.push(msg),
            Admit::Drop => {}
        }
    }

    /// Admin repair for lost auth state (see `AuthResend`): a wrapped member that
    /// still asks gets our trust log and the latest epoch's announces again.
    fn auth_resend(&mut self, requester: [u8; 32]) -> Vec<MeshMsg> {
        let now = js_sys::Date::now() as u64;
        if !self.auth_resend.due(&requester, &self.my_id(), &self.trust, &self.epochs, now) {
            return Vec::new();
        }
        let trust = self.entries.iter().cloned().map(MeshMsg::Trust);
        trust.chain(self.epochs.latest_announces().into_iter().map(MeshMsg::Epoch)).collect()
    }

    /// Admin housekeeping on a claimed board, any access mode (see
    /// `EpochBook::maintain`): the founder mints epoch 1, an epoch still wrapping a
    /// revoked device is rotated away, newly authorized devices are wrapped in (then
    /// our full state goes out so they catch up). Empty on an open board or for non-admins.
    fn maintain(&mut self) -> Accepted {
        let mut acc = Accepted::default();
        if self.trust.founder().is_none() {
            return acc;
        }
        let m = self.epochs.maintain(&self.identity, &self.trust);
        if let Some((seq, n)) = m.rotated {
            web_sys::console::info_1(&format!("[epoch] rotated to epoch {seq} — {n} device(s) wrapped in").into());
        }
        if !m.announces.is_empty() {
            persist_epochs(&self.topic, self.epochs.announces());
        }
        acc.send = m.announces.into_iter().map(MeshMsg::Epoch).collect();
        acc.send_full_state = m.added > 0;
        acc
    }

    /// Are our writes held back right now (restricted, and `EpochBook::can_seal`
    /// says no: no key, the epoch we hold isn't the latest, or it still wraps a
    /// revoked device — or view-only on a Viewer board)?
    fn writes_held(&self) -> bool {
        (self.mode().seals_content() && !self.epochs.can_seal(&self.trust)) || self.view_only()
    }

    /// A hold that lifted without a new key (e.g. the revoked device was
    /// re-granted before the rotation reached us): send the held writes too.
    fn release_if_unheld(&self, was_held: bool, acc: &mut Accepted) {
        if was_held && !self.writes_held() {
            acc.send_full_state = true;
        }
    }

    /// Act on what accepting announce(s) changed: persist, apply content parked
    /// for a newly-held key, broadcast our full state on any newly-held key (it
    /// carries edits held back while keyless or while our latest epoch still
    /// wrapped a revoked device), then run Admin maintenance.
    fn followups(&mut self, ing: Ingested) -> Accepted {
        if ing.changed {
            persist_epochs(&self.topic, self.epochs.announces());
        }
        if let Some(seq) = ing.unheld {
            web_sys::console::info_1(
                &format!("[epoch] no key for epoch {seq} — this device is not wrapped in (revoked, or not yet approved)").into(),
            );
        }
        let mut acc = Accepted {
            // A newly-held epoch releases writes held back: edits made while
            // keyless, or between a revoke and its rotation (`EpochBook::seal`).
            send_full_state: ing.held.is_some(),
            ..Default::default()
        };
        for m in ing.released {
            self.admit_into(m, &mut acc);
        }
        acc.merge(self.maintain());
        acc
    }

    /// Auth-aware receive for every data message (`Trust` / `Request` / `Epoch` /
    /// `Sealed` / `Sync` / `SignedSync`): ingest auth state, or gate content and
    /// return it to apply. On a restricted board reads are epoch-gated: only
    /// `Sealed` content is accepted, and only if we hold its epoch key.
    fn accept(&mut self, gm: MeshMsg) -> Accepted {
        match gm {
            #[cfg(test)]
            MeshMsg::Trust(e) => {
                let (was_authorized, was_held) = (self.authorized(), self.writes_held());
                self.add_trust(e);
                let ing = self.epochs.retry_pending(&self.trust);
                let mut acc = self.followups(ing);
                self.release_if_unheld(was_held, &mut acc);
                // Just approved but keyless: announce ourselves so an Admin wraps us in.
                if !was_authorized {
                    acc.send.extend(self.read_request());
                }
                self.note_mode_change(&mut acc);
                acc
            }
            MeshMsg::Request(req) => {
                let requester = req.verify().then_some(req.device_id);
                self.ingest_request(req);
                let mut acc = self.maintain();
                if let Some(requester) = requester {
                    acc.send.extend(self.auth_resend(requester));
                }
                acc
            }
            MeshMsg::Epoch(a) => {
                let ing = self.epochs.ingest(a, &self.trust);
                self.followups(ing)
            }
            // Sealed content opens in any mode once claimed, so writes sealed before
            // a switch away from Restricted still land.
            MeshMsg::Sealed(s) => {
                let mut acc = Accepted::default();
                if self.locked() {
                    if let Ok(inner) = self.epochs.open(s) {
                        // Sealed on a board we think is open: its author missed the switch.
                        if !self.mode().seals_content() {
                            self.access_repair(&inner, &mut acc);
                        }
                        self.admit_into(inner, &mut acc);
                    }
                }
                acc
            }
            // Restricted: content travels sealed only — an unsealed write is dropped. If an
            // authorized member sent it, it missed the switch to Restricted and is leaking
            // unsealed content to link-holders: re-send it the board's access setting.
            gm @ (MeshMsg::Sync(_) | MeshMsg::SignedSync(_)) => {
                let mut acc = Accepted::default();
                if self.mode().seals_content() {
                    self.access_repair(&gm, &mut acc);
                } else {
                    self.admit_into(gm, &mut acc);
                }
                acc
            }
            _ => Accepted::default(),
        }
    }
}

impl Auth {
    /// Another tab of this browser persisted board state (a `storage` event for
    /// `key` = `value`): feed it in as if it arrived over gossip, so a tab opened
    /// before a claim / grant / revoke / rotation in a sibling tab picks it up
    /// (and stops writing plaintext) without waiting for the swarm.
    #[cfg(test)]
    fn sync_from_storage(&mut self, key: &str, value: &str) -> Accepted {
        let mut acc = Accepted::default();
        if key == trust_store_key(&self.topic) {
            let (was_authorized, was_held) = (self.authorized(), self.writes_held());
            for e in decode_hex_postcard::<Vec<TrustEntry>>(value).unwrap_or_default() {
                if !self.seen.contains(&trust_entry_id(&e)) {
                    self.add_trust(e);
                }
            }
            // The sibling stored its epochs right after its trust change: take
            // them before maintenance, or this tab (same device — so also the
            // founder) would mint a duplicate epoch of its own.
            let mut ing = self.epochs.retry_pending(&self.trust);
            for a in load_epochs(&self.topic) {
                ing.absorb(self.epochs.ingest(a, &self.trust));
            }
            acc = self.followups(ing);
            self.release_if_unheld(was_held, &mut acc);
            if !was_authorized {
                acc.send.extend(self.read_request());
            }
            self.note_mode_change(&mut acc);
        } else if key == epoch_store_key(&self.topic) {
            for a in decode_hex_postcard::<Vec<EpochAnnounce>>(value).unwrap_or_default() {
                acc.merge(self.accept(MeshMsg::Epoch(a)));
            }
        }
        acc
    }
}

const SAVE_AUTH_ERROR: &str = "Unable to save board access. Check browser storage and retry.";
const SAVE_REVOKE_ERROR: &str = "Unable to save removal. Check browser storage and retry.";

fn storage_error(message: &str) -> JsValue { JsValue::from_str(message) }

impl Auth {
    pub(crate) async fn load_authoritative(identity: DeviceKey, topic: [u8; 32], claimed: bool) -> Result<Self, JsValue> {
        with_recovery_lock(topic, move |lock| async move {
            let mut a = Self::new(identity, topic);
            if claimed { a.set_claimed_hint(); }
            let state = load_trust_locked(&lock, topic, a.my_id(), || true).await?;
            ordered_auth(topic, a.identity.seed(), state.accepted_trust().expect("initialized trust"))?;
            a.install_trust(&state, Vec::new(), false);
            Ok(a)
        }).await.map_err(|e| {
            web_sys::console::warn_1(&e);
            storage_error(SAVE_AUTH_ERROR)
        })
    }

    fn install_trust(&mut self, state: &RecoveryState, deferred: Vec<TrustEntry>, rotate: bool) -> Accepted {
        let (was_authorized, was_held) = (self.authorized(), self.writes_held());
        // The ledger is append-only: iterating in accepted order preserves access and re-grants.
        for e in state.accepted_trust().expect("initialized trust") {
            if !self.trust.holds(e) { self.add_trust(e.clone()); }
        }
        self.deferred_trust = deferred;
        let mut ing = self.epochs.retry_pending(&self.trust);
        for an in load_epochs(&self.topic) { ing.absorb(self.epochs.ingest(an, &self.trust)); }
        let mut acc = Accepted::default();
        if rotate && self.mode() == AccessMode::Restricted {
            if let Some(a) = self.epochs.rotate(&self.identity, &self.trust) {
                persist_epochs(&self.topic, self.epochs.announces());
                acc.send.push(MeshMsg::Epoch(a));
            }
        }
        acc.merge(self.followups(ing));
        self.release_if_unheld(was_held, &mut acc);
        if !was_authorized && self.authorized() { acc.send.extend(self.read_request()); }
        self.note_mode_change(&mut acc);
        acc
    }
}

fn ordered_auth(topic: [u8; 32], seed: [u8; 32], entries: &[TrustEntry]) -> Result<Auth, JsValue> {
    let mut a = Auth::new(DeviceKey::from_seed(&seed), topic);
    for e in entries {
        let n = a.entries.len();
        a.add_trust(e.clone());
        if a.entries.len() != n + 1 || !a.trust.holds(e) {
            return Err(storage_error("invalid authoritative trust entry order"));
        }
    }
    Ok(a)
}

#[cfg(test)]
type TrustMirrorPause = (oneshot::Sender<()>, oneshot::Receiver<()>);

#[cfg(test)]
thread_local! {
    static TRUST_MIRROR_PAUSES: RefCell<std::collections::BTreeMap<[u8; 32], TrustMirrorPause>> =
        const { RefCell::new(std::collections::BTreeMap::new()) };
}

/// Finish an already accepted revoke before doing anything with a newer trust entry.
async fn load_trust_locked(
    lock: &RecoveryLock, topic: [u8; 32], device: [u8; 32], is_live: impl Fn() -> bool,
) -> Result<RecoveryState, JsValue> {
    let mut state = match lock.load(device).await {
        Lookup::Found(s) => s,
        Lookup::Missing => RecoveryState::new(topic, device),
        Lookup::Unreadable(e) => return Err(storage_error(&e)),
    };
    if state.accepted_trust().is_none() {
        // Seed once from supported localStorage trust; the v1 text journal is not migrated.
        let mut a = Auth::new(DeviceKey::from_seed(&[0; 32]), topic);
        for e in load_trust_entries(&topic, &device, false) { a.add_trust(e); }
        state = lock.update(device, move |s| {
            s.set_accepted_trust(a.entries).map_err(storage_error)?;
            Ok(s.clone())
        }).await?;
    }
    if let Some(intent) = state.prepared_revoke() {
        let intent = intent.clone();
        state = lock.update(device, move |s| {
            let mut a = ordered_auth(topic, [0; 32], s.accepted_trust().expect("initialized trust"))?;
            a.add_trust(intent.entry.clone());
            if !a.trust.holds(&intent.entry) { return Err(storage_error("prepared revoke not authorized")); }
            s.set_accepted_trust(a.entries).map_err(storage_error)?;
            s.finish_revoke(intent.id).map_err(storage_error)?;
            Ok(s.clone())
        }).await?;
    }
    #[cfg(test)]
    {
        let pause = TRUST_MIRROR_PAUSES.with(|pauses| pauses.borrow_mut().remove(&topic));
        if let Some((entered, release)) = pause {
            let _ = entered.send(());
            let _ = release.await;
        }
    }
    // The notification mirror is rebuilt from authoritative IDB on each load.
    // A stopped session can finish durable repair without waking sibling tabs.
    if is_live() {
        store_hex_postcard(&trust_store_key(&topic), &state.accepted_trust().expect("initialized trust"));
    }
    Ok(state)
}

enum TrustAction {
    Refresh,
    Receive(TrustEntry),
    Claim,
    Grant([u8; 32]),
    Revoke([u8; 32]),
    Access(AccessMode),
    ClaimPasskey(PasskeyCredential),
    LinkPasskey { cred_id: Vec<u8>, nonce: [u8; 16], assertion: PasskeyAssertion },
}

async fn update_trust_locked(
    lock: &RecoveryLock, topic: [u8; 32], au: &RefCell<Auth>, sy: &SyncerCell,
    action: TrustAction, is_live: impl Fn() -> bool,
) -> Result<(bool, Accepted), JsValue> {
    if !is_live() { return Ok((false, Accepted::default())); }
    let (seed, device, claimed, pending) = {
        let a = au.borrow();
        (a.identity.seed(), a.my_id(), a.claimed_hint, a.deferred_trust.clone())
    };
    let mut state = load_trust_locked(lock, topic, device, &is_live).await?;
    if !is_live() { return Ok((false, Accepted::default())); }
    let entries = state.accepted_trust().expect("initialized trust");
    let mut draft = ordered_auth(topic, seed, entries)?;
    draft.claimed_hint = claimed;
    let n = entries.len();
    let mut ok = false;
    let mut rotate = false;
    let mut deferred = pending;
    let mut sent: Vec<_> = entries.iter().filter(|e| {
        matches!(e, TrustEntry::Revoke { by, .. } if by == &device) && !au.borrow().trust.holds(e)
    }).cloned().map(MeshMsg::Trust).collect();
    let mut proposed = Vec::new();
    if let TrustAction::Revoke(target) = action {
        if let Some(entry) = draft.prepare_revoke(target).filter(|_| draft.trust.is_authorized(&target)) {
            let intent = RevokeIntent::new(entry.clone(), sy.borrow().snapshot_revoked(target));
            let id = intent.id;
            if let Err(e) = lock.update(device, move |s| {
                let authoritative = ordered_auth(topic, seed, s.accepted_trust().expect("initialized trust"))?;
                s.prepare_revoke(intent, &authoritative.trust).map_err(storage_error)
            }).await {
                // A committed but ambiguously acknowledged prepare still uses the same signed entry.
                if !matches!(lock.load(device).await, Lookup::Found(s) if s.prepared_revoke().is_some_and(|r| r.id == id)) {
                    return Err(e);
                }
            }
            state = load_trust_locked(lock, topic, device, &is_live).await?;
            sent.push(MeshMsg::Trust(entry));
            ok = true;
        }
    } else {
        match action {
            TrustAction::Claim if !draft.locked() => proposed.push(draft.identity.genesis()),
            TrustAction::Grant(target) if draft.is_admin() => proposed.push(draft.identity.grant(target, Role::Member, Auth::fresh_nonce())),
            TrustAction::Access(mode) if draft.is_admin() && draft.mode() != mode => {
                if let Some(clock) = draft.trust.next_access_clock() {
                    rotate = mode == AccessMode::Restricted && draft.mode() != AccessMode::Restricted;
                    proposed.push(draft.identity.set_access(mode, clock, Auth::fresh_nonce()));
                }
            }
            TrustAction::ClaimPasskey(cred) => {
                if !draft.locked() {
                    let genesis = draft.identity.genesis();
                    draft.add_trust(genesis.clone());
                    proposed.push(genesis);
                }
                if draft.is_admin() && !draft.trust.passkeys().iter().any(|(c, _)| c.id == cred.id) {
                    proposed.push(draft.identity.register_passkey(cred, Role::Admin, Auth::fresh_nonce()));
                }
            }
            TrustAction::LinkPasskey { cred_id, nonce, assertion } => {
                proposed.push(TrustEntry::PasskeyLink { device, cred_id, nonce, assertion });
            }
            TrustAction::Receive(entry) => {
                let id = trust_entry_id(&entry);
                if !draft.trust.holds(&entry) && !deferred.iter().any(|e| trust_entry_id(e) == id) {
                    if deferred.len() >= 256 { deferred.remove(0); }
                    deferred.push(entry);
                }
            }
            _ => {}
        }
        for e in deferred.iter().chain(&proposed) { draft.add_trust(e.clone()); }
        deferred.retain(|e| !draft.trust.holds(e));
        ok = proposed.last().is_some_and(|e| draft.trust.holds(e));
        sent.extend(proposed.into_iter().filter(|e| draft.trust.holds(e)).map(MeshMsg::Trust));
        if draft.entries.len() != n {
            state = lock.update(device, move |s| {
                // A newly accepted grant is the only authority to clear this exact cut.
                for entry in &draft.entries[n..] {
                    let target = match entry {
                        TrustEntry::Grant { device, .. } | TrustEntry::PasskeyLink { device, .. } => device,
                        _ => continue,
                    };
                    if let Some(id) = s.cuts().get(target).map(|c| c.revoke_id) { s.drop_cut(target, id); }
                }
                s.set_accepted_trust(draft.entries).map_err(storage_error)?;
                Ok(s.clone())
            }).await?;
            if is_live() {
                store_hex_postcard(&trust_store_key(&topic), &state.accepted_trust().expect("initialized trust"));
            }
        }
    }
    if !is_live() { return Ok((false, Accepted::default())); }
    let mut a = au.borrow_mut();
    let mut acc = a.install_trust(&state, deferred, rotate);
    sent.append(&mut acc.send);
    acc.send = sent;
    Ok((ok, acc))
}

#[cfg(test)]
async fn trust_action(
    topic: [u8; 32], au: Rc<RefCell<Auth>>, sy: Rc<SyncerCell>, session: Weak<()>, action: TrustAction,
) -> Result<(bool, Accepted), JsValue> {
    let public_error = if matches!(action, TrustAction::Revoke(_)) { SAVE_REVOKE_ERROR } else { SAVE_AUTH_ERROR };
    with_recovery_lock(topic, move |lock| async move {
        update_trust_locked(&lock, topic, &au, &sy, action, || session.strong_count() != 0).await
    }).await.map_err(|e| {
        web_sys::console::warn_1(&e);
        storage_error(public_error)
    })
}

fn local_storage() -> Option<web_sys::Storage> {
    web_sys::window().and_then(|w| w.local_storage().ok().flatten())
}

/// Store `value` as `hex(postcard(value))` under `key`.
pub(crate) fn store_hex_postcard<T: serde::Serialize>(key: &str, value: &T) {
    if let Some(store) = local_storage() {
        let bytes = postcard::to_allocvec(value).unwrap_or_default();
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let _ = store.set_item(key, &hex);
    }
}

/// Read a `hex(postcard(T))` value from `key`; `None` if absent or undecodable.
pub(crate) fn load_hex_postcard<T: serde::de::DeserializeOwned>(key: &str) -> Option<T> {
    decode_hex_postcard(&local_storage()?.get_item(key).ok()??)
}

/// Decode a stored `hex(postcard(T))` value.
fn decode_hex_postcard<T: serde::de::DeserializeOwned>(hex: &str) -> Option<T> {
    let bytes: Vec<u8> = (0..hex.len() / 2)
        .filter_map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok())
        .collect();
    postcard::from_bytes(&bytes).ok()
}

fn trust_store_key(topic: &[u8; 32]) -> String {
    format!("{TRUST_STORE_PREFIX}{}", hex32(topic))
}

type SyncerCell = RefCell<riftpipe_core::sync::Syncer>;

#[cfg(test)]
thread_local! {
    static LATE_LOCK_REQUESTED: RefCell<Option<(String, futures_channel::oneshot::Sender<()>)>> = const { RefCell::new(None) };
    static LATE_LOCK_GRANTED: RefCell<Option<(String, futures_channel::oneshot::Sender<()>)>> = const { RefCell::new(None) };
}

type LateLeaseSlot = Rc<RefCell<Option<LateLeasePin>>>;
type LateLeasePin = Rc<oneshot::Sender<()>>;

/// The session owns the grant. A live operation callback may pin an existing
/// grant until its already-started transaction finishes.
struct LateLease {
    slot: LateLeaseSlot,
    abort: Option<web_sys::AbortController>,
}

impl LateLease {
    fn start(topic: [u8; 32], slot: LateLeaseSlot) -> (Self, impl std::future::Future<Output = Option<LateLockGrant>>) {
        let name = format!("riftpipe-late-{}", hex32(&topic));
        let abort = web_sys::AbortController::new().ok();
        let signal = abort.as_ref().map(web_sys::AbortController::signal);
        let acquire = {
            let slot = slot.clone();
            async move {
                let signal = signal?;
                match request_late_lock(&name, true, &signal, slot.clone()).await {
                    Some(true) => Some(LateLockGrant::Free),
                    Some(false) => request_late_lock(&name, false, &signal, slot).await.filter(|got| *got).map(|_| LateLockGrant::AfterWait),
                    None => None,
                }
            }
        };
        (Self { slot, abort }, acquire)
    }
}

impl Drop for LateLease {
    fn drop(&mut self) {
        if let Some(abort) = &self.abort { abort.abort(); }
        self.slot.borrow_mut().take();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LateLockGrant { Free, AfterWait }

async fn request_late_lock(
    name: &str,
    if_available: bool,
    signal: &web_sys::AbortSignal,
    slot: LateLeaseSlot,
) -> Option<bool> {
    use futures_util::{future::{select, Either}, FutureExt};
    use wasm_bindgen::{JsCast, JsValue};
    use wasm_bindgen_futures::{future_to_promise, JsFuture};
    if signal.aborted() { return None; }
    let window = web_sys::window()?;
    let locks = js_sys::Reflect::get(&window.navigator(), &"locks".into()).ok()?;
    let request = js_sys::Reflect::get(&locks, &"request".into()).ok()?.dyn_into::<js_sys::Function>().ok()?;
    let (tx, rx) = futures_channel::oneshot::channel::<bool>();
    let granted = wasm_bindgen::closure::Closure::once({
        let signal = signal.clone();
        #[cfg(test)]
        let name = name.to_owned();
        move |lock: JsValue| -> js_sys::Promise {
            if lock.is_null() || signal.aborted() {
                let _ = tx.send(false);
                return js_sys::Promise::resolve(&JsValue::UNDEFINED);
            }
            let (pin, released) = oneshot::channel();
            assert!(slot.borrow_mut().replace(Rc::new(pin)).is_none());
            let _ = tx.send(true);
            #[cfg(test)]
            notify_late_lock(&LATE_LOCK_GRANTED, &name);
            future_to_promise(async move {
                let _ = released.await;
                Ok(JsValue::UNDEFINED)
            })
        }
    });
    let options = js_sys::Object::new();
    if if_available {
        js_sys::Reflect::set(&options, &"ifAvailable".into(), &true.into()).ok()?;
    } else {
        js_sys::Reflect::set(&options, &"signal".into(), signal).ok()?;
    }
    let request = request.call3(&locks, &name.into(), &options, granted.as_ref()).ok()?;
    #[cfg(test)]
    if !if_available { notify_late_lock(&LATE_LOCK_REQUESTED, name); }
    // Await rejection as well as the grant. An aborted pending request never calls its callback.
    match select(rx, JsFuture::from(js_sys::Promise::resolve(&request))).await {
        Either::Left((grant, _)) => grant.ok(),
        Either::Right((_, grant)) => grant.now_or_never().and_then(Result::ok),
    }
}

#[cfg(test)]
fn notify_late_lock(
    hook: &'static std::thread::LocalKey<RefCell<Option<(String, futures_channel::oneshot::Sender<()>)>>>,
    name: &str,
) {
    hook.with(|listener| {
        let mut listener = listener.borrow_mut();
        if listener.as_ref().is_some_and(|(expected, _)| expected == name) {
            let (_, ready) = listener.take().unwrap();
            let _ = ready.send(());
        }
    });
}

fn epoch_store_key(topic: &[u8; 32]) -> String {
    format!("{EPOCH_STORE_PREFIX}{}", hex32(topic))
}

/// Content address of a trust entry (dedups the persisted union).
fn trust_entry_id(e: &TrustEntry) -> [u8; 32] {
    *blake3::hash(&postcard::to_allocvec(e).unwrap_or_default()).as_bytes()
}

/// `stored` plus every item of `ours` not already in it (by `id`) — the
/// persisted sets are content-addressed, so a union never loses anything.
fn union_by<T: Clone>(mut stored: Vec<T>, ours: &[T], id: impl Fn(&T) -> [u8; 32]) -> Vec<T> {
    let have: std::collections::HashSet<[u8; 32]> = stored.iter().map(&id).collect();
    stored.extend(ours.iter().filter(|e| !have.contains(&id(e))).cloned());
    stored
}

/// Persist the trust log for `topic` so a claimed board — and its author +
/// grants — survives a reload. Read-union-write: another tab may have stored
/// entries we haven't seen (a revoke), and overwriting would roll them back.
fn persist_trust_entries(topic: &[u8; 32], entries: &[TrustEntry]) {
    let key = trust_store_key(topic);
    let stored = load_hex_postcard::<Vec<TrustEntry>>(&key).unwrap_or_default();
    store_hex_postcard(&key, &union_by(stored, entries, trust_entry_id));
}

/// The trust log persisted for `topic`. Else a one-time look at the legacy
/// board-unscoped log, on this browser's own hosted board only
/// (`H(persisted board secret)`): it was written by whichever board was open
/// last (hosted OR joined), so it is migrated only if its founder is `me` (a
/// board this device claimed); any other founder's log could lock the host out
/// of its own board, so it's dropped and gossip restores the real one. Either
/// way the legacy key is removed. Else empty.
fn load_trust_entries(topic: &[u8; 32], me: &[u8; 32], migrate: bool) -> Vec<TrustEntry> {
    if let Some(entries) = load_hex_postcard::<Vec<TrustEntry>>(&trust_store_key(topic)) {
        return entries;
    }
    let own_board = crate::tree_sync::persisted_board_secret()
        .is_some_and(|s| &riftpipe_core::crypto::topic_from_secret(&s) == topic);
    if !own_board {
        return Vec::new();
    }
    let Some(entries) = load_hex_postcard::<Vec<TrustEntry>>(LEGACY_TRUST_STORE_KEY) else {
        return Vec::new();
    };
    if migrate {
        if let Some(store) = local_storage() { let _ = store.remove_item(LEGACY_TRUST_STORE_KEY); }
    }
    let mut legacy = TrustLog::new();
    legacy.set_board(*topic);
    for e in &entries {
        legacy.apply(e.clone());
    }
    if legacy.founder() != Some(*me) {
        return Vec::new();
    }
    if migrate { persist_trust_entries(topic, &entries); }
    entries
}

/// The legacy board-unscoped trust log's founder: `None` if there is no legacy
/// log, `Some(None)` if it has no (valid) genesis.
pub(crate) fn legacy_trust_founder() -> Option<Option<[u8; 32]>> {
    let entries = load_hex_postcard::<Vec<TrustEntry>>(LEGACY_TRUST_STORE_KEY)?;
    let mut legacy = TrustLog::new();
    for e in entries {
        legacy.apply(e);
    }
    Some(legacy.founder())
}

/// Persist the accepted epoch announces for `topic` (never raw keys).
/// Read-union-write, like [`persist_trust_entries`] (announces are unique by
/// signature).
fn persist_epochs(topic: &[u8; 32], announces: &[EpochAnnounce]) {
    let key = epoch_store_key(topic);
    let stored = load_hex_postcard::<Vec<EpochAnnounce>>(&key).unwrap_or_default();
    store_hex_postcard(&key, &union_by(stored, announces, |a| *blake3::hash(&a.sig).as_bytes()));
}

/// The epoch announces persisted for `topic`.
fn load_epochs(topic: &[u8; 32]) -> Vec<EpochAnnounce> {
    load_hex_postcard(&epoch_store_key(topic)).unwrap_or_default()
}

/// localStorage: `riftpipe:peers:<hex topic>` = hex(postcard(PeerBook)).
const PEERS_STORE_PREFIX: &str = "riftpipe:peers:";

fn peers_store_key(topic: &[u8; 32]) -> String {
    format!("{PEERS_STORE_PREFIX}{}", hex32(topic))
}

/// The peers remembered for board `topic` (an empty book if none or corrupt).
pub(crate) fn load_peer_book(topic: &[u8; 32]) -> PeerBook {
    load_hex_postcard::<PeerBook>(&peers_store_key(topic))
        .filter(|b| b.topic() == *topic)
        .unwrap_or_else(|| PeerBook::new(*topic))
}

fn persist_peer_book(book: &PeerBook) {
    store_hex_postcard(&peers_store_key(&book.topic()), book);
}

/// File-tree sync over the gossip mesh. Local pushes broadcast to everyone; received
/// messages merge via the N-peer-safe `Syncer`. A new neighbor is caught up by
/// re-broadcasting our full tree. Tracks direct neighbors + a gossiped routing map.
pub struct GossipTreeSync {
    syncer: std::rc::Rc<std::cell::RefCell<riftpipe_core::sync::Syncer>>,
    /// The board this sync's durable records save under (see `opfs::queue_record`).
    topic: [u8; 32],
    /// The one outbound queue (drained by one task; see [`spawn_drain`]).
    out: Out,
    /// Anti-entropy / queue counters for `meshStats()`, written by the receive task.
    stats: std::rc::Rc<std::cell::Cell<MeshStats>>,
    neighbors: std::rc::Rc<std::cell::RefCell<std::collections::BTreeSet<[u8; 32]>>>,
    routing: std::rc::Rc<std::cell::RefCell<std::collections::BTreeMap<[u8; 32], Vec<[u8; 32]>>>>,
    versions: std::rc::Rc<std::cell::RefCell<riftpipe_core::sync::VersionMonitor>>,
    /// Device-linking auth (shared with the recv task): signs pushes and gates
    /// incoming writes.
    auth: std::rc::Rc<std::cell::RefCell<Auth>>,
    session: Rc<()>,
    dispatcher_live: Rc<Cell<bool>>,
    #[cfg(test)]
    recovery_changed: Rc<Cell<bool>>,
    _late_lease: LateLease,
    text: Rc<MeshText>,
    _recovery_wake: Option<crate::recovery::WakeListener>,
    /// Feeds sibling tabs' persisted trust/epoch changes into `auth`.
    _storage: Option<StorageListener>,
    /// The page's endpoint this sync's topic is subscribed on (kept bound past it).
    _node: Node,
    /// Dropped ⇒ the receive task ends ⇒ both gossip handles drop ⇒ the topic is left.
    _stop: futures_channel::oneshot::Sender<()>,
    /// Last emitted connection status (state, peer count) — see [`Self::status`].
    status: std::rc::Rc<std::cell::RefCell<(LinkState, usize)>>,
    /// `window` "online"/"offline" listeners, removed when dropped.
    _online: Option<WindowListener>,
    _offline: Option<WindowListener>,
}

/// A `storage` event listener on `window`, removed when dropped (the closure
/// must not outlive its registration).
struct StorageListener {
    closure: wasm_bindgen::closure::Closure<dyn FnMut(web_sys::StorageEvent)>,
}

impl StorageListener {
    fn add(f: impl FnMut(web_sys::StorageEvent) + 'static) -> Option<StorageListener> {
        use wasm_bindgen::JsCast;
        let closure = wasm_bindgen::closure::Closure::<dyn FnMut(web_sys::StorageEvent)>::new(f);
        web_sys::window()?
            .add_event_listener_with_callback("storage", closure.as_ref().unchecked_ref())
            .ok()?;
        Some(StorageListener { closure })
    }
}

impl Drop for StorageListener {
    fn drop(&mut self) {
        use wasm_bindgen::JsCast;
        if let Some(w) = web_sys::window() {
            let _ = w.remove_event_listener_with_callback("storage", self.closure.as_ref().unchecked_ref());
        }
    }
}

/// A `window` event listener (`"online"` / `"offline"`), removed when dropped
/// (the closure must not outlive its registration).
struct WindowListener {
    event: &'static str,
    closure: wasm_bindgen::closure::Closure<dyn FnMut(web_sys::Event)>,
}

impl WindowListener {
    fn add(event: &'static str, f: impl FnMut(web_sys::Event) + 'static) -> Option<WindowListener> {
        use wasm_bindgen::JsCast;
        let closure = wasm_bindgen::closure::Closure::<dyn FnMut(web_sys::Event)>::new(f);
        web_sys::window()?
            .add_event_listener_with_callback(event, closure.as_ref().unchecked_ref())
            .ok()?;
        Some(WindowListener { event, closure })
    }
}

impl Drop for WindowListener {
    fn drop(&mut self) {
        use wasm_bindgen::JsCast;
        if let Some(w) = web_sys::window() {
            let _ = w.remove_event_listener_with_callback(self.event, self.closure.as_ref().unchecked_ref());
        }
    }
}

/// Persist `path`'s durable record after a LOCAL write of `written` (the app wrote
/// the file, then pushed) — before the broadcast.
fn save_local_record(
    topic: [u8; 32],
    sy: &std::cell::RefCell<riftpipe_core::sync::Syncer>,
    path: &str,
    written: &[u8],
) {
    if let Some(rec) = sy.borrow().durable(path) {
        crate::opfs::queue_local_record(topic, &rec, written);
    }
}

/// Persist `path`'s tombstone record after a LOCAL delete (the app removed the file,
/// then pushed) — before the broadcast.
fn save_local_delete_record(topic: [u8; 32], sy: &std::cell::RefCell<riftpipe_core::sync::Syncer>, path: &str) {
    if let Some(rec) = sy.borrow().durable(path) {
        crate::opfs::queue_local_delete_record(topic, &rec);
    }
}

fn recovery_wake_signal() -> (impl Fn() + Clone, futures_channel::mpsc::Receiver<()>) {
    // A bounded channel grants one slot per sender. Share the one sender so
    // concurrent sources can leave at most one follow-up recovery pending.
    let (sender, receiver) = futures_channel::mpsc::channel(0);
    let sender = Rc::new(RefCell::new(sender));
    (move || { let _ = sender.borrow_mut().try_send(()); }, receiver)
}

type SessionStop = Shared<LocalBoxFuture<'static, ()>>;

fn spawn_session_task(stop: SessionStop, work: impl std::future::Future<Output = ()> + 'static) {
    wasm_bindgen_futures::spawn_local(async move {
        let (stop, work) = (stop.fuse(), work.fuse());
        futures_util::pin_mut!(stop, work);
        futures_util::select_biased! {
            _ = stop => {},
            _ = work => {},
        }
    });
}

struct DispatcherLifetime {
    live: Rc<Cell<bool>>,
    _done: oneshot::Sender<()>,
}

impl Drop for DispatcherLifetime {
    fn drop(&mut self) {
        self.live.set(false);
    }
}

fn spawn_recovery(stop: SessionStop, lane: Rc<MeshText>, mut wakes: mpsc::Receiver<()>, changed: Rc<Cell<bool>>) {
    const RECOVERY_POLL_MS: u32 = 1_000;
    const RECOVERY_IDLE_MAX_MS: u32 = 8_000;
    spawn_session_task(stop, async move {
        let mut poll_ms = RECOVERY_POLL_MS;
        while lane.dispatcher_alive() {
            let wake = futures_util::select_biased! {
                wake = wakes.next().fuse() => wake,
                _ = TimeoutFuture::new(poll_ms).fuse() => Some(()),
            };
            if wake.is_none() || !lane.dispatcher_alive() { break; }
            let progress = lane.clone().retry().await;
            if !lane.dispatcher_alive() { break; }
            if progress {
                changed.set(true);
                poll_ms = RECOVERY_POLL_MS;
            } else {
                poll_ms = (poll_ms * 2).min(RECOVERY_IDLE_MAX_MS);
            }
        }
    });
}

#[derive(Default)]
struct MeshLockTurns {
    queued: Cell<usize>,
    waiting: RefCell<Option<MaintenanceHandoff>>,
}

struct MaintenanceHandoff {
    remaining: usize,
    grant: oneshot::Sender<oneshot::Sender<()>>,
}

impl MeshLockTurns {
    async fn maintenance_turn(&self) -> Option<oneshot::Sender<()>> {
        let remaining = self.queued.get();
        if remaining == 0 { return None; }
        // Give the pending FIFO one board-lock turn. If its frames only
        // update membership or assemble chunks, wait at most this snapshot.
        let (grant, turn) = oneshot::channel();
        assert!(self.waiting.replace(Some(MaintenanceHandoff { remaining, grant })).is_none());
        turn.await.ok()
    }

    fn enqueue(&self) {
        self.queued.set(self.queued.get() + 1);
    }

    fn dequeue(&self) -> bool {
        self.queued.set(self.queued.get() - 1);
        self.waiting.borrow().is_some()
    }

    async fn finish_fifo_turn(&self, used_lock: bool) {
        let handoff = {
            let mut waiting = self.waiting.borrow_mut();
            let Some(next) = waiting.as_mut() else { return; };
            next.remaining -= 1;
            if !used_lock && next.remaining != 0 { return; }
            waiting.take().unwrap()
        };
        // Give maintenance one slice before accepting another FIFO turn.
        // Dropping the permit, including on cancellation, releases the dispatcher.
        let (finished, next) = oneshot::channel();
        if handoff.grant.send(finished).is_ok() {
            let _ = next.await;
        }
    }
}

struct IngressEvent {
    event: Event,
    neighbors: Option<Vec<[u8; 32]>>,
}

fn spawn_ingress(stop: SessionStop, mut source: MeshEventSource, turns: Rc<MeshLockTurns>) -> mpsc::Receiver<IngressEvent> {
    // The one sender has a reserved slot in addition to the 127 shared slots.
    let (mut tx, inbox) = mpsc::channel::<IngressEvent>(127);
    spawn_session_task(stop, async move {
        let mut turn = 0;
        loop {
            // Backpressure stops subscriber polling, not the iroh actor. If
            // its subscriber loses events, the dispatcher handles Lagged in FIFO.
            if futures_util::future::poll_fn(|cx| tx.poll_ready(cx)).await.is_err() { break; }
            let Some(Ok(event)) = source.next().await else { break; };
            let neighbors = match &event {
                Event::NeighborUp(_) | Event::NeighborDown(_) => {
                    Some(source.neighbors().map(|id| *id.as_bytes()).collect())
                }
                _ => None,
            };
            #[cfg(test)]
            let receipt = source.take_receipt(&event);
            if tx.start_send(IngressEvent { event, neighbors }).is_err() { break; }
            turns.enqueue();
            #[cfg(test)]
            {
                if let Some(receipt) = receipt { let _ = receipt.send(()); }
                if let Some(observation) = &mut source.observation {
                    observation.forwarded();
                }
            }
            turn += 1;
            if turn == 32 {
                turn = 0;
                TimeoutFuture::new(0).await;
            }
        }
    });
    inbox
}

fn note_recovery_progress(changed: &Cell<bool>, ae: &mut AntiEntropy, now: u64) {
    if changed.replace(false) {
        ae.on_loss(now);
    }
}

/// The sync's one outbound queue (see `core::outqueue`) + the drain task's wakeup.
#[derive(Clone)]
struct Out {
    q: std::rc::Rc<std::cell::RefCell<OutQueue>>,
    wake: futures_channel::mpsc::UnboundedSender<()>,
    dispatcher_live: Rc<Cell<bool>>,
    #[cfg(test)]
    admitted: Rc<Cell<usize>>,
}

impl Out {
    fn push(&self, scope: Scope, key: Option<String>, m: &MeshMsg) {
        if !self.dispatcher_live.get() { return; }
        self.q.borrow_mut().push(scope, key, m);
        #[cfg(test)]
        self.admitted.set(self.admitted.get() + 1);
        let _ = self.wake.unbounded_send(());
    }
    fn swarm(&self, m: &MeshMsg) {
        self.push(Scope::Swarm, None, m)
    }
    fn swarm_all(&self, msgs: Vec<MeshMsg>) {
        for m in &msgs {
            self.swarm(m)
        }
    }
}

/// Seal + send queued messages one at a time (frames back-to-back), until
/// the dispatcher or session stops. Every frame is AEAD-sealed so only link-holders can
/// read/inject. A failed send must not kill the session (anti-entropy repairs
/// it), but it must be VISIBLE — a silently dropped broadcast reads as "synced".
fn spawn_drain(
    stop: SessionStop,
    dispatcher_live: Rc<Cell<bool>>,
    sender: GossipSender,
    cipher: std::rc::Rc<riftpipe_core::crypto::MeshCipher>,
    q: std::rc::Rc<std::cell::RefCell<OutQueue>>,
    mut wake: futures_channel::mpsc::UnboundedReceiver<()>,
) {
    spawn_session_task(stop, async move {
        while wake.next().await.is_some() {
            loop {
                let next = q.borrow_mut().pop();
                let Some((scope, frames)) = next else { break };
                for b in frames {
                    if !dispatcher_live.get() { return; }
                    let sealed = cipher.seal(&b);
                    let n = sealed.len();
                    let r = match scope {
                        Scope::Swarm => sender.broadcast(sealed.into()).await,
                        Scope::Neighbors => sender.broadcast_neighbors(sealed.into()).await,
                    };
                    if let Err(e) = r {
                        web_sys::console::warn_1(&format!("[mesh] broadcast of {n} bytes failed: {e}").into());
                    }
                }
            }
        }
    });
}

/// Anti-entropy and outbound-queue counters for `meshStats()` (diagnostics).
#[derive(Clone, Copy, Default)]
struct MeshStats {
    ae: AeStats,
    /// Gossip `Lagged` events (the library dropped messages for us).
    lagged: u64,
    /// Partial chunked messages the assembler dropped.
    evictions: u64,
    /// Queued messages dropped over the outbound byte budget.
    shed: u64,
    /// Queued LWW updates replaced by a newer one for the same path.
    coalesced: u64,
    /// Messages waiting in the outbound queue.
    queued: usize,
}

/// Write the board's OPFS claimed-marker once it first has a founder, so the
/// claim survives a lost localStorage (see [`Auth::set_claimed_hint`]).
fn mark_claimed_if_due(auth: &std::rc::Rc<std::cell::RefCell<Auth>>, topic: [u8; 32]) {
    if auth.borrow_mut().take_claim_to_mark() {
        wasm_bindgen_futures::spawn_local(async move { crate::opfs::mark_board_claimed(&topic).await });
    }
}

/// Surface a flagged peer: console.warn + a `riftpipe:protocol-mismatch`
/// CustomEvent on `window` (detail: `{peer, theirs, ours}` JSON string), so
/// ANY app on the library can show it — nothing app-specific here.
fn report_mismatch(p: &riftpipe_core::sync::PeerVersion) {
    let ours = riftpipe_core::sync::PROTOCOL_VERSION;
    let peer = hex32(&p.id);
    web_sys::console::warn_1(
        &format!(
            "[mesh] protocol-mismatch peer={peer} theirs={} ours={ours} — \
             sync with that peer may be incomplete",
            p.proto,
        )
        .into(),
    );
    if let Some(w) = web_sys::window() {
        let detail = format!(r#"{{"peer":"{peer}","theirs":{},"ours":{ours}}}"#, p.proto);
        let init = web_sys::CustomEventInit::new();
        init.set_detail(&wasm_bindgen::JsValue::from_str(&detail));
        if let Ok(ev) =
            web_sys::CustomEvent::new_with_event_init_dict("riftpipe:protocol-mismatch", &init)
        {
            let _ = w.dispatch_event(&ev);
        }
    }
}

/// Whether the browser believes it has a network connection.
fn navigator_online() -> bool {
    web_sys::window().map(|w| w.navigator().on_line()).unwrap_or(true)
}

/// JSON shape of the live connection status: [`GossipTreeSync::status`] /
/// `meshStatus()`, and the `riftpipe:mesh-status` event detail.
fn status_json(state: LinkState, peers: usize) -> String {
    format!(r#"{{"state":"{}","peers":{peers}}}"#, state.as_str())
}

/// The status with no active session (`meshStatus()`, and the event on teardown).
const IDLE_STATUS: &str = r#"{"state":"idle","peers":0}"#;

fn dispatch_mesh_event(event: &str, detail: &str) {
    if let Some(w) = web_sys::window() {
        let init = web_sys::CustomEventInit::new();
        init.set_detail(&wasm_bindgen::JsValue::from_str(detail));
        if let Ok(ev) = web_sys::CustomEvent::new_with_event_init_dict(event, &init) {
            let _ = w.dispatch_event(&ev);
        }
    }
}

/// Store `(state, peers)` in `cell` and announce it, changed or not — a new
/// session's first status must reach the app even if it equals the cell's
/// initial value (the pill may still show the previous board's).
fn publish_status(cell: &std::cell::RefCell<(LinkState, usize)>, state: LinkState, peers: usize) {
    *cell.borrow_mut() = (state, peers);
    dispatch_mesh_event("riftpipe:mesh-status", &status_json(state, peers));
}

/// [`publish_status`] only if `(state, peers)` differs from what's in `cell`.
fn emit_status(cell: &std::cell::RefCell<(LinkState, usize)>, state: LinkState, peers: usize) {
    if *cell.borrow() != (state, peers) {
        publish_status(cell, state, peers);
    }
}

/// A fresh per-session agent id for the eg-walker text CRDTs — unique per tab
/// session so concurrent edits from the same device (e.g. two tabs) still get
/// distinct origins. Tests only: the app authors under [`device_gossip_agent`].
#[cfg(test)]
pub(crate) fn gossip_agent() -> String {
    format!("g{:016x}", crate::tree_sync::random_u64())
}

/// A device-bound per-session agent (plan-provenance.md): `d<tag>.<random 64-bit session>`.
pub(crate) fn device_gossip_agent(device: &riftpipe_core::identity::DeviceKey) -> String {
    riftpipe_core::provenance::device_agent(&device.id(), crate::tree_sync::random_u64())
}

impl GossipTreeSync {
    pub fn new(
        mesh: Mesh,
        syncer: riftpipe_core::sync::Syncer,
        on_merged: crate::tree_sync::OnChange,
        auth: Auth,
    ) -> GossipTreeSync {
        Self::with_rebirths(mesh, syncer, on_merged, auth, SessionRebirths::default())
    }

    pub(crate) fn with_rebirths(
        mesh: Mesh,
        syncer: riftpipe_core::sync::Syncer,
        on_merged: crate::tree_sync::OnChange,
        auth: Auth,
        rebirths: SessionRebirths,
    ) -> GossipTreeSync {
        use std::cell::RefCell;
        use std::rc::Rc;
        let my_id = *mesh.my_id().as_bytes();
        let (sender, receiver, bootstrap, cipher, node, rendezvous) = mesh.into_parts();
        let (stop_tx, stop_rx) = oneshot::channel();
        let stop = stop_rx.map(|_| ()).boxed_local().shared();
        let dispatcher_live = Rc::new(Cell::new(true));
        let (done_tx, done_rx) = oneshot::channel();
        let dispatcher = DispatcherLifetime { live: dispatcher_live.clone(), _done: done_tx };
        let worker_stop = futures_util::future::select(stop.clone(), done_rx)
            .map(|_| ()).boxed_local().shared();
        let syncer = Rc::new(RefCell::new(syncer));
        let neighbors = Rc::new(RefCell::new(std::collections::BTreeSet::new()));
        let routing = Rc::new(RefCell::new(std::collections::BTreeMap::new()));
        let versions = Rc::new(RefCell::new(riftpipe_core::sync::VersionMonitor::new()));
        let topic = auth.topic;
        let turns = Rc::new(MeshLockTurns::default());
        let mut inbox = spawn_ingress(stop.clone(), MeshEventSource::new(receiver, topic), turns.clone());
        let auth = Rc::new(RefCell::new(auth));
        let session = Rc::new(());
        mark_claimed_if_due(&auth, topic);
        let status = Rc::new(RefCell::new((LinkState::Waiting, 0usize)));
        let (net_tx, mut net_rx) = futures_channel::mpsc::unbounded::<bool>();
        let _online = {
            let tx = net_tx.clone();
            WindowListener::add("online", move |_| {
                let _ = tx.unbounded_send(true);
            })
        };
        let _offline = {
            let tx = net_tx.clone();
            WindowListener::add("offline", move |_| {
                let _ = tx.unbounded_send(false);
            })
        };

        // Every send goes through one ordered queue, drained by one task (see
        // `spawn_drain`): the receive loop never awaits a broadcast, and a
        // message's chunk frames are never interleaved with another's.
        let (wake_tx, wake_rx) = futures_channel::mpsc::unbounded::<()>();
        let queue = Rc::new(RefCell::new(OutQueue::new()));
        spawn_drain(worker_stop.clone(), dispatcher_live.clone(), sender.clone(), cipher.clone(), queue.clone(), wake_rx);
        let out = Out {
            q: queue, wake: wake_tx, dispatcher_live: dispatcher_live.clone(),
            #[cfg(test)]
            admitted: Rc::new(Cell::new(0)),
        };
        let stats = Rc::new(std::cell::Cell::new(MeshStats::default()));
        let lease_slot = Rc::new(RefCell::new(None));
        let (late_lease, acquire) = LateLease::start(topic, lease_slot.clone());
        let text = Rc::new(MeshText::new(topic, syncer.clone(), auth.clone(), Rc::downgrade(&session), lease_slot, out.clone(), on_merged, rebirths, turns.clone()));
        let (wake_recovery, recovery_rx) = recovery_wake_signal();
        let recovery_changed = Rc::new(Cell::new(false));
        spawn_recovery(worker_stop.clone(), text.clone(), recovery_rx, recovery_changed.clone());
        wake_recovery();
        {
            let wake = wake_recovery.clone();
            wasm_bindgen_futures::spawn_local(async move {
                if acquire.await.is_some() { wake(); }
            });
        }
        let recovery_wake = crate::recovery::WakeListener::new(topic, wake_recovery.clone());

        let (sy, nb, rt, vs, snd, cph, st, ot, ms, lane) = (
            syncer.clone(),
            neighbors.clone(),
            routing.clone(),
            versions.clone(),
            sender.clone(),
            cipher.clone(),
            status.clone(),
            out.clone(),
            stats.clone(),
            text.clone(),
        );
        #[cfg(test)]
        let recovery_progress = recovery_changed.clone();
        spawn_session_task(stop, async move {
            let _dispatcher = dispatcher;
            let out = ot;
            // Advance membership with the corresponding FIFO envelope, not
            // with the transport task's possibly newer read position.
            let mut last_neighbors = Vec::new();
            // Reassembles incoming chunk frames into whole messages.
            let mut assembler = riftpipe_core::sync::MeshAssembler::new();
            // Peers seen on this board (persisted, so a reload re-dials them) and
            // the backoff schedule for re-dialing after total neighbor loss.
            let mut book = load_peer_book(&topic);
            let mut rejoin = Rejoin::new();
            rejoin.on_neighbors(0, js_sys::Date::now() as u64);
            let mut ticks = gloo_timers::future::IntervalStream::new(1_000).fuse();
            // Connection status for `status()` / `meshStatus()`: `ever` turns a
            // total neighbor loss into "reconnecting" rather than "waiting";
            // `online` (navigator.onLine, kept live by the online/offline
            // listeners) gates the backoff rejoin and distinguishes "offline".
            let mut ever = false;
            let mut online = navigator_online();
            publish_status(&st, link_state(0, false, online), 0);
            // Anti-entropy: when to send our `Hello` digest to direct neighbors
            // (see `core::antientropy`). Losses we can see (gossip `Lagged`, an
            // evicted partial message, a shed queued message) force a round.
            let mut ae = AntiEntropy::new(
                js_sys::Date::now() as u64,
                (js_sys::Math::random() * 9_007_199_254_740_992.0) as u64,
            );
            let mut ae_ticks = gloo_timers::future::IntervalStream::new(AE_TICK_MS as u32).fuse();
            let mut lagged = 0u64;
            let mut last_lag_ms = f64::NEG_INFINITY;
            let (mut seen_evictions, mut seen_shed) = (0u64, 0u64);
            let publish_stats = |ae: &AntiEntropy, lagged: u64, evictions: u64, q: &OutQueue| {
                ms.set(MeshStats {
                    ae: ae.stats(),
                    lagged,
                    evictions,
                    shed: q.shed(),
                    coalesced: q.coalesced(),
                    queued: q.len(),
                });
            };
            enum Wake {
                Tick,
                Ae,
                Net(Option<bool>),
                Ev(Option<IngressEvent>),
            }
            let mut fifo_turn = None;
            while lane.dispatcher_alive() {
                if let Some(used_lock) = fifo_turn.take() {
                    turns.finish_fifo_turn(used_lock).await;
                    if !lane.dispatcher_alive() { break; }
                }
                let wake = futures_util::select! {
                    _ = ticks.next() => Wake::Tick,
                    _ = ae_ticks.next() => Wake::Ae,
                    n = net_rx.next() => Wake::Net(n),
                    ev = inbox.next().fuse() => Wake::Ev(ev),
                };
                let IngressEvent { event, neighbors } = match wake {
                    Wake::Tick => {
                        let now = js_sys::Date::now() as u64;
                        if online && rejoin.due(now) {
                            if let Some(r) = &rendezvous {
                                r.want_peers();
                            }
                            let targets: Vec<EndpointId> =
                                rejoin_targets(bootstrap.map(|b| *b.as_bytes()), &book, my_id)
                                    .iter()
                                    .filter_map(|b| EndpointId::from_bytes(b).ok())
                                    .collect();
                            if !targets.is_empty() {
                                if let Err(e) = snd.join_peers(targets).await {
                                    web_sys::console::warn_1(
                                        &format!("[mesh] re-join failed: {e}").into(),
                                    );
                                }
                            }
                        }
                        continue;
                    }
                    // Anti-entropy: note losses, then maybe send our Hello digest
                    // to direct neighbors (they reply with what we lack, or pull back).
                    Wake::Ae => {
                        let now = js_sys::Date::now() as u64;
                        let ev = assembler.evictions();
                        if ev != seen_evictions {
                            web_sys::console::info_1(
                                &format!(
                                    "[mesh] dropped {} partial message(s) — anti-entropy will repair",
                                    ev - seen_evictions
                                )
                                .into(),
                            );
                            seen_evictions = ev;
                            ae.on_loss(now);
                        }
                        let shed = out.q.borrow().shed();
                        if shed != seen_shed {
                            web_sys::console::info_1(
                                &format!(
                                    "[mesh] outbound queue over budget — shed {} message(s); anti-entropy will repair",
                                    shed - seen_shed
                                )
                                .into(),
                            );
                            seen_shed = shed;
                            ae.on_loss(now);
                        }
                        let gen = sy.borrow().generation();
                        note_recovery_progress(&recovery_changed, &mut ae, now);
                        if let Some(scope) = ae.poll(now, gen, &last_neighbors) {
                            let result = lane.clone().process(LaneOwner::Dispatcher, TrustAction::Refresh, None, None, Publish::Hello(scope)).await;
                            if !lane.dispatcher_alive() { break; }
                            if result.is_err() { ae.on_loss(now); }
                        }
                        publish_stats(&ae, lagged, seen_evictions, &out.q.borrow());
                        continue;
                    }
                    Wake::Net(Some(on)) => {
                        online = on;
                        if on {
                            rejoin.on_online(js_sys::Date::now() as u64);
                        }
                        let n = last_neighbors.len();
                        emit_status(&st, link_state(n, ever, online), n);
                        continue;
                    }
                    Wake::Net(None) => continue,
                    Wake::Ev(Some(item)) => {
                        fifo_turn = turns.dequeue().then_some(false);
                        item
                    }
                    Wake::Ev(None) => break,
                };
                if let Some(snapshot) = neighbors { last_neighbors = snapshot; }
                match event {
                    Event::Received(m) => {
                        let from = *m.delivered_from.as_bytes();
                        let direct = m.scope.is_direct();
                        let from_host = direct && bootstrap == Some(m.delivered_from);
                        // Open the sealed frame (an outsider's or a corrupt frame
                        // won't decrypt — drop it). Then plain frames pass through
                        // and chunk frames buffer until whole.
                        let Some(plain) = cph.open(&m.content) else { continue };
                        let Some(gm) = assembler.feed(&plain) else { continue };
                        match gm {
                            MeshMsg::Presence { id, neighbors } => {
                                if id != my_id {
                                    if book.note(id, my_id) {
                                        persist_peer_book(&book);
                                    }
                                    let now = js_sys::Date::now() as u64;
                                    if let Some(p) = vs.borrow_mut().on_presence(id, now) {
                                        report_mismatch(&p);
                                    }
                                }
                                if lane.dispatcher_alive() {
                                    rt.borrow_mut().insert(id, neighbors);
                                }
                            }
                            MeshMsg::Version { id, proto } => {
                                if id != my_id {
                                    if let Some(p) = vs.borrow_mut().on_version(id, proto) {
                                        report_mismatch(&p);
                                    }
                                }
                            }
                            // feed() never yields a Chunk (it refuses nesting).
                            MeshMsg::Chunk { .. } => {}
                            // Data messages (Trust / Request / Epoch / Sealed /
                            // Sync / SignedSync) — auth decides: auth state is
                            // ingested; a write is opened (if sealed), verified
                            // and, if accepted, applied. Whatever auth wants
                            // broadcast goes to the whole swarm; replies are
                            // signed (and sealed) on the way back out. Sends only
                            // queue (no `.await`), so no borrow spans one.
                            other => {
                                let (action, other) = match other {
                                    MeshMsg::Trust(e) => (TrustAction::Receive(e), None),
                                    other => (TrustAction::Refresh, Some(other)),
                                };
                                if let Some(used_lock) = &mut fifo_turn { *used_lock = true; }
                                let Ok((_, hellos)) = lane.clone().process(LaneOwner::Dispatcher, action, other, direct.then_some(from), Publish::None).await else {
                                    if lane.dispatcher_alive() && from_host { lane.forget_host_hello(); }
                                    continue;
                                };
                                for hello in hellos {
                                    if !lane.dispatcher_alive() { break; }
                                    let cmp = match hello {
                                        DirectHello::Writer { comparison, inventory } => {
                                            if from_host {
                                                lane.remember_host_hello(inventory, comparison);
                                            }
                                            comparison
                                        }
                                        DirectHello::Reader(cmp) => Some(cmp),
                                    };
                                    if !lane.dispatcher_alive() { break; }
                                    if let Some(cmp) = cmp {
                                        ae.on_hello(js_sys::Date::now() as u64, from, cmp);
                                    }
                                }
                            }
                        }
                    }
                    Event::NeighborUp(id) => {
                        if let Some(used_lock) = &mut fifo_turn { *used_lock = true; }
                        let _ = lane.clone().process(LaneOwner::Dispatcher, TrustAction::Refresh, None, None, Publish::Neighbor(my_id)).await;
                        if !lane.dispatcher_alive() { break; }
                        ae.on_neighbor_up(js_sys::Date::now() as u64, *id.as_bytes());
                        let list = last_neighbors.clone();
                        *nb.borrow_mut() = list.iter().copied().collect();
                        rt.borrow_mut().insert(my_id, list.clone());
                        let n = list.len();
                        out.swarm(&MeshMsg::Presence { id: my_id, neighbors: list });
                        if book.note(*id.as_bytes(), my_id) {
                            persist_peer_book(&book);
                        }
                        rejoin.on_neighbors(n, js_sys::Date::now() as u64);
                        ever = true;
                        emit_status(&st, link_state(n, ever, online), n);
                    }
                    Event::NeighborDown(_) => {
                        let ours = riftpipe_core::sync::PROTOCOL_VERSION;
                        out.swarm(&MeshMsg::Version { id: my_id, proto: ours });
                        let list = last_neighbors.clone();
                        *nb.borrow_mut() = list.iter().copied().collect();
                        // Total neighbor loss: hyparview refills only from its
                        // passive view — it never re-dials the bootstrap or the
                        // peers we remember. The tick arm retries with backoff.
                        rejoin.on_neighbors(list.len(), js_sys::Date::now() as u64);
                        emit_status(&st, link_state(list.len(), ever, online), list.len());
                        if !lane.dispatcher_alive() { break; }
                        rt.borrow_mut().insert(my_id, list.clone());
                        out.swarm(&MeshMsg::Presence { id: my_id, neighbors: list });
                    }
                    Event::Lagged => {
                        lagged += 1;
                        let now_ms = js_sys::Date::now();
                        if now_ms - last_lag_ms >= 10_000.0 {
                            web_sys::console::warn_1(
                                &"[mesh] receiver lagged — gossip dropped messages; anti-entropy will repair".into(),
                            );
                            last_lag_ms = now_ms;
                        }
                        ae.on_loss(now_ms as u64);
                        publish_stats(&ae, lagged, seen_evictions, &out.q.borrow());
                    }
                    // `Event` is non_exhaustive; a future variant carries nothing we act on.
                    _ => {}
                }
            }
        });

        // Grace expiry for announcement-less (pre-versioning) peers: a quiet
        // mesh may only ever see ONE presence from an old peer.
        let vs = versions.clone();
        let live = dispatcher_live.clone();
        spawn_session_task(worker_stop, async move {
            loop {
                TimeoutFuture::new(5_000).await;
                let expired = vs.borrow_mut().tick(js_sys::Date::now() as u64);
                for p in expired {
                    if !live.get() { return; }
                    report_mismatch(&p);
                }
            }
        });

        // Sibling tabs on this board persist claims/grants/revokes/epochs to
        // localStorage; their `storage` events feed them in here. Weak refs:
        // the listener must not keep a torn-down sync alive.
        let storage = StorageListener::add(move |ev: web_sys::StorageEvent| {
            let Some(key) = ev.key() else { return };
            if key != trust_store_key(&topic) && key != epoch_store_key(&topic) { return; }
            wake_recovery();
        });

        GossipTreeSync {
            syncer,
            topic,
            out,
            stats,
            neighbors,
            routing,
            versions,
            auth,
            session,
            dispatcher_live,
            #[cfg(test)]
            recovery_changed: recovery_progress,
            _late_lease: late_lease,
            text,
            _recovery_wake: recovery_wake,
            _storage: storage,
            _node: node,
            _stop: stop_tx,
            status,
            _online,
            _offline,
        }
    }

    pub fn push_text(&self, path: &str, content: &str) {
        let (lane, path, content) = (self.text.clone(), path.to_owned(), content.to_owned());
        wasm_bindgen_futures::spawn_local(async move {
            let _ = lane.produce(path, TextInput::Save(content)).await;
        });
    }

    /// A local `.png` write: its changed tiles, swarm-wide, one message per ~1 MiB patch. A
    /// stale copy (it predates tiles a peer's merge replaced) keeps those tiles, and the merged
    /// image is written back over it. `false` (nothing ships) if the bytes aren't a decodable
    /// PNG.
    pub fn push_image(&self, path: &str, bytes: &[u8]) -> bool {
        let out = self.syncer.borrow_mut().local_image_outcome(path, bytes);
        crate::opfs::land_local_image(self.topic, path, !out.undecodable, out.write_back.clone());
        if !out.msgs.is_empty() || out.write_back.is_some() {
            save_local_record(self.topic, &self.syncer, path, out.write_back.as_deref().unwrap_or(bytes));
        }
        for msg in out.msgs {
            let mm = self.auth.borrow().sign(msg);
            if let Some(mm) = mm {
                self.out.swarm(&mm);
            }
        }
        !out.undecodable
    }

    pub fn push_lww(&self, path: &str, bytes: &[u8]) {
        let now = js_sys::Date::now() as u64;
        let msg = self.syncer.borrow_mut().local_lww(path, bytes.to_vec(), now);
        save_local_record(self.topic, &self.syncer, path, bytes);
        // A queued, unsent LWW update for this path is superseded by this one.
        let key = coalesce_key(&msg);
        let mm = self.auth.borrow().sign(msg);
        if let Some(mm) = mm {
            self.out.push(Scope::Swarm, key, &mm);
        }
    }

    /// Append `payload` to the `.wal` log `path` as one frame: rewrite the file from the
    /// frames and broadcast the frame swarm-wide. `true` iff it was framed AND sent live;
    /// `false` if it isn't a valid append, or if we can't sign here yet (a claimed board we
    /// aren't authorized on: the frame is kept and goes out with a later catch-up).
    pub fn push_wal(&self, path: &str, payload: &str) -> bool {
        let msg = self.syncer.borrow_mut().local_wal(path, &[payload]);
        let Some(msg) = msg else { return false };
        self.queue_wal_file(path);
        let mm = self.auth.borrow().sign(msg);
        match mm {
            Some(mm) => {
                self.out.swarm(&mm);
                true
            }
            None => false,
        }
    }

    /// The app wrote the `.wal` file `path` as `text` (a snapshot): frame its raw lines,
    /// rewrite the file if that changed it, and broadcast any new frames.
    pub fn push_wal_snapshot(&self, path: &str, text: &str) {
        let (rewrite, out) = self.observe_wal(path, text);
        if rewrite {
            let p = path.to_string();
            crate::opfs::queue_merged_file(self.topic, path.into(), out.into_bytes(), move || {
                crate::tree_sync::dispatch_file_changed(&p)
            });
        }
    }

    /// Observe `.wal` file `path`'s current `text`: broadcast any new frames (raw lines just
    /// framed) and return `(rewrite, the text the file should hold)`.
    pub fn observe_wal(&self, path: &str, text: &str) -> (bool, String) {
        let obs = self.syncer.borrow_mut().wal_observe(path, text);
        if let Some(msg) = obs.msg {
            let mm = self.auth.borrow().sign(msg);
            if let Some(mm) = mm {
                self.out.swarm(&mm);
            }
        }
        (obs.rewrite, obs.text)
    }

    /// Queue `path`'s `.wal` file as the syncer's frames in agreed order.
    fn queue_wal_file(&self, path: &str) {
        let text = self.syncer.borrow().wal_text(path).unwrap_or_default();
        let p = path.to_string();
        crate::opfs::queue_merged_file(self.topic, path.into(), text.into_bytes(), move || {
            crate::tree_sync::dispatch_file_changed(&p)
        });
    }

    /// Tombstone `path` (the app already removed the file) and broadcast its `Delete`
    /// swarm-wide, like any local edit.
    pub fn push_delete(&self, path: &str) {
        if riftpipe_core::sync::is_text_path(path) {
            let (lane, path) = (self.text.clone(), path.to_owned());
            wasm_bindgen_futures::spawn_local(async move {
                let _ = lane.produce(path, TextInput::Remove).await;
            });
        } else {
            let msg = self.syncer.borrow_mut().local_delete(path);
            let Some(msg) = msg else { return };
            let key = coalesce_key(&msg);
            save_local_delete_record(self.topic, &self.syncer, path);
            if let Some(mm) = self.auth.borrow().sign(msg) { self.out.push(Scope::Swarm, key, &mm); }
        }
    }

    /// Ask to become a writer on a locked board — broadcast a join request
    /// signed with display name `name`, so the owner sees it and can approve.
    /// `false` when there's nothing to ask (open board, or already authorized).
    pub fn request_access(&self, name: &str) -> bool {
        match self.auth.borrow_mut().request_access(name) {
            Some(m) => {
                self.out.swarm(&m);
                true
            }
            None => false,
        }
    }

    /// Pending access requests awaiting our approval, as a JSON array of
    /// `{device, name, safety}` — what the owner's "someone asked" inbox renders.
    pub fn pending_requests(&self) -> String {
        let a = self.auth.borrow();
        let items: Vec<serde_json::Value> = a
            .pending()
            .iter()
            .map(|r| {
                serde_json::json!({
                    "device": hex32(&r.device_id),
                    "name": r.name,
                    "safety": r.safety_code(),
                })
            })
            .collect();
        serde_json::to_string(&items).unwrap_or_else(|_| "[]".into())
    }

    /// Authorized devices as a JSON array of `{device, role, founder, me}`
    /// (`role` is `"admin"` or `"member"`) — the owner's members list.
    pub fn members(&self) -> String {
        let a = self.auth.borrow();
        let founder = a.trust.founder();
        let me = a.my_id();
        let items: Vec<serde_json::Value> = a
            .members()
            .into_iter()
            .map(|(device, role)| {
                serde_json::json!({
                    "device": hex32(&device),
                    "role": match role { Role::Admin => "admin", Role::Member => "member" },
                    "founder": founder == Some(device),
                    "me": device == me,
                })
            })
            .collect();
        serde_json::to_string(&items).unwrap_or_else(|_| "[]".into())
    }

    /// JSON snapshot for the UI: `{locked, device, authorized, isAuthor, author,
    /// requested, myRequest, canRead, canWrite, access, epoch, isAdmin, passkeys, passkeyHere}` —
    /// `requested` is true once we've asked and are still waiting, and `myRequest` is then
    /// `{name, safety}` (the signed name and the safety code the owner sees; else null); `canRead` is false
    /// on a Restricted board until this device is wrapped into the latest epoch (or
    /// after it was removed); `access` is the general-access dial (`"restricted"`,
    /// `"viewer"` or `"editor"`); `canWrite` is whether our edits go out (false for a
    /// non-member on a Viewer or Restricted board); `epoch` is the latest epoch seq we hold (0 = none); `passkeys` is
    /// how many registered passkeys can link a device from this page's relying
    /// party (hostname; their registrant still an Admin); `passkeyHere` is
    /// `passkeys > 0`.
    pub fn auth_state(&self) -> String {
        let a = self.auth.borrow();
        let host = web_sys::window().and_then(|w| w.location().hostname().ok()).unwrap_or_default();
        serde_json::json!({
            "locked": a.locked(),
            "device": hex32(&a.my_id()),
            "authorized": a.authorized(),
            "isAuthor": a.is_author(),
            "author": a.trust.founder().map(|f| hex32(&f)).unwrap_or_default(),
            "requested": a.my_request.is_some(),
            "myRequest": a.my_request.as_ref().map(|r| serde_json::json!({ "name": r.name, "safety": r.safety_code() })),
            "canRead": a.can_read(),
            "canWrite": a.can_write(),
            "access": a.mode().as_str(),
            "epoch": a.epochs.latest_held_seq().unwrap_or(0),
            "isAdmin": a.is_admin(),
            "passkeys": a.passkeys_for(&host).len(),
            "passkeyHere": !a.passkeys_for(&host).is_empty(),
        })
        .to_string()
    }

    /// Direct neighbors in the swarm (this peer's connected peers), as hex ids.
    pub fn peers(&self) -> Vec<String> {
        self.neighbors.borrow().iter().map(hex32).collect()
    }

    /// Protocol-version status as JSON: our version, every peer's known (or
    /// deduced-v0) version, and the mismatched subset.
    pub fn protocol_status(&self) -> String {
        let vs = self.versions.borrow();
        let peers: std::collections::BTreeMap<String, u32> =
            vs.peers().into_iter().map(|p| (hex32(&p.id), p.proto)).collect();
        let mismatched: Vec<String> = vs.mismatched().iter().map(|p| hex32(&p.id)).collect();
        serde_json::json!({
            "ours": riftpipe_core::sync::PROTOCOL_VERSION,
            "peers": peers,
            "mismatched": mismatched,
        })
        .to_string()
    }

    /// The gossiped routing map: `id -> [neighbor ids]` across the whole mesh.
    pub fn routing_map(&self) -> std::collections::BTreeMap<String, Vec<String>> {
        self.routing
            .borrow()
            .iter()
            .map(|(k, v)| (hex32(k), v.iter().map(hex32).collect()))
            .collect()
    }

    /// Live connection status, as JSON `{"state":…,"peers":n}` (see [`status_json`]).
    pub fn status(&self) -> String {
        let (s, n) = *self.status.borrow();
        status_json(s, n)
    }

    /// Anti-entropy + outbound-queue counters as JSON (diagnostics; see
    /// [`MeshStats`]), as of the receive task's last anti-entropy tick.
    pub fn stats_json(&self) -> String {
        let s = self.stats.get();
        serde_json::json!({
            "aeSent": s.ae.sent,
            "aeSkipped": s.ae.skipped,
            "aeResets": s.ae.resets,
            "losses": s.ae.losses,
            "lagged": s.lagged,
            "evictions": s.evictions,
            "shed": s.shed,
            "coalesced": s.coalesced,
            "queued": s.queued,
        })
        .to_string()
    }
}

impl Drop for GossipTreeSync {
    fn drop(&mut self) {
        self.dispatcher_live.set(false);
    }
}

fn hex32(b: &[u8; 32]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

thread_local! {
    /// The active gossip tree sync, if the app is on the mesh transport.
    static GOSSIP: std::cell::RefCell<Option<GossipTreeSync>> = const { std::cell::RefCell::new(None) };
}

/// Install the active gossip sync (replacing any prior one).
pub(crate) fn set_active(bs: GossipTreeSync) {
    GOSSIP.with(|c| *c.borrow_mut() = Some(bs));
}

/// Tear down the active sync: its receive task stops and the topic is left. The
/// page's `Node` (endpoint) stays bound for the next board.
pub(crate) fn clear_active() {
    let old = GOSSIP.with(|c| c.borrow_mut().take());
    if let Some(old) = old {
        old.text.set_catch_up_held(false);
        drop(old);
        dispatch_mesh_event("riftpipe:mesh-status", IDLE_STATUS);
    }
}

/// Whether a gossip sync is active (for any board).
pub(crate) fn is_active() -> bool {
    GOSSIP.with(|c| c.borrow().is_some())
}

/// Route a text push to the mesh if active; `true` if it was handled.
pub(crate) fn try_push_text(path: &str, content: &str) -> bool {
    GOSSIP.with(|c| match c.borrow().as_ref() {
        Some(bs) => {
            bs.push_text(path, content);
            true
        }
        None => false,
    })
}

/// Route an image push to the mesh if active: `Some(decodable)` if it was handled.
pub(crate) fn try_push_image(path: &str, bytes: &[u8]) -> Option<bool> {
    GOSSIP.with(|c| c.borrow().as_ref().map(|bs| bs.push_image(path, bytes)))
}

/// Route a structural push to the mesh if active; `true` if it was handled.
pub(crate) fn try_push_lww(path: &str, bytes: &[u8]) -> bool {
    GOSSIP.with(|c| match c.borrow().as_ref() {
        Some(bs) => {
            bs.push_lww(path, bytes);
            true
        }
        None => false,
    })
}

/// Route a delete push to the mesh if active; `true` if it was handled.
pub(crate) fn try_push_delete(path: &str) -> bool {
    GOSSIP.with(|c| match c.borrow().as_ref() {
        Some(bs) => {
            bs.push_delete(path);
            true
        }
        None => false,
    })
}

/// Route a `.wal` append to the mesh if active: `Some(framed)`, or `None` if no mesh sync.
pub(crate) fn try_push_wal(path: &str, payload: &str) -> Option<bool> {
    GOSSIP.with(|c| c.borrow().as_ref().map(|bs| bs.push_wal(path, payload)))
}

/// Route a `.wal` snapshot (the app wrote the file) to the mesh if active; `true` if handled.
pub(crate) fn try_push_wal_snapshot(path: &str, text: &str) -> bool {
    GOSSIP.with(|c| match c.borrow().as_ref() {
        Some(bs) => {
            bs.push_wal_snapshot(path, text);
            true
        }
        None => false,
    })
}

/// Observe board `topic`'s `.wal` file `path` (current `text`) against the active mesh sync —
/// see [`GossipTreeSync::observe_wal`]; `None` if no mesh sync is active for that board.
pub(crate) fn try_observe_wal(topic: [u8; 32], path: &str, text: &str) -> Option<(bool, String)> {
    GOSSIP.with(|c| c.borrow().as_ref().filter(|bs| bs.topic == topic).map(|bs| bs.observe_wal(path, text)))
}

/// The active mesh sync's agreed frames of `.wal` log `path` on board `topic`; `None` if no
/// mesh sync is active for that board.
pub(crate) fn try_wal_entries(topic: [u8; 32], path: &str) -> Option<Vec<riftpipe_core::wal::Frame>> {
    GOSSIP.with(|c| {
        c.borrow()
            .as_ref()
            .filter(|bs| bs.topic == topic)
            .map(|bs| bs.syncer.borrow().wal_entries(path))
    })
}

/// Whether the active mesh sync holds a tombstone for `path` on board `topic`; `None` if no mesh
/// sync is active for that board.
pub(crate) fn try_is_tombstoned(topic: [u8; 32], path: &str) -> Option<bool> {
    GOSSIP.with(|c| {
        c.borrow().as_ref().filter(|bs| bs.topic == topic).map(|bs| bs.syncer.borrow().is_tombstoned(path))
    })
}

/// The blake3 of the bytes the active mesh sync holds for `path` on board `topic` (`Some(None)`:
/// it holds nothing for the path); `None` if no mesh sync is active for that board.
pub(crate) fn try_held_disk(topic: [u8; 32], path: &str) -> Option<Option<[u8; 32]>> {
    GOSSIP.with(|c| {
        c.borrow().as_ref().filter(|bs| bs.topic == topic).map(|bs| bs.syncer.borrow().durable(path).map(|d| d.disk))
    })
}

pub(crate) fn active_session() -> Weak<()> {
    GOSSIP.with(|c| c.borrow().as_ref().map(|bs| Rc::downgrade(&bs.session)).unwrap_or_default())
}

async fn active_trust(session: Weak<()>, action: TrustAction) -> Result<bool, JsValue> {
    let captured = GOSSIP.with(|c| c.borrow().as_ref().filter(|bs| session.ptr_eq(&Rc::downgrade(&bs.session)))
        .map(|bs| bs.text.clone()));
    let Some(text) = captured else { return Ok(false) };
    let public_error = if matches!(action, TrustAction::Revoke(_)) { SAVE_REVOKE_ERROR } else { SAVE_AUTH_ERROR };
    text.process(LaneOwner::Board, action, None, None, Publish::None).await.map(|(ok, _)| ok).map_err(|e| {
        web_sys::console::warn_1(&e);
        storage_error(public_error)
    })
}

pub(crate) async fn try_produce_text(topic: [u8; 32], path: String, input: TextInput) -> Option<Result<bool, JsValue>> {
    let lane = GOSSIP.with(|c| c.borrow().as_ref().filter(|bs| bs.topic == topic).map(|bs| bs.text.clone()))?;
    Some(lane.produce(path, input).await)
}

pub(crate) async fn active_lock() -> Result<bool, JsValue> {
    active_trust(active_session(), TrustAction::Claim).await
}

pub(crate) async fn active_grant(device: [u8; 32]) -> Result<bool, JsValue> {
    active_trust(active_session(), TrustAction::Grant(device)).await
}

pub(crate) async fn active_set_access(mode: AccessMode) -> Result<bool, JsValue> {
    active_trust(active_session(), TrustAction::Access(mode)).await
}

pub(crate) async fn active_revoke(device: [u8; 32]) -> Result<bool, JsValue> {
    active_trust(active_session(), TrustAction::Revoke(device)).await
}

/// Authorized devices on the active board (JSON array).
pub(crate) fn active_members() -> String {
    GOSSIP.with(|c| c.borrow().as_ref().map(|bs| bs.members()).unwrap_or_else(|| "[]".into()))
}

/// Ask for write access on the active (locked) board.
pub(crate) fn active_request_access(name: &str) -> bool {
    GOSSIP.with(|c| c.borrow().as_ref().map(|bs| bs.request_access(name)).unwrap_or(false))
}

/// Pending access requests on the active board (JSON array).
pub(crate) fn active_pending_requests() -> String {
    GOSSIP.with(|c| c.borrow().as_ref().map(|bs| bs.pending_requests()).unwrap_or_else(|| "[]".into()))
}

/// "Claim with passkey" on the active board: claims it if unclaimed, then
/// registers `cred`. `false` when not connected.
pub(crate) async fn active_claim_with_passkey(session: Weak<()>, cred: PasskeyCredential) -> Result<bool, JsValue> {
    active_trust(session, TrustAction::ClaimPasskey(cred)).await
}

/// What a passkey-link ceremony needs on the active board for relying party
/// `rp_id`. `None` when not connected.
pub(crate) fn active_passkey_link_ask(rp_id: &str) -> Option<([u8; 32], [u8; 16], Vec<PasskeyCredential>)> {
    GOSSIP.with(|c| c.borrow().as_ref().and_then(|bs| bs.auth.borrow().passkey_link_ask(rp_id)))
}

/// Join the active board with a passkey assertion. `false` when not connected.
pub(crate) async fn active_link_by_passkey(session: Weak<()>, cred_id: Vec<u8>, nonce: [u8; 16], assertion: PasskeyAssertion) -> Result<bool, JsValue> {
    active_trust(session, TrustAction::LinkPasskey { cred_id, nonce, assertion }).await
}

/// Auth state of the active board (JSON), or a safe default when not connected.
pub(crate) fn active_auth_state() -> String {
    GOSSIP.with(|c| {
        c.borrow().as_ref().map(|bs| bs.auth_state()).unwrap_or_else(|| {
            r#"{"locked":false,"device":"","authorized":false,"isAuthor":false,"author":"","requested":false,"canRead":true,"canWrite":true,"access":"editor","epoch":0,"isAdmin":false,"passkeys":0,"passkeyHere":false}"#.into()
        })
    })
}

/// Debug: this peer's direct neighbors in the mesh (hex ids), as a JSON array.
#[wasm_bindgen::prelude::wasm_bindgen(js_name = connectedPeers)]
pub fn connected_peers() -> String {
    GOSSIP.with(|c| {
        let peers = c.borrow().as_ref().map(|bs| bs.peers()).unwrap_or_default();
        serde_json::to_string(&peers).unwrap_or_else(|_| "[]".into())
    })
}

/// Live connection status for the active mesh, as JSON `{"state":…,"peers":n}`; state is
/// `idle` (no session) | `waiting` (never had a peer) | `connected` | `reconnecting` |
/// `offline`. Also fired as `riftpipe:mesh-status` on `window` whenever it changes.
#[wasm_bindgen::prelude::wasm_bindgen(js_name = meshStatus)]
pub fn mesh_status() -> String {
    GOSSIP.with(|c| c.borrow().as_ref().map(|bs| bs.status()).unwrap_or_else(|| IDLE_STATUS.into()))
}

/// The active topic once we have caught up to the ticket host's advertised state, or `undefined`.
/// Also announced once per session as `riftpipe:mesh-caught-up` with the topic as its detail.
#[wasm_bindgen::prelude::wasm_bindgen(js_name = meshCaughtUpTopic)]
pub fn mesh_caught_up_topic() -> Option<String> {
    GOSSIP.with(|c| {
        let sync = c.borrow();
        let sync = sync.as_ref()?;
        sync.text.caught_up().then(|| hex32(&sync.topic))
    })
}

/// The active topic when local text recovery is holding host catch-up.
#[wasm_bindgen::prelude::wasm_bindgen(js_name = meshCatchUpHeldTopic)]
pub fn mesh_catch_up_held_topic() -> Option<String> {
    GOSSIP.with(|c| {
        let sync = c.borrow();
        let sync = sync.as_ref()?;
        sync.text.catch_up_held().then(|| hex32(&sync.topic))
    })
}

/// Anti-entropy + outbound-queue counters for the active mesh, as JSON
/// `{"aeSent","aeSkipped","aeResets","losses","lagged","evictions","shed","coalesced","queued"}`
/// (diagnostics); `{}` with no active session.
#[wasm_bindgen::prelude::wasm_bindgen(js_name = meshStats)]
pub fn mesh_stats() -> String {
    GOSSIP.with(|c| c.borrow().as_ref().map(|bs| bs.stats_json()).unwrap_or_else(|| "{}".into()))
}

/// Protocol-version status for the active mesh, as JSON:
/// `{"ours":N,"peers":{"<hexid>":M,...},"mismatched":["<hexid>",...]}`.
/// (Apps can also just listen for the `riftpipe:protocol-mismatch`
/// CustomEvent on `window` instead of polling this.)
#[wasm_bindgen::prelude::wasm_bindgen(js_name = protocolStatus)]
pub fn protocol_status() -> String {
    GOSSIP.with(|c| {
        c.borrow()
            .as_ref()
            .map(|bs| bs.protocol_status())
            .unwrap_or_else(|| {
                format!(
                    r#"{{"ours":{},"peers":{{}},"mismatched":[]}}"#,
                    riftpipe_core::sync::PROTOCOL_VERSION,
                )
            })
    })
}

/// Debug: the gossiped routing map `id -> [neighbors]` across the mesh, as JSON.
#[wasm_bindgen::prelude::wasm_bindgen(js_name = routingMap)]
pub fn routing_map() -> String {
    GOSSIP.with(|c| {
        let map = c.borrow().as_ref().map(|bs| bs.routing_map()).unwrap_or_default();
        serde_json::to_string(&map).unwrap_or_else(|_| "{}".into())
    })
}

/// What we send when a neighbor comes up, in send order, each with its scope and
/// outbound-queue coalescing key:
/// - our protocol `Version` (swarm), BEFORE the `Presence` the caller sends after
///   — that ordering lets peers deduce "Presence but no Version = pre-versioning
///   peer";
/// - the trust log, then the epoch announces (swarm on a claimed board, any access
///   mode, else neighbors), then our whole (signed, sealed) tree (neighbors): gossip
///   is ephemeral, so a new neighbor learns the authorized set, the access setting,
///   any wrapped keys and the content from us. A lost content catch-up is repaired by
///   the Hello below and by anti-entropy; nothing repairs lost auth state on its own
///   (an Admin's `AuthResend` only answers a member that keeps asking), so on a
///   claimed board it goes swarm-wide like the Hello;
/// - our read request while approved but keyless (swarm): the admin may not be a
///   direct neighbor;
/// - a `Hello` (swarm), so the peers reply with what WE lack, such as gap edits
///   made while we were down. iroh-gossip emits NeighborUp only on the side that
///   sees a new active peer, and a neighbors-only Hello reaches only
///   plumtree-eager peers: after a restart both ends of an edge can hold each
///   other lazy, and the Hello would never arrive (see
///   `docs/planned/iroh-gossip-upstream.md`). One swarm flood per NeighborUp.
fn neighbor_up_catchup(au: &Auth, sy: &riftpipe_core::sync::Syncer, my_id: [u8; 32], blocked: impl Fn(&str) -> bool) -> Vec<(Scope, Option<String>, MeshMsg)> {
    let ours = riftpipe_core::sync::PROTOCOL_VERSION;
    let mut out = vec![(Scope::Swarm, None, MeshMsg::Version { id: my_id, proto: ours })];
    let auth_scope = if au.locked() { Scope::Swarm } else { Scope::Neighbors };
    out.extend(au.catchup().into_iter().map(|m| (auth_scope, None, m)));
    out.extend(au.read_request().map(|r| (Scope::Swarm, None, r)));
    out.extend(sy.hello().without_blocked_paths(&blocked).and_then(|hello| au.sign(hello)).map(|h| (Scope::Swarm, None, h)));
    for msg in sy.full_state().into_iter().filter_map(|m| m.without_blocked_paths(&blocked)) {
        let key = coalesce_key(&msg);
        out.extend(au.sign(msg).map(|m| (Scope::Neighbors, key, m)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use riftpipe_core::sync::Change;
    use wasm_bindgen_test::*;

    const BOARD_MD: &str = "# My Board\n\n- Backlog\n- Doing\n- Done\n";
    const BOARD_PATH: &str = "board.md";

    pub(super) fn inject_mesh_events(topic: [u8; 32]) -> futures_channel::mpsc::UnboundedSender<Event> {
        let (tx, rx) = futures_channel::mpsc::unbounded();
        EVENT_INJECTORS.with(|hooks| assert!(hooks.borrow_mut().insert(topic, rx).is_none()));
        tx
    }

    fn sealed_event(sealed: Vec<u8>, from: EndpointId) -> Event {
        serde_json::from_value(serde_json::json!({
            "Received": { "content": sealed, "scope": "Neighbors", "delivered_from": from }
        })).unwrap()
    }

    pub(super) fn inject_message(
        injector: &futures_channel::mpsc::UnboundedSender<Event>,
        secret: &[u8; 32],
        from: EndpointId,
        message: MeshMsg,
    ) {
        let cipher = riftpipe_core::crypto::MeshCipher::from_secret(secret);
        for frame in riftpipe_core::sync::encode_mesh_frames(&message) {
            injector.unbounded_send(sealed_event(cipher.seal(&frame), from)).unwrap();
        }
    }

    pub(super) fn inject_watched_message(
        inbox: &mpsc::UnboundedSender<Event>, secret: &[u8; 32], from: EndpointId, message: MeshMsg,
    ) -> oneshot::Receiver<()> {
        let topic = riftpipe_core::crypto::topic_from_secret(secret);
        let frames = riftpipe_core::sync::encode_mesh_frames(&message);
        assert_eq!(frames.len(), 1, "receipt fixture must fit one sealed frame");
        let sealed = riftpipe_core::crypto::MeshCipher::from_secret(secret).seal(&frames[0]);
        let (received, receipt) = oneshot::channel();
        INGRESS_RECEIPTS.with(|hooks| assert!(hooks.borrow_mut().insert(topic, (sealed.clone(), received)).is_none()));
        inbox.unbounded_send(sealed_event(sealed, from)).unwrap();
        receipt
    }

    #[wasm_bindgen_test]
    async fn recovery_web_ingress_saturation_caps_at_128() {
        let secret = riftpipe_core::crypto::generate_secret();
        let topic = riftpipe_core::crypto::topic_from_secret(&secret);
        let node = Node::bind(SecretKey::generate()).await.unwrap();
        let mesh = node.join(secret, None, &[]).await.unwrap();
        let from = SecretKey::generate().public();
        let injected = inject_mesh_events(topic);
        for id in 0..130u8 {
            injected.unbounded_send(sealed_event(vec![id], from)).unwrap();
        }
        let (sender, receiver, ..) = mesh.into_parts();
        let mut source = MeshEventSource::new(receiver, topic);
        let counts = Rc::new(IngressCounts::default());
        let (at_capacity, full) = oneshot::channel();
        source.observation = Some(IngressObservation { counts: counts.clone(), at_capacity: Some(at_capacity) });
        let (stop_tx, stop_rx) = oneshot::channel();
        let mut inbox = spawn_ingress(stop_rx.map(|_| ()).boxed_local().shared(), source, Rc::new(MeshLockTurns::default()));
        let ready = futures_util::future::select(full, TimeoutFuture::new(5_000)).await;
        assert!(matches!(ready, futures_util::future::Either::Left((Ok(()), _))), "ingress did not fill its 128 slots");
        TimeoutFuture::new(0).await;
        assert_eq!(counts.read.get(), 128, "ingress polled the source before reserving a slot");
        assert_eq!(counts.forwarded.get(), 128);
        stop_tx.send(()).unwrap();
        // Let the biased stop race finish before freeing any queued capacity.
        TimeoutFuture::new(0).await;
        let mut ids = Vec::new();
        while let Some(IngressEvent { event, neighbors }) = inbox.next().await {
            assert!(neighbors.is_none());
            let Event::Received(message) = event else { panic!("expected test frame"); };
            ids.push(message.content[0]);
        }
        assert_eq!(ids, (0..128).collect::<Vec<_>>());
        assert_eq!(counts.read.get(), 128);
        drop(sender);
    }

    #[wasm_bindgen_test]
    async fn recovery_web_receive_during_discovery() {
        use futures_util::future::{select, Either};
        use gloo_timers::future::TimeoutFuture;
        use riftpipe_core::{crypto::generate_secret, sync::Syncer};
        use text_recovery::{pause_retry_at, RetryPause};

        let secret = generate_secret();
        let topic = riftpipe_core::crypto::topic_from_secret(&secret);
        let node = Node::bind(SecretKey::generate()).await.unwrap();
        let host = SecretKey::generate().public();
        let mut mesh = node.join(secret, None, &[]).await.unwrap();
        mesh.bootstrap = Some(host);
        let inbox = inject_mesh_events(topic);
        let (entered, release) = pause_retry_at(topic, RetryPause::Discovery);
        let (merged, change) = futures_channel::oneshot::channel();
        let merged = RefCell::new(Some(merged));
        let sync = GossipTreeSync::new(mesh, Syncer::new("joiner"), Rc::new(move |change| {
            if matches!(&change, Change::Write { path, .. } if path == BOARD_PATH) {
                if let Some(tx) = merged.take() { let _ = tx.send(change); }
            }
        }), Auth::new(DeviceKey::generate(), topic));
        let mut peer = Syncer::new("ticket host");
        peer.local_text(BOARD_PATH, BOARD_MD).unwrap();
        entered.await.unwrap();
        let start = js_sys::Date::now();
        inject_message(&inbox, &secret, host, MeshMsg::Sync(peer.hello()));
        for reply in peer.current_path_reply(BOARD_PATH) {
            inject_message(&inbox, &secret, host, MeshMsg::Sync(reply));
        }
        let result = select(change, TimeoutFuture::new(500)).await;
        let elapsed = js_sys::Date::now() - start;
        if !matches!(result, Either::Left((Ok(_), _))) || elapsed >= 500.0 {
            drop(release);
            panic!("board.md must commit during parked discovery in <500 ms; elapsed {elapsed} ms");
        }
        assert_eq!(crate::opfs::read_text_path_checked(&topic, BOARD_PATH).await, Lookup::Found(BOARD_MD.into()));
        assert_eq!(crate::opfs::read_record_checked(&topic, BOARD_PATH).await, Lookup::Found(peer.durable(BOARD_PATH).unwrap()));
        assert!(sync.text.has_host_inventory(), "retain the admitted ticket-host inventory");
        drop(release);
    }

    #[wasm_bindgen_test]
    fn recovery_web_wake_coalesces_until_the_pending_signal_is_consumed() {
        let (wake, mut pending) = recovery_wake_signal();
        let other_source = wake.clone();
        wake();
        other_source();
        assert!(pending.try_recv().is_ok());
        assert!(pending.try_recv().is_err(), "only one recovery may be queued");

        // With the first signal consumed, recovery can await OPFS while both
        // producers request another pass. One follow-up covers both.
        other_source();
        wake();
        other_source();
        assert!(pending.try_recv().is_ok());
        assert!(pending.try_recv().is_err(), "only one follow-up may be queued");
    }

    /// The NeighborUp `Hello` goes swarm-wide (a neighbors-only one is lost on an
    /// edge both ends hold lazy); the full-state catch-up stays neighbors-only.
    #[wasm_bindgen_test]
    fn neighbor_up_hello_goes_swarm_wide() {
        let au = Auth::load(DeviceKey::from_seed(&[71; 32]), riftpipe_core::crypto::generate_secret());
        let mut sy = riftpipe_core::sync::Syncer::new("nu");
        sy.local_text("a.md", "alpha\n").expect("a local edit");
        let batch = neighbor_up_catchup(&au, &sy, [7; 32], |_| false);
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
        assert!(!content.is_empty(), "the tree goes out as catch-up");
        assert!(content.iter().all(|s| *s == Scope::Neighbors), "full state stays neighbors-only");
        assert!(matches!(batch[0], (Scope::Swarm, None, MeshMsg::Version { .. })), "Version first");
    }

    async fn sleep_ms(ms: u32) {
        gloo_timers::future::TimeoutFuture::new(ms).await;
    }

    /// `MeshMsg` isn't `Clone`: copy one through its wire encoding.
    fn dup(m: &MeshMsg) -> MeshMsg {
        postcard::from_bytes(&postcard::to_allocvec(m).unwrap()).unwrap()
    }

    /// Deliver every message `acc` wants broadcast to `to`, in order.
    fn deliver(acc: &Accepted, to: &mut Auth) {
        for m in &acc.send {
            to.accept(dup(m));
        }
    }

    /// Offline: the claim is persisted per board — claiming (persisting) another
    /// board doesn't overwrite it, so a reloaded owner's board stays locked
    /// (sealed) even with nobody else online. The legacy board-unscoped log only
    /// migrates into this browser's own hosted board.
    #[wasm_bindgen_test]
    fn claim_persists_per_board() {
        let topic_a = riftpipe_core::crypto::generate_secret();
        let topic_b = riftpipe_core::crypto::generate_secret();
        let mut a = Auth::load(DeviceKey::from_seed(&[31; 32]), topic_a);
        a.lock_as_author().expect("A claims board A");
        let mut b = Auth::load(DeviceKey::from_seed(&[32; 32]), topic_b);
        assert!(!b.locked(), "board A's claim doesn't leak onto board B");
        b.lock_as_author().expect("B claims board B");

        let a2 = Auth::load(DeviceKey::from_seed(&[31; 32]), topic_a);
        assert!(a2.locked() && a2.is_author(), "board A is still claimed after board B persisted");
        assert!(a2.can_read() && a2.epochs.latest_held_seq() == Some(1), "A re-opens its epoch key");

        // Legacy log: left alone on a foreign board; on our own hosted board,
        // dropped if someone else founded it (it could lock us out of our own
        // board), migrated only if we did.
        let store = local_storage().expect("localStorage");
        let other_founder = vec![DeviceKey::from_seed(&[33; 32]).genesis()];
        store_hex_postcard(LEGACY_TRUST_STORE_KEY, &other_founder);
        let foreign = Auth::load(DeviceKey::from_seed(&[34; 32]), riftpipe_core::crypto::generate_secret());
        assert!(!foreign.locked(), "legacy log must not migrate into a board we don't host");
        assert!(store.get_item(LEGACY_TRUST_STORE_KEY).unwrap().is_some(), "legacy log kept");

        let prior_secret = crate::secrets::get("riftpipe:board_secret");
        let own_secret = riftpipe_core::crypto::generate_secret();
        crate::tree_sync::persist_board_secret(&own_secret);
        let own = Auth::load(DeviceKey::from_seed(&[34; 32]), riftpipe_core::crypto::topic_from_secret(&own_secret));
        assert!(!own.locked(), "another founder's legacy log must not lock the host out of its own board");
        assert!(store.get_item(LEGACY_TRUST_STORE_KEY).unwrap().is_none(), "the foreign legacy log is dropped");

        let mine = vec![DeviceKey::from_seed(&[35; 32]).genesis()];
        store_hex_postcard(LEGACY_TRUST_STORE_KEY, &mine);
        let own_secret = riftpipe_core::crypto::generate_secret();
        crate::tree_sync::persist_board_secret(&own_secret);
        let own = Auth::load(DeviceKey::from_seed(&[35; 32]), riftpipe_core::crypto::topic_from_secret(&own_secret));
        assert!(own.locked() && own.is_author(), "our own legacy claim migrates into our hosted board");
        assert!(store.get_item(LEGACY_TRUST_STORE_KEY).unwrap().is_none(), "legacy key removed after migration");
        match prior_secret {
            Some(s) => crate::secrets::set("riftpipe:board_secret", &s),
            None => crate::secrets::remove("riftpipe:board_secret"),
        }
    }

    /// Offline: remembered peers are stored per board — another board's book is
    /// never dialed, and a book stored under the wrong board's key is ignored.
    #[wasm_bindgen_test]
    fn peer_book_persists_per_board() {
        let topic_a = riftpipe_core::crypto::generate_secret();
        let topic_b = riftpipe_core::crypto::generate_secret();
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

    /// Offline: a board known claimed only from its OPFS marker (localStorage —
    /// and so the trust log — lost) sends nothing in plaintext, accepts no
    /// unsealed writes, and can't be re-claimed, until the real log arrives.
    #[wasm_bindgen_test]
    fn claimed_hint_holds_writes_until_the_trust_log_arrives() {
        let topic = riftpipe_core::crypto::generate_secret();
        let mut fresh = Auth::load(DeviceKey::from_seed(&[41; 32]), topic);
        fresh.set_claimed_hint();
        assert!(fresh.locked() && !fresh.can_read(), "treated as claimed, no key yet");
        let lww = SyncMsg::Lww { path: "x".into(), version: 1, bytes: b"1".to_vec() };
        assert!(fresh.sign(lww).is_none(), "nothing goes out unsealed");
        let plain = MeshMsg::Sync(SyncMsg::Lww { path: "y".into(), version: 1, bytes: b"2".to_vec() });
        assert!(fresh.accept(plain).apply.is_empty(), "unsealed writes are dropped");
        assert!(fresh.lock_as_author().is_none(), "a known-claimed board can't be re-claimed");

        let mut owner = Auth::load(DeviceKey::from_seed(&[42; 32]), riftpipe_core::crypto::generate_secret());
        let acc = owner.lock_as_author().unwrap();
        assert!(owner.take_claim_to_mark(), "a fresh claim is marked once");
        assert!(!owner.take_claim_to_mark());
        deliver(&acc, &mut fresh);
        assert_eq!(fresh.trust.founder(), Some(owner.my_id()), "the real log takes over");
        assert!(!fresh.take_claim_to_mark(), "already marked (the hint came from the marker)");
    }

    /// A tab opened before a sibling tab claimed the board picks the claim (and
    /// the epoch) up from the sibling's `storage` events and stops sending
    /// plaintext at once.
    #[wasm_bindgen_test]
    fn sibling_tab_claim_arrives_via_storage() {
        let topic = riftpipe_core::crypto::generate_secret();
        let mut early = Auth::load(DeviceKey::from_seed(&[61; 32]), topic);
        let lww = |p: &str| SyncMsg::Lww { path: p.into(), version: 1, bytes: b"1".to_vec() };
        assert!(matches!(early.sign(lww("a")), Some(MeshMsg::Sync(_))), "open board: plain Sync");

        let mut claimer = Auth::load(DeviceKey::from_seed(&[61; 32]), topic);
        claimer.lock_as_author().unwrap();
        let store = local_storage().unwrap();
        let (tk, ek) = (trust_store_key(&topic), epoch_store_key(&topic));

        let acc = early.sync_from_storage(&tk, &store.get_item(&tk).unwrap().unwrap());
        assert!(early.locked() && early.is_author(), "the sibling's claim arrived");
        assert!(acc.send.is_empty(), "no duplicate epoch minted: the sibling's was taken first");
        assert_eq!(early.epochs.announces().len(), claimer.epochs.announces().len());
        assert!(matches!(early.sign(lww("b")), Some(MeshMsg::Sealed(_))), "sealed from now on");
        let again = early.sync_from_storage(&ek, &store.get_item(&ek).unwrap().unwrap());
        assert!(again.send.is_empty() && again.apply.is_empty(), "the epochs event is idempotent");
        assert!(early.sync_from_storage("riftpipe:unrelated", "00").send.is_empty());
    }

    /// Two tabs on one board persist through a read-union-write: neither tab's
    /// write rolls back an entry or announce only the other has seen.
    #[wasm_bindgen_test]
    fn two_tabs_persist_the_union() {
        let topic = riftpipe_core::crypto::generate_secret();
        let mut tab1 = Auth::load(DeviceKey::from_seed(&[51; 32]), topic);
        tab1.lock_as_author().unwrap();
        let mut tab2 = Auth::load(DeviceKey::from_seed(&[51; 32]), topic);
        assert!(tab2.is_author(), "tab 2 loaded the claim");
        let (x, y) = ([52; 32], [53; 32]);
        tab1.make_grant(x).unwrap();
        tab2.make_grant(y).unwrap(); // tab 2 never saw the grant of x
        tab1.make_revoke(x).unwrap();
        tab2.make_grant([54; 32]).unwrap(); // must not roll the revoke back

        let reloaded = Auth::load(DeviceKey::from_seed(&[51; 32]), topic);
        assert!(reloaded.trust.is_revoked(&x), "tab 1's revoke survived tab 2's later write");
        assert!(reloaded.trust.is_authorized(&y) && reloaded.trust.is_authorized(&[54; 32]));

        let stored = load_epochs(&topic);
        for a in tab1.epochs.announces().iter().chain(tab2.epochs.announces()) {
            assert!(stored.iter().any(|s| s.sig == a.sig), "every tab's announce is persisted");
        }
    }

    /// Offline: a claimed board seals content under an epoch key that only
    /// approved devices hold, and removing a device rotates it out — it can't
    /// open anything sealed afterwards while the remaining member still can.
    /// On a claimed (restricted) board the NeighborUp auth catch-up goes
    /// swarm-wide: nothing else repairs lost auth state.
    #[wasm_bindgen_test]
    fn neighbor_up_auth_catchup_is_swarm_wide_on_a_claimed_board() {
        let mut a = Auth::load(DeviceKey::from_seed(&[72; 32]), riftpipe_core::crypto::generate_secret());
        a.lock_as_author().expect("unclaimed board locks");
        let sy = riftpipe_core::sync::Syncer::new("nu");
        let batch = neighbor_up_catchup(&a, &sy, [7; 32], |_| false);
        let auth: Vec<Scope> = batch
            .iter()
            .filter(|(_, _, m)| matches!(m, MeshMsg::Trust(_) | MeshMsg::Epoch(_)))
            .map(|(s, _, _)| *s)
            .collect();
        assert!(auth.len() >= 2, "genesis + epoch 1: {auth:?}");
        assert!(auth.iter().all(|s| *s == Scope::Swarm), "{auth:?}");

        // A Viewer board too: a link-holder that missed it would never learn it's view-only.
        a.set_access(AccessMode::LinkViewer).expect("the owner opens it up");
        let batch = neighbor_up_catchup(&a, &sy, [7; 32], |_| false);
        let auth: Vec<Scope> = batch
            .iter()
            .filter(|(_, _, m)| matches!(m, MeshMsg::Trust(_) | MeshMsg::Epoch(_)))
            .map(|(s, _, _)| *s)
            .collect();
        assert!(auth.len() >= 3, "genesis + access + epoch 1: {auth:?}");
        assert!(auth.iter().all(|s| *s == Scope::Swarm), "viewer: {auth:?}");
    }

    fn lww(p: &str) -> SyncMsg {
        SyncMsg::Lww { path: p.into(), version: 1, bytes: b"1".to_vec() }
    }

    /// Claim `a`'s board, have `m` ask and be granted (wrapped into epoch 1); every
    /// device in `others` sees the claim and the grant.
    fn claim_and_grant(a: &mut Auth, m: &mut Auth, others: &mut [&mut Auth]) {
        let claim = a.lock_as_author().expect("unclaimed board locks");
        deliver(&claim, m);
        for o in others.iter_mut() {
            deliver(&claim, o);
        }
        a.accept(m.request_access("").expect("m asks"));
        let g = a.make_grant(m.my_id()).expect("owner grants m");
        deliver(&g, m);
        for o in others.iter_mut() {
            deliver(&g, o);
        }
        assert!(m.authorized() && m.can_read(), "m is a wrapped member");
    }

    /// Anyone-with-link Viewer: a link-holder reads the owner's unsealed signed
    /// writes; it sends nothing but read requests, which the owner answers without
    /// applying; forged and unsigned writes are dropped.
    #[wasm_bindgen_test]
    fn viewer_board_reads_unsealed_and_gates_writes() {
        let topic = riftpipe_core::crypto::generate_secret;
        let mut a = Auth::load(DeviceKey::from_seed(&[91; 32]), topic());
        let mut b = Auth::load(DeviceKey::from_seed(&[92; 32]), topic());
        let claim = a.lock_as_author().expect("unclaimed board locks");
        deliver(&claim, &mut b);
        let r = a.set_access(AccessMode::LinkViewer).expect("the owner moves the dial");
        assert!(matches!(r.send[0], MeshMsg::Trust(TrustEntry::Access { .. })));
        assert!(r.send_full_state, "the owner's tree goes out in the new format");
        deliver(&r, &mut b);
        assert_eq!(b.mode(), AccessMode::LinkViewer);
        assert!(b.can_read() && b.view_only() && !b.can_write());

        let w = a.sign(lww("a")).expect("the owner writes");
        assert!(matches!(w, MeshMsg::SignedSync(_)), "viewer content is not epoch-sealed");
        assert_eq!(b.accept(dup(&w)).apply.len(), 1, "a link-holder reads it");

        assert!(b.sign(lww("b")).is_none(), "a view-only device sends no write");
        let hello = b.sign(SyncMsg::Hello { versions: vec![], lww_versions: vec![] }).expect("a read request goes out");
        let got = a.accept(hello);
        assert!(got.apply.is_empty() && got.read_only.len() == 1, "answered, never applied");

        let forged = MeshMsg::SignedSync(DeviceKey::from_seed(&[92; 32]).sign_write(postcard::to_allocvec(&lww("f")).unwrap()));
        assert!(a.accept(forged).apply.is_empty(), "a non-member's signed write is dropped");
        assert!(a.accept(MeshMsg::Sync(lww("p"))).apply.is_empty(), "an unsigned write is dropped");
    }

    /// Viewer → Restricted rotates the epoch: the member keeps reading, the
    /// link-holder (never wrapped) is blind again.
    #[wasm_bindgen_test]
    fn switch_to_restricted_rotates_and_blinds_link_holders() {
        let topic = riftpipe_core::crypto::generate_secret;
        let mut a = Auth::load(DeviceKey::from_seed(&[93; 32]), topic());
        let mut m = Auth::load(DeviceKey::from_seed(&[94; 32]), topic());
        let mut b = Auth::load(DeviceKey::from_seed(&[95; 32]), topic());
        claim_and_grant(&mut a, &mut m, &mut [&mut b]);
        let v = a.set_access(AccessMode::LinkViewer).unwrap();
        deliver(&v, &mut b);
        deliver(&v, &mut m);
        assert!(b.can_read(), "viewer: the link-holder reads");
        let before = a.epochs.latest_held_seq().unwrap();

        let r = a.set_access(AccessMode::Restricted).expect("back to restricted");
        assert!(r.send.iter().any(|m| matches!(m, MeshMsg::Epoch(_))), "entering restricted rotates");
        assert_eq!(a.epochs.latest_held_seq(), Some(before + 1));
        deliver(&r, &mut b);
        deliver(&r, &mut m);
        assert!(!b.can_read() && m.can_read());
        let s = a.sign(lww("after")).unwrap();
        assert!(matches!(s, MeshMsg::Sealed(_)));
        assert!(b.accept(dup(&s)).apply.is_empty(), "the link-holder can't open it");
        assert_eq!(m.accept(s).apply.len(), 1, "the member can");
    }

    /// Only an Admin of a claimed board moves the dial, and a no-op is refused.
    #[wasm_bindgen_test]
    fn set_access_is_admin_only_and_skips_no_ops() {
        let topic = riftpipe_core::crypto::generate_secret;
        let mut fresh = Auth::load(DeviceKey::from_seed(&[96; 32]), topic());
        assert!(fresh.set_access(AccessMode::LinkViewer).is_none(), "an unclaimed board has no dial");
        let mut a = Auth::load(DeviceKey::from_seed(&[97; 32]), topic());
        let mut m = Auth::load(DeviceKey::from_seed(&[98; 32]), topic());
        claim_and_grant(&mut a, &mut m, &mut []);
        assert!(a.set_access(AccessMode::Restricted).is_none(), "already restricted");
        assert!(m.set_access(AccessMode::LinkViewer).is_none(), "a Member can't move the dial");
    }

    /// Content a member sealed while the board was Restricted still lands after
    /// the owner opens it up.
    #[wasm_bindgen_test]
    fn members_still_open_sealed_content_after_opening_up() {
        let topic = riftpipe_core::crypto::generate_secret;
        let mut a = Auth::load(DeviceKey::from_seed(&[99; 32]), topic());
        let mut m = Auth::load(DeviceKey::from_seed(&[100; 32]), topic());
        claim_and_grant(&mut a, &mut m, &mut []);
        let sealed = m.sign(lww("pre")).unwrap();
        assert!(matches!(sealed, MeshMsg::Sealed(_)));
        a.set_access(AccessMode::LinkViewer).unwrap();
        assert_eq!(a.accept(sealed).apply.len(), 1);
    }

    /// A member that missed the switch to Restricted (it got the rotation, not the
    /// `Access` entry) still writes unsealed: the owner drops it and re-sends the
    /// setting, once per signer per window; the member then seals.
    #[wasm_bindgen_test]
    fn a_member_that_missed_the_switch_to_restricted_is_sent_the_access_entry() {
        let topic = riftpipe_core::crypto::generate_secret;
        let mut a = Auth::load(DeviceKey::from_seed(&[102; 32]), topic());
        let mut m = Auth::load(DeviceKey::from_seed(&[103; 32]), topic());
        claim_and_grant(&mut a, &mut m, &mut []);
        deliver(&a.set_access(AccessMode::LinkViewer).unwrap(), &mut m);
        let r = a.set_access(AccessMode::Restricted).unwrap();
        for msg in r.send.iter().filter(|x| matches!(x, MeshMsg::Epoch(_))) {
            m.accept(dup(msg)); // the Trust(Access) frame is lost
        }
        assert_eq!(m.mode(), AccessMode::LinkViewer);
        let leak = m.sign(lww("leak")).unwrap();
        assert!(matches!(leak, MeshMsg::SignedSync(_)), "it still writes unsealed");
        let got = a.accept(dup(&leak));
        assert!(got.apply.is_empty(), "the owner drops the unsealed write");
        assert!(got.send.iter().any(|x| matches!(x, MeshMsg::Trust(TrustEntry::Access { mode: AccessMode::Restricted, .. }))));
        assert!(a.accept(leak).send.is_empty(), "rate-limited per signer");
        deliver(&got, &mut m);
        assert_eq!(m.mode(), AccessMode::Restricted);
        assert!(matches!(m.sign(lww("ok")), Some(MeshMsg::Sealed(_))));
    }

    /// An `Access` entry whose signer isn't an Admin waits in the log's buffer: it is
    /// neither re-sent in the catch-up nor persisted.
    #[wasm_bindgen_test]
    fn waiting_access_entries_are_not_resent() {
        let mut a = Auth::load(DeviceKey::from_seed(&[104; 32]), riftpipe_core::crypto::generate_secret());
        a.lock_as_author().unwrap();
        a.add_trust(DeviceKey::from_seed(&[105; 32]).set_access(AccessMode::LinkEditor, 1, [1; 16]));
        assert_eq!(a.mode(), AccessMode::Restricted);
        assert!(!a.catchup().iter().any(|x| matches!(x, MeshMsg::Trust(TrustEntry::Access { .. }))));
        let reloaded = Auth::load(DeviceKey::from_seed(&[104; 32]), a.topic);
        assert!(!reloaded.entries.iter().any(|x| matches!(x, TrustEntry::Access { .. })), "not persisted");
    }

    /// A sibling tab's dial change arrives through its `storage` event: this tab
    /// switches mode and re-sends its state in the new format.
    #[wasm_bindgen_test]
    fn sibling_tab_access_change_arrives_via_storage() {
        let topic = riftpipe_core::crypto::generate_secret();
        let mut tab1 = Auth::load(DeviceKey::from_seed(&[101; 32]), topic);
        tab1.lock_as_author().unwrap();
        let mut tab2 = Auth::load(DeviceKey::from_seed(&[101; 32]), topic);
        assert_eq!(tab2.mode(), AccessMode::Restricted);
        tab1.set_access(AccessMode::LinkViewer).unwrap();
        let tk = trust_store_key(&topic);
        let acc = tab2.sync_from_storage(&tk, &local_storage().unwrap().get_item(&tk).unwrap().unwrap());
        assert_eq!(tab2.mode(), AccessMode::LinkViewer);
        assert!(acc.send_full_state, "the dial moved: full state in the new format");
    }

    /// A browser's access request carries its (cleaned) display name, and the owner's
    /// inbox lists the same name and safety code the requester holds; a re-signed
    /// request replaces the older one, and a non-canonical name is dropped.
    #[wasm_bindgen_test]
    fn a_named_request_reaches_the_inbox_with_the_requesters_safety_code() {
        let topic = riftpipe_core::crypto::generate_secret;
        let mut a = Auth::load(DeviceKey::from_seed(&[106; 32]), topic());
        let claim = a.lock_as_author().expect("unclaimed board locks");
        let mut b = Auth::load(DeviceKey::from_seed(&[107; 32]), topic());
        deliver(&claim, &mut b);
        assert!(b.locked() && !b.authorized());

        a.accept(b.request_access("  Chrome on macOS\u{202E} ").expect("b asks"));
        let mine = b.my_request.clone().expect("b remembers its request");
        assert_eq!(mine.name, "Chrome on macOS?", "signed with the cleaned name");
        assert_eq!(a.pending().len(), 1);
        assert_eq!((a.pending()[0].name.as_str(), a.pending()[0].safety_code()), (mine.name.as_str(), mine.safety_code()));

        a.accept(b.request_access("Bob's laptop").expect("b asks again"));
        assert_eq!(a.pending().len(), 1, "one entry per device");
        assert_eq!(a.pending()[0].safety_code(), b.my_request.as_ref().unwrap().safety_code(), "the newer request wins");

        let c = DeviceKey::from_seed(&[108; 32]);
        a.accept(MeshMsg::Request(JoinRequest::create(&c, "Carol ")));
        assert!(!a.pending().iter().any(|r| r.device_id == c.id()), "a non-canonical name is dropped");
    }

    /// A wrapped member whose auth catch-up got lost keeps asking: the owner
    /// re-sends its trust log + the current epoch, once per `AUTH_RESEND_MIN_MS`.
    #[wasm_bindgen_test]
    fn a_wrapped_members_repeated_request_draws_the_auth_state_again() {
        let topic = riftpipe_core::crypto::generate_secret;
        let mut a = Auth::load(DeviceKey::from_seed(&[73; 32]), topic());
        a.lock_as_author().expect("unclaimed board locks");
        let mut b = Auth::load(DeviceKey::from_seed(&[74; 32]), topic());
        a.accept(MeshMsg::Request(JoinRequest::create(&DeviceKey::from_seed(&[74; 32]), String::new())));
        a.make_grant(b.my_id()).expect("owner grants b");
        assert_eq!(b.epochs.latest_held_seq(), None, "b never got the grant nor the wrap");

        let ask = || MeshMsg::Request(JoinRequest::create(&DeviceKey::from_seed(&[74; 32]), String::new()));
        let again = a.accept(ask());
        assert!(again.send.iter().any(|m| matches!(m, MeshMsg::Trust(_))), "trust log re-sent");
        assert!(again.send.iter().any(|m| matches!(m, MeshMsg::Epoch(_))), "current epoch re-sent");
        deliver(&again, &mut b);
        assert!(b.locked() && b.can_read(), "b knows the board is claimed and reads again");
        assert_eq!(b.epochs.latest_held_seq(), Some(1));
        assert!(a.accept(ask()).send.is_empty(), "rate-limited: nothing within the window");
    }

    #[wasm_bindgen_test]
    fn claimed_board_seals_and_revoke_rotates() {
        // The three devices share one page's localStorage: give each its own
        // (random) topic so none starts from another's persisted claim/epochs —
        // everything b and c know must arrive over the "wire" below.
        let topic = riftpipe_core::crypto::generate_secret;
        let mut a = Auth::load(DeviceKey::from_seed(&[11; 32]), topic());
        let acc = a.lock_as_author().expect("unclaimed board locks");
        assert_eq!(a.epochs.latest_held_seq(), Some(1), "claiming mints epoch 1");

        let mut b = Auth::load(DeviceKey::from_seed(&[12; 32]), topic());
        let mut c = Auth::load(DeviceKey::from_seed(&[13; 32]), topic());
        let (b_id, c_id) = (b.my_id(), c.my_id());
        assert!(!b.locked() && !c.locked(), "b and c start fresh");
        deliver(&acc, &mut b);
        deliver(&acc, &mut c);
        assert!(b.locked() && !b.can_read(), "an un-approved device can't read a claimed board");
        assert_eq!(b.epochs.latest_known_seq(), Some(1), "b learned epoch 1 from the wire");
        let early = a.sign(SyncMsg::Lww { path: "early".into(), version: 1, bytes: b"0".to_vec() }).expect("owner seals");
        assert!(b.accept(dup(&early)).apply.is_empty(), "un-approved b can't open sealed content");

        a.accept(b.request_access("").expect("b asks"));
        a.accept(c.request_access("").expect("c asks"));
        let gb = a.make_grant(b_id).expect("owner grants b");
        deliver(&gb, &mut b);
        deliver(&gb, &mut c);
        let gc = a.make_grant(c_id).expect("owner grants c");
        deliver(&gc, &mut b);
        deliver(&gc, &mut c);
        assert!(b.can_read() && c.can_read(), "approved devices are wrapped into the epoch");

        let lww = |path: &str, bytes: &[u8]| SyncMsg::Lww { path: path.into(), version: 1, bytes: bytes.to_vec() };
        let s = a.sign(lww("x", b"1")).expect("owner seals");
        assert!(matches!(s, MeshMsg::Sealed(_)), "claimed-board content is sealed");
        assert_eq!(b.accept(dup(&s)).apply.len(), 1, "a member opens sealed content");

        let r = a.make_revoke(c_id).expect("owner removes c");
        assert!(matches!(r.send[0], MeshMsg::Trust(_)) && r.send.len() == 2, "revoke, then the new epoch");
        b.accept(dup(&r.send[0]));
        assert!(b.sign(lww("gap", b"g")).is_none(), "b saw the revoke, not the rotation: its write is held");
        let rotated = b.accept(dup(&r.send[1]));
        assert!(rotated.send_full_state, "the new epoch releases b's held writes (full state)");
        deliver(&r, &mut c);
        assert!(!c.can_read(), "the removed device lost read");
        assert!(b.can_read(), "the remaining member still reads");
        assert_eq!(a.epochs.latest_held_seq(), Some(2), "removal rotated the epoch");

        let s2 = a.sign(lww("y", b"2")).expect("owner seals under the new epoch");
        assert_eq!(b.accept(dup(&s2)).apply.len(), 1, "remaining member opens new content");
        assert!(c.accept(dup(&s2)).apply.is_empty(), "removed device can't open new content");
    }

    /// Offline: a delete is content — on a claimed board an approved device's
    /// `Delete` is sealed and lands; an ungranted device can't seal one, an unsealed
    /// signed one is dropped, and a removed device's (sealed under the old epoch)
    /// never lands.
    #[wasm_bindgen_test]
    fn claimed_board_gates_deletes() {
        let topic = riftpipe_core::crypto::generate_secret;
        let mut a = Auth::load(DeviceKey::from_seed(&[81; 32]), topic());
        let claim = a.lock_as_author().expect("unclaimed board locks");
        let mut b = Auth::load(DeviceKey::from_seed(&[82; 32]), topic());
        let mut c = Auth::load(DeviceKey::from_seed(&[83; 32]), topic());
        let mut d = Auth::load(DeviceKey::from_seed(&[84; 32]), topic());
        for to in [&mut b, &mut c, &mut d] {
            deliver(&claim, to);
        }
        a.accept(b.request_access("").expect("b asks"));
        a.accept(c.request_access("").expect("c asks"));
        let (b_id, c_id) = (b.my_id(), c.my_id());
        for g in [a.make_grant(b_id).expect("grant b"), a.make_grant(c_id).expect("grant c")] {
            deliver(&g, &mut b);
            deliver(&g, &mut c);
        }
        assert!(b.can_read() && c.can_read() && !d.can_read());

        let del = || SyncMsg::Delete { path: "x".into(), ids: vec![1], seen: vec![], origin: None, vv: vec![], version: 1 };
        let s = b.sign(del()).expect("an approved device seals its delete");
        assert!(matches!(s, MeshMsg::Sealed(_)), "a claimed-board delete is sealed");
        assert!(matches!(a.accept(dup(&s)).apply.as_slice(), [SyncMsg::Delete { .. }]), "an approved device's delete lands");
        assert!(d.sign(del()).is_none(), "an ungranted device can't seal a delete");
        let unsealed = MeshMsg::SignedSync(b.identity.sign_write(postcard::to_allocvec(&del()).unwrap()));
        assert!(a.accept(unsealed).apply.is_empty(), "an unsealed delete on a claimed board is dropped");

        let _ = a.make_revoke(c_id).expect("owner removes c"); // not delivered to c
        let s = c.sign(del()).expect("c still seals under epoch 1");
        assert!(a.accept(dup(&s)).apply.is_empty(), "a removed device's delete never lands");
    }

    /// A hold that lifts without a new key — the revoked device is re-granted
    /// before the rotation reaches us — still sends the held writes.
    #[wasm_bindgen_test]
    fn regrant_lifts_the_hold_and_resends() {
        let topic = riftpipe_core::crypto::generate_secret;
        let mut a = Auth::load(DeviceKey::from_seed(&[71; 32]), topic());
        let claim = a.lock_as_author().unwrap();
        let mut b = Auth::load(DeviceKey::from_seed(&[72; 32]), topic());
        let mut c = Auth::load(DeviceKey::from_seed(&[73; 32]), topic());
        deliver(&claim, &mut b);
        deliver(&claim, &mut c);
        a.accept(b.request_access("").unwrap());
        a.accept(c.request_access("").unwrap());
        let (b_id, c_id) = (b.my_id(), c.my_id());
        for g in [a.make_grant(b_id).unwrap(), a.make_grant(c_id).unwrap()] {
            deliver(&g, &mut b);
        }
        assert!(!b.writes_held(), "b holds the current epoch");

        let revoke = a.make_revoke(c_id).unwrap();
        b.accept(dup(&revoke.send[0])); // the revoke, not (yet) the rotation
        assert!(b.writes_held(), "epoch 1 still wraps revoked c: held");
        let regrant = a.make_grant(c_id).unwrap();
        let lifted = b.accept(dup(&regrant.send[0]));
        assert!(!b.writes_held(), "c is no longer revoked: epoch 1 is sealable again");
        assert!(lifted.send_full_state, "the hold lifted without a new key: resend the held writes");
    }

    /// Two browser peers join the same gossip topic (one bootstraps off the other)
    /// and a broadcast reaches the other — proves the mesh transport works in-browser
    /// over n0's relay. Needs network.
    #[wasm_bindgen_test]
    async fn gossip_roundtrip_two_peers() {
        // A shared board secret (would ride the share link) derives the topic +
        // frame cipher for both peers.
        let secret = riftpipe_core::crypto::generate_secret();
        let host_sk = SecretKey::generate();
        let mut host = Mesh::join(host_sk, secret, None).await.expect("host join");
        for _ in 0..200 {
            if !host.addr().addrs.is_empty() {
                break;
            }
            sleep_ms(50).await;
        }

        let join_sk = SecretKey::generate();
        let mut joiner = Mesh::join(join_sk, secret, Some(host.addr()))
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

        let secret = riftpipe_core::crypto::generate_secret();
        let host_sk = SecretKey::generate();
        let host_mesh = Mesh::join(host_sk, secret, None).await.expect("host");
        for _ in 0..200 {
            if !host_mesh.addr().addrs.is_empty() {
                break;
            }
            sleep_ms(50).await;
        }
        let host_addr = host_mesh.addr();
        let host_bs = GossipTreeSync::new(host_mesh, riftpipe_core::sync::Syncer::new(gossip_agent()), Rc::new(|_| {}), crate::gossip::Auth::load(riftpipe_core::identity::DeviceKey::from_seed(&[0u8; 32]), riftpipe_core::crypto::topic_from_secret(&secret)));

        let join_sk = SecretKey::generate();
        let joiner_mesh = Mesh::join(join_sk, secret, Some(host_addr)).await.expect("joiner");
        let got: Rc<RefCell<Vec<(String, Vec<u8>)>>> = Rc::new(RefCell::new(Vec::new()));
        let g = got.clone();
        let _joiner_bs =
            GossipTreeSync::new(joiner_mesh, riftpipe_core::sync::Syncer::new(gossip_agent()), Rc::new(move |c| if let Change::Write { path, bytes } = c { g.borrow_mut().push((path, bytes)) }), crate::gossip::Auth::load(riftpipe_core::identity::DeviceKey::from_seed(&[0u8; 32]), riftpipe_core::crypto::topic_from_secret(&secret)));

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

        let secret = riftpipe_core::crypto::generate_secret();
        let host_sk = SecretKey::generate();
        let host_mesh = Mesh::join(host_sk, secret, None).await.expect("host");
        for _ in 0..200 {
            if !host_mesh.addr().addrs.is_empty() {
                break;
            }
            sleep_ms(50).await;
        }
        let host_addr = host_mesh.addr();
        let auth = || crate::gossip::Auth::load(riftpipe_core::identity::DeviceKey::from_seed(&[0u8; 32]), riftpipe_core::crypto::topic_from_secret(&secret));
        let host_bs = GossipTreeSync::new(host_mesh, riftpipe_core::sync::Syncer::new(gossip_agent()), Rc::new(|_| {}), auth());

        let join_sk = SecretKey::generate();
        let joiner_mesh = Mesh::join(join_sk, secret, Some(host_addr)).await.expect("joiner");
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

    fn soft_passkey(seed: u8, rp: &str) -> (p256::ecdsa::SigningKey, PasskeyCredential) {
        let sk = p256::ecdsa::SigningKey::from_slice(&[seed; 32]).unwrap();
        let point = p256::ecdsa::VerifyingKey::from(&sk).to_sec1_point(false);
        let cred = PasskeyCredential {
            id: vec![seed; 16],
            alg: riftpipe_core::passkey::ALG_ES256,
            public_key: point.as_bytes().to_vec(),
            rp_id: rp.into(),
        };
        (sk, cred)
    }
    fn soft_assert(sk: &p256::ecdsa::SigningKey, rp: &str, challenge: &[u8]) -> PasskeyAssertion {
        use p256::ecdsa::signature::Signer as _;
        let mut ad = riftpipe_core::passkey::rp_id_hash(rp).to_vec();
        ad.extend_from_slice(&[0x05, 0, 0, 0, 0]);
        let cdj = format!(
            r#"{{"type":"webauthn.get","challenge":"{}","origin":"http://{rp}","crossOrigin":false}}"#,
            riftpipe_core::passkey::b64url(challenge)
        )
        .into_bytes();
        let sig: p256::ecdsa::Signature = sk.sign(&riftpipe_core::passkey::assertion_message(&ad, &cdj));
        PasskeyAssertion { authenticator_data: ad, client_data_json: cdj, signature: sig.to_der().as_bytes().to_vec() }
    }

    /// Offline: the owner claims with a passkey; a second device of the same person
    /// links by assertion (no approve click), becomes an Admin, and is wrapped into the
    /// epoch from its read request. A wrong passkey can't link; a third peer verifies
    /// the link offline and isn't authorized by it.
    #[wasm_bindgen_test]
    fn passkey_claim_then_link_a_second_device() {
        // One board (one topic) for all three devices: load them before anything is
        // persisted, so none starts from another's stored log.
        let topic = riftpipe_core::crypto::generate_secret();
        let mut a = Auth::load(DeviceKey::from_seed(&[81; 32]), topic);
        let mut b = Auth::load(DeviceKey::from_seed(&[82; 32]), topic);
        let mut c = Auth::load(DeviceKey::from_seed(&[83; 32]), topic);
        let (sk, cred) = soft_passkey(1, "localhost");
        let (ok, claim) = a.claim_with_passkey(cred.clone());
        assert!(ok && a.is_author(), "claimed and registered");
        assert_eq!(a.passkeys_for("localhost"), vec![cred.clone()]);
        assert!(a.passkeys_for("earv1.github.io").is_empty(), "a credential only asserts on its own RP id");
        let early = a.sign(SyncMsg::Lww { path: "early".into(), version: 1, bytes: b"0".to_vec() }).unwrap();

        deliver(&claim, &mut b);
        assert!(b.locked() && !b.authorized());
        let (no, none) = b.claim_with_passkey(soft_passkey(3, "localhost").1);
        assert!(!no && none.send.is_empty(), "a non-admin can't register a passkey");
        assert!(b.passkey_link_ask("other.example").is_none());
        let (challenge, nonce, creds) = b.passkey_link_ask("localhost").expect("a passkey to link with");
        assert_eq!(creds, vec![cred.clone()]);

        let (other_sk, _) = soft_passkey(2, "localhost");
        assert!(b.link_by_passkey(cred.id.clone(), nonce, soft_assert(&other_sk, "localhost", &challenge)).is_none());
        assert!(!b.authorized(), "a different passkey can't link");

        let link = b.link_by_passkey(cred.id.clone(), nonce, soft_assert(&sk, "localhost", &challenge)).expect("linked");
        assert!(b.authorized() && b.is_admin(), "a passkey-linked device is an Admin");
        assert!(matches!(link.send[0], MeshMsg::Trust(TrustEntry::PasskeyLink { .. })));
        assert!(link.send.iter().any(|m| matches!(m, MeshMsg::Request(_))), "asks to be wrapped in");

        let mut wrap = Accepted::default();
        for m in &link.send {
            wrap.merge(a.accept(dup(m)));
        }
        assert_eq!(a.trust.role(&b.my_id()), Some(Role::Admin), "the owner verified the passkey offline");
        deliver(&wrap, &mut b);
        assert!(b.can_read(), "the owner wrapped the linked device into the epoch");
        assert_eq!(b.accept(dup(&early)).apply.len(), 1, "it opens content sealed before it linked");

        deliver(&claim, &mut c);
        c.accept(dup(&link.send[0]));
        assert!(c.trust.is_authorized(&b.my_id()) && !c.authorized(), "c verifies b's link; it authorizes b, not c");
    }

    /// One browser founds two boards with its one passkey: a link made for board 1
    /// doesn't authorize the device on board 2.
    #[wasm_bindgen_test]
    fn a_passkey_link_is_scoped_to_its_board() {
        let (topic_1, topic_2) = (riftpipe_core::crypto::generate_secret(), riftpipe_core::crypto::generate_secret());
        let mut owner_1 = Auth::load(DeviceKey::from_seed(&[86; 32]), topic_1);
        let mut owner_2 = Auth::load(DeviceKey::from_seed(&[86; 32]), topic_2);
        let mut phone = Auth::load(DeviceKey::from_seed(&[87; 32]), topic_1);
        let (sk, cred) = soft_passkey(1, "localhost");
        let (_, claim_1) = owner_1.claim_with_passkey(cred.clone());
        assert!(owner_2.claim_with_passkey(cred.clone()).0);
        deliver(&claim_1, &mut phone);
        let (challenge, nonce, _) = phone.passkey_link_ask("localhost").expect("a passkey to link with");
        let link = phone.link_by_passkey(cred.id.clone(), nonce, soft_assert(&sk, "localhost", &challenge)).expect("linked");
        owner_1.accept(dup(&link.send[0]));
        owner_2.accept(dup(&link.send[0]));
        assert!(owner_1.trust.is_authorized(&phone.my_id()), "linked on board 1");
        assert!(!owner_2.trust.is_authorized(&phone.my_id()), "but not on board 2");
    }

    /// A passkey whose registrant was removed can't link anyone, so it's no longer
    /// offered (no "Link with my passkey" button, no ceremony).
    #[wasm_bindgen_test]
    fn a_removed_registrants_passkey_is_not_offered() {
        let topic = riftpipe_core::crypto::generate_secret();
        let mut a = Auth::load(DeviceKey::from_seed(&[88; 32]), topic);
        let mut b = Auth::load(DeviceKey::from_seed(&[89; 32]), topic);
        let mut c = Auth::load(DeviceKey::from_seed(&[90; 32]), topic);
        let claim = a.lock_as_author().expect("unclaimed board locks");
        deliver(&claim, &mut b);
        deliver(&claim, &mut c);
        let admin_b = a.identity.grant(b.my_id(), Role::Admin, Auth::fresh_nonce());
        a.add_trust(admin_b.clone());
        b.add_trust(admin_b.clone());
        c.add_trust(admin_b);
        let (registered, reg) = b.claim_with_passkey(soft_passkey(1, "localhost").1);
        assert!(registered, "an Admin registers its passkey");
        deliver(&reg, &mut c);
        assert!(c.passkey_link_ask("localhost").is_some(), "offered while b is an Admin");

        let removed = a.make_revoke(b.my_id()).expect("owner removes b");
        deliver(&removed, &mut c);
        assert!(c.passkeys_for("localhost").is_empty(), "b's passkey can't link anymore");
        assert!(c.passkey_link_ask("localhost").is_none(), "so it isn't offered");
    }

    /// The same assertion with the other valid ECDSA signature, `(r, n−s)`.
    fn with_other_s(a: &PasskeyAssertion) -> PasskeyAssertion {
        let sig = p256::ecdsa::Signature::from_der(&a.signature).unwrap();
        let (r, s) = sig.split_scalars();
        let flipped = p256::ecdsa::Signature::from_scalars(r, -s).unwrap();
        PasskeyAssertion { signature: flipped.to_der().as_bytes().to_vec(), ..a.clone() }
    }

    /// A removed passkey-linked device re-sending its old link with the other valid
    /// ECDSA signature neither re-adds itself nor gets the copy stored (or re-sent
    /// to neighbors) as a new entry.
    #[wasm_bindgen_test]
    fn a_removed_devices_passkey_link_resent_with_the_other_s_is_ignored() {
        // One board (one topic) for both devices: load both before anything is
        // persisted, so neither starts from the other's stored log.
        let topic = riftpipe_core::crypto::generate_secret();
        let mut a = Auth::load(DeviceKey::from_seed(&[84; 32]), topic);
        let mut b = Auth::load(DeviceKey::from_seed(&[85; 32]), topic);
        let (sk, cred) = soft_passkey(1, "localhost");
        let (_, claim) = a.claim_with_passkey(cred.clone());
        deliver(&claim, &mut b);
        let (challenge, nonce, _) = b.passkey_link_ask("localhost").expect("a passkey to link with");
        let link = b.link_by_passkey(cred.id.clone(), nonce, soft_assert(&sk, "localhost", &challenge)).expect("linked");
        let MeshMsg::Trust(entry) = dup(&link.send[0]) else { panic!("the link goes first") };
        a.accept(MeshMsg::Trust(entry.clone()));
        assert!(a.trust.is_authorized(&b.my_id()));
        a.make_revoke(b.my_id()).expect("owner removes b");
        let stored = a.entries.len();

        let TrustEntry::PasskeyLink { device, cred_id, nonce, assertion } = entry else { panic!("a passkey link") };
        let resent = TrustEntry::PasskeyLink { device, cred_id, nonce, assertion: with_other_s(&assertion) };
        a.accept(MeshMsg::Trust(resent));
        assert!(!a.trust.is_authorized(&b.my_id()), "the removed device stays removed");
        assert_eq!(a.entries.len(), stored, "the re-signed copy isn't stored or re-sent");
    }

    /// One `Node` serves a board, is torn down, then serves another board — the
    /// in-tab switch path: the endpoint is never rebound, and the second topic
    /// syncs to a peer that joins it. Needs network.
    #[wasm_bindgen_test]
    async fn reused_node_switches_topics_without_rebinding() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let a = Node::bind(SecretKey::generate()).await.expect("bind a");
        let s1 = riftpipe_core::crypto::generate_secret();
        let m1 = a.join(s1, None, &[]).await.expect("a joins board 1");
        let first = GossipTreeSync::new(
            m1,
            riftpipe_core::sync::Syncer::new(gossip_agent()),
            Rc::new(|_| {}),
            Auth::load(DeviceKey::from_seed(&[81; 32]), riftpipe_core::crypto::topic_from_secret(&s1)),
        );
        drop(first);

        let s2 = riftpipe_core::crypto::generate_secret();
        let m2 = a.join(s2, None, &[]).await.expect("a joins board 2 on the same endpoint");
        let host = GossipTreeSync::new(
            m2,
            riftpipe_core::sync::Syncer::new(gossip_agent()),
            Rc::new(|_| {}),
            Auth::load(DeviceKey::from_seed(&[82; 32]), riftpipe_core::crypto::topic_from_secret(&s2)),
        );
        let addr = a.wait_for_addr().await;

        let b = Node::bind(SecretKey::generate()).await.expect("bind b");
        let mb = b.join(s2, Some(addr), &[]).await.expect("b joins board 2");
        let got: Rc<RefCell<Vec<(String, Vec<u8>)>>> = Rc::new(RefCell::new(Vec::new()));
        let g = got.clone();
        let _joiner = GossipTreeSync::new(
            mb,
            riftpipe_core::sync::Syncer::new(gossip_agent()),
            Rc::new(move |c| if let Change::Write { path, bytes } = c { g.borrow_mut().push((path, bytes)) }),
            Auth::load(DeviceKey::from_seed(&[82; 32]), riftpipe_core::crypto::topic_from_secret(&s2)),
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
        let s1 = riftpipe_core::crypto::generate_secret();
        let m1 = a.join(s1, None, &[]).await.expect("a joins board 1");
        let first = GossipTreeSync::new(
            m1,
            riftpipe_core::sync::Syncer::new(gossip_agent()),
            Rc::new(|_| {}),
            Auth::load(DeviceKey::from_seed(&[85; 32]), riftpipe_core::crypto::topic_from_secret(&s1)),
        );
        let addr = a.wait_for_addr().await;
        let b = Node::bind(SecretKey::generate()).await.expect("bind b");
        let mut mb = b.join(s1, Some(addr), &[]).await.expect("b joins board 1");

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
        use crate::rendezvous::{DiscoveryMode, WebDiscovery};
        let cfg = WebDiscovery { mode: DiscoveryMode::Dht, pkarr_relays: Some(vec![]), ..Default::default() };
        let node = Node::bind_with(SecretKey::generate(), &cfg).await.expect("bind in dht mode");
        let mesh = node.join(riftpipe_core::crypto::generate_secret(), None, &[]).await.expect("join");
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
        let secret = riftpipe_core::crypto::generate_secret();
        let mesh = node.join(secret, None, &[]).await.expect("join");
        set_active(GossipTreeSync::new(
            mesh,
            riftpipe_core::sync::Syncer::new(gossip_agent()),
            Rc::new(|_| {}),
            Auth::load(DeviceKey::from_seed(&[84; 32]), riftpipe_core::crypto::topic_from_secret(&secret)),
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
        let topic = riftpipe_core::crypto::generate_secret();
        let name = format!("riftpipe-late-{}", hex32(&topic));
        let (holder, grant) = LateLease::start(topic, Rc::new(RefCell::new(None)));
        assert_eq!(grant.await, Some(LateLockGrant::Free));
        let (departed, grant) = LateLease::start(topic, Rc::new(RefCell::new(None)));
        let (requested, queued) = futures_channel::oneshot::channel();
        LATE_LOCK_REQUESTED.with(|hook| hook.replace(Some((name.clone(), requested))));
        let close = async { queued.await.unwrap(); drop(departed); };
        let (grant, ()) = futures_util::join!(grant, close);
        assert_eq!(grant, None, "the queued request is aborted on teardown");

        let (waiting, grant) = LateLease::start(topic, Rc::new(RefCell::new(None)));
        let (requested, queued) = futures_channel::oneshot::channel();
        LATE_LOCK_REQUESTED.with(|hook| hook.replace(Some((name, requested))));
        let release = async { queued.await.unwrap(); drop(holder); };
        let (grant, ()) = futures_util::join!(grant, release);
        assert_eq!(grant, Some(LateLockGrant::AfterWait));
        assert!(waiting.slot.borrow().is_some());
    }

    #[wasm_bindgen_test]
    async fn recovery_web_switch_during_trust_load_replays_notification_on_reopen() {
        use futures_util::future::{select, Either};
        use riftpipe_core::{crypto::generate_secret, sync::Syncer};
        let secret = generate_secret();
        let topic = riftpipe_core::crypto::topic_from_secret(&secret);
        let admin = DeviceKey::generate();
        let seed = admin.seed();
        let device = admin.id();
        let target = DeviceKey::generate().id();
        let entries = vec![admin.genesis(), admin.grant(target, Role::Member, [1; 16])];
        with_recovery_lock(topic, move |lock| async move {
            lock.update(device, move |state| state.set_accepted_trust(entries).map_err(storage_error)).await
        }).await.unwrap();
        let auth = Auth::load_authoritative(admin, topic, true).await.unwrap();
        let cache = Syncer::new(device_gossip_agent(&auth.identity));
        let mirror_key = trust_store_key(&topic);
        let store = local_storage().unwrap();
        let old_mirror = store.get_item(&mirror_key).unwrap().unwrap();
        let revoke = RevokeIntent::new(auth.prepare_revoke(target).unwrap(), cache.snapshot_revoked(target));
        let revoke_id = revoke.id;
        let entry_id = trust_entry_id(&revoke.entry);
        with_recovery_lock(topic, move |lock| async move {
            lock.update(device, move |state| {
                let auth = ordered_auth(topic, seed, state.accepted_trust().unwrap())?;
                state.prepare_revoke(revoke, &auth.trust).map_err(storage_error)
            }).await
        }).await.unwrap();
        let listener = js_sys::Function::new_with_args("key", "
            const frame = document.createElement('iframe');
            document.body.append(frame);
            const notice = new Promise(resolve => frame.contentWindow.addEventListener('storage',
                event => { if (event.key === key) resolve(event.newValue); }));
            return [frame, notice];
        ");
        let holder = js_sys::Array::from(&listener.call1(&JsValue::NULL, &mirror_key.clone().into()).unwrap());
        let notice = wasm_bindgen_futures::JsFuture::from(js_sys::Promise::resolve(&holder.get(1)));
        let (loading, entered) = oneshot::channel();
        let (release, waiting) = oneshot::channel();
        TRUST_MIRROR_PAUSES.with(|hooks| assert!(hooks.borrow_mut().insert(topic, (loading, waiting)).is_none()));
        let node = Node::bind(SecretKey::generate()).await.unwrap();
        let mesh = node.join(secret, None, &[]).await.unwrap();
        let _inbox = inject_mesh_events(topic);
        set_active(GossipTreeSync::new(mesh, cache, Rc::new(|_| {}), auth));
        entered.await.unwrap();
        clear_active();
        let other = generate_secret();
        let other_topic = riftpipe_core::crypto::topic_from_secret(&other);
        let mesh = node.join(other, None, &[]).await.unwrap();
        let _other_inbox = inject_mesh_events(other_topic);
        set_active(GossipTreeSync::new(mesh, Syncer::new("new board"), Rc::new(|_| {}), Auth::new(DeviceKey::generate(), other_topic)));
        drop(release);
        with_recovery_lock(topic, move |lock| async move {
            let state = lock.load_or_new(device).await?;
            assert!(state.prepared_revoke().is_none());
            assert_eq!(state.cuts()[&target].revoke_id, revoke_id);
            assert!(state.accepted_trust().unwrap().iter().any(|entry| trust_entry_id(entry) == entry_id));
            Ok(())
        }).await.unwrap();
        clear_active();
        assert_eq!(store.get_item(&mirror_key).unwrap().as_deref(), Some(old_mirror.as_str()),
            "the departed topic posted its trust notification after the switch");
        let reopened = Auth::load_authoritative(DeviceKey::from_seed(&seed), topic, true).await.unwrap();
        assert!(reopened.trust.is_revoked(&target));
        let notice = select(notice, TimeoutFuture::new(5_000)).await;
        js_sys::Function::new_with_args("frame", "frame.remove()").call1(&JsValue::NULL, &holder.get(0)).unwrap();
        let Either::Left((Ok(notice), _)) = notice else { panic!("reopen did not post a trust storage notification"); };
        assert_eq!(notice.as_string(), store.get_item(&mirror_key).unwrap());
        let entries: Vec<TrustEntry> = decode_hex_postcard(&notice.as_string().unwrap()).unwrap();
        assert!(entries.iter().any(|entry| trust_entry_id(entry) == entry_id));
    }

    #[wasm_bindgen_test]
    async fn recovery_web_revoke_crash() {
        use riftpipe_core::{crypto::generate_secret, provenance::device_agent, sync::Syncer};
        let topic = generate_secret();
        let seed = [87; 32];
        let device = DeviceKey::from_seed(&seed).id();
        let target = DeviceKey::from_seed(&[88; 32]).id();
        let mut other = Syncer::new(device_agent(&target, 1));
        let mut sy = Syncer::new(device_agent(&device, 1));
        sy.receive(other.local_text("cut.md", "before removal\n").unwrap());
        let original_cut = sy.snapshot_revoked(target);
        let sy = Rc::new(RefCell::new(sy));
        let signer = Rc::new(RefCell::new(Auth::load_authoritative(DeviceKey::from_seed(&seed), topic, false).await.unwrap()));
        let session = Rc::new(());
        for action in [TrustAction::Claim, TrustAction::Grant(target)] {
            assert!(trust_action(topic, signer.clone(), sy.clone(), Rc::downgrade(&session), action).await.unwrap().0);
        }
        let old_mirror = local_storage().unwrap().get_item(&trust_store_key(&topic)).unwrap().unwrap();
        let old_epochs = signer.borrow().epochs.announces().len();
        crate::recovery::abort_next_write(topic);
        let refused = trust_action(topic, signer.clone(), sy.clone(), Rc::downgrade(&session), TrustAction::Revoke(target)).await;
        assert!(matches!(refused, Err(e) if e.as_string().as_deref() == Some(SAVE_REVOKE_ERROR)));
        assert!(signer.borrow().trust.is_authorized(&target));
        assert_eq!(signer.borrow().epochs.announces().len(), old_epochs, "refused revoke cannot rotate or dispatch");

        let intent = RevokeIntent::new(signer.borrow().prepare_revoke(target).unwrap(), original_cut.clone());
        let exact = trust_entry_id(&intent.entry);
        let id = intent.id;
        with_recovery_lock(topic, move |lock| async move {
            lock.update(device, move |s| {
                let authoritative = ordered_auth(topic, seed, s.accepted_trust().unwrap())?;
                s.prepare_revoke(intent, &authoritative.trust).map_err(storage_error)
            }).await
        }).await.unwrap(); // stop after prepare, before the mirror and dispatch
        drop((session, signer));
        assert_eq!(local_storage().unwrap().get_item(&trust_store_key(&topic)).unwrap().as_deref(), Some(old_mirror.as_str()));

        with_recovery_lock(topic, move |lock| async move {
            let state = load_trust_locked(&lock, topic, device, || true).await?;
            assert_eq!(state.cuts()[&target].revoke_id, id);
            assert_eq!(state.cuts()[&target].cut, original_cut);
            assert!(state.accepted_trust().unwrap().iter().any(|e| trust_entry_id(e) == exact));
            Ok(())
        }).await.unwrap(); // stop again after updating the mirror, before any dispatch
        let waiting = Rc::new(RefCell::new(Auth::load_authoritative(DeviceKey::from_seed(&seed), topic, true).await.unwrap()));
        assert!(waiting.borrow().trust.is_revoked(&target));
        let session = Rc::new(());
        assert!(trust_action(topic, waiting.clone(), sy.clone(), Rc::downgrade(&session), TrustAction::Grant(target)).await.unwrap().0);
        // A lagged storage notice carries no authority over the ordered IDB log.
        local_storage().unwrap().set_item(&trust_store_key(&topic), &old_mirror).unwrap();
        trust_action(topic, waiting.clone(), sy, Rc::downgrade(&session), TrustAction::Refresh).await.unwrap();
        assert!(waiting.borrow().trust.is_authorized(&target));
        with_recovery_lock(topic, move |lock| async move {
            let Lookup::Found(s) = lock.load(device).await else { panic!("missing board") };
            assert!(!s.cuts().contains_key(&target));
            assert_eq!(s.accepted_trust().unwrap().iter().filter(|e| trust_entry_id(e) == exact).count(), 1);
            Ok(())
        }).await.unwrap();
    }


}
