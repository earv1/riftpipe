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

/// What travels over the gossip topic — the shared wire type, single-sourced in
/// core so native and browser peers speak the same layout.
use riftpipe_core::sync::MeshMsg;

use riftpipe_core::epoch::{board_mode, AccessMode, AccessResend, Admit, AuthResend, EpochAnnounce, EpochBook, Ingested, Writer};
use riftpipe_core::identity::{passkey_link_challenge, DeviceKey, Role, TrustEntry, TrustLog};
use riftpipe_core::passkey::{PasskeyAssertion, PasskeyCredential};
use riftpipe_core::onboard::{clean_name, is_canonical_name, JoinRequest};
use riftpipe_core::provenance::{LateMark, LateMarks};
use riftpipe_core::recovery::{Lookup, RecoveryState, RevokeIntent};
use crate::recovery::{with_recovery_lock, RecoveryLock};
use std::{cell::RefCell, rc::{Rc, Weak}};
use wasm_bindgen::JsValue;
use riftpipe_core::sync::{Applied, Change, SyncMsg};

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
            let state = load_trust_locked(&lock, topic, a.my_id()).await?;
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

/// Finish an already accepted revoke before doing anything with a newer trust entry.
async fn load_trust_locked(lock: &RecoveryLock, topic: [u8; 32], device: [u8; 32]) -> Result<RecoveryState, JsValue> {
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
    // Notification mirror only. Rewriting the same value sends no storage event.
    store_hex_postcard(&trust_store_key(&topic), &state.accepted_trust().expect("initialized trust"));
    mirror_settled_legacy_cuts(topic, &state);
    Ok(state)
}

// Transitional bridge, only until browser text has switched to the v2 executor.
// Preserve a v1 watermark for the same cut; don't import v1 into authoritative state.
fn mirror_settled_legacy_cuts(topic: [u8; 32], state: &RecoveryState) {
    let mut marks = load_late(&topic);
    marks.marks.retain(|m| state.cuts().contains_key(&m.device));
    for (device, active) in state.cuts() {
        if marks.marks.iter().any(|m| m.device == *device) { continue; }
        marks.marks.push(LateMark {
            device: *device,
            held: active.cut.paths.iter().map(|(p, c)| (p.clone(), c.ends.clone())).collect(),
            origins: active.cut.paths.iter().map(|(p, c)| (p.clone(), c.origin.clone())).collect(),
            pending: Vec::new(),
        });
    }
    store_late(&topic, &marks);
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
    action: TrustAction, session: &Weak<()>,
) -> Result<(bool, Accepted), JsValue> {
    let (seed, device, claimed, pending) = {
        let a = au.borrow();
        (a.identity.seed(), a.my_id(), a.claimed_hint, a.deferred_trust.clone())
    };
    let mut state = load_trust_locked(lock, topic, device).await?;
    if session.strong_count() == 0 { return Ok((false, Accepted::default())); }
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
            state = load_trust_locked(lock, topic, device).await?;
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
            store_hex_postcard(&trust_store_key(&topic), &state.accepted_trust().expect("initialized trust"));
            mirror_settled_legacy_cuts(topic, &state);
        }
    }
    if session.strong_count() == 0 { return Ok((false, Accepted::default())); }
    let mut a = au.borrow_mut();
    let mut acc = a.install_trust(&state, deferred, rotate);
    sent.append(&mut acc.send);
    acc.send = sent;
    Ok((ok, acc))
}

async fn trust_action(
    topic: [u8; 32], au: Rc<RefCell<Auth>>, sy: Rc<SyncerCell>, session: Weak<()>, action: TrustAction,
) -> Result<(bool, Accepted), JsValue> {
    let public_error = if matches!(action, TrustAction::Revoke(_)) { SAVE_REVOKE_ERROR } else { SAVE_AUTH_ERROR };
    with_recovery_lock(topic, move |lock| async move {
        update_trust_locked(&lock, topic, &au, &sy, action, &session).await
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

/// localStorage key prefix: `riftpipe:late:v1:<hex topic>` = `hex(LateMarks::encode())`, the
/// revoker's late marks for the board (plan-provenance.md), shared by every tab of this device.
const LATE_STORE_PREFIX: &str = "riftpipe:late:v1:";

fn late_store_key(topic: &[u8; 32]) -> String {
    format!("{LATE_STORE_PREFIX}{}", hex32(topic))
}

/// The board's stored late marks; the default if absent or undecodable.
pub(crate) fn load_late(topic: &[u8; 32]) -> LateMarks {
    let Some(hex) = local_storage().and_then(|s| s.get_item(&late_store_key(topic)).ok().flatten()) else {
        return LateMarks::default();
    };
    let bytes: Vec<u8> = (0..hex.len() / 2)
        .filter_map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok())
        .collect();
    LateMarks::decode(&bytes).unwrap_or_default()
}

/// Persist the board's late marks. `false` if localStorage refused (quota) or is missing.
pub(crate) fn store_late(topic: &[u8; 32], marks: &LateMarks) -> bool {
    let Some(store) = local_storage() else { return false };
    let hex: String = marks.encode().iter().map(|b| format!("{b:02x}")).collect();
    store.set_item(&late_store_key(topic), &hex).is_ok()
}

type SyncerCell = std::cell::RefCell<riftpipe_core::sync::Syncer>;
type HeldText = std::collections::BTreeMap<String, Option<riftpipe_core::sync::TextEditBase>>;

thread_local! {
    /// Boards whose syncer's late marks changed but couldn't be stored; never reload the stale store over them.
    static LATE_UNSAVED: std::cell::RefCell<std::collections::HashSet<[u8; 32]>> = Default::default();
    // The store snapshot the syncer edited; use it to retry just these edits, not replace the store.
    static LATE_BASE: std::cell::RefCell<std::collections::HashMap<[u8; 32], LateMarks>> = Default::default();
    /// Per board: only paths whose compensation couldn't land while the marks were unsaved.
    static LATE_HELD: std::cell::RefCell<std::collections::HashMap<[u8; 32], HeldText>> = Default::default();
}

fn late_unsaved(topic: &[u8; 32]) -> bool {
    LATE_UNSAVED.with(|u| u.borrow().contains(topic))
}

fn late_write_held(topic: [u8; 32], path: &str) -> bool {
    LATE_HELD.with(|h| h.borrow().get(&topic).is_some_and(|paths| paths.contains_key(path)))
}

fn hold_late_write(topic: [u8; 32], path: String, base: Option<riftpipe_core::sync::TextEditBase>) {
    LATE_HELD.with(|h| {
        h.borrow_mut().entry(topic).or_default().entry(path).or_insert(base);
    });
}

fn edit_held_text(topic: [u8; 32], sy: &SyncerCell, path: &str, content: &str) -> bool {
    LATE_HELD.with(|h| {
        let mut h = h.borrow_mut();
        let Some(base) = h.get_mut(&topic).and_then(|paths| paths.get_mut(path)) else { return false };
        let mut sy = sy.borrow_mut();
        if !base.as_mut().is_some_and(|base| sy.edit_held_text(path, content, base)) {
            sy.local_text(path, content);
        }
        true
    })
}

fn late_write_blocked(topic: [u8; 32], sy: &riftpipe_core::sync::Syncer, path: &str) -> bool {
    late_write_held(topic, path) || sy.has_pending_compensation(path)
}

fn publishable_full_state(topic: [u8; 32], sy: &riftpipe_core::sync::Syncer) -> Vec<SyncMsg> {
    sy.full_state().into_iter().filter(|m| m.path().is_none_or(|p| !late_write_blocked(topic, sy, p))).collect()
}

fn load_late_into(topic: [u8; 32], sy: &mut riftpipe_core::sync::Syncer) {
    let base = load_late(&topic);
    sy.set_late_marks(base.clone());
    LATE_BASE.with(|b| b.borrow_mut().insert(topic, base));
}

fn merge_late_retry(base: &LateMarks, changed: &LateMarks, mut stored: LateMarks) -> LateMarks {
    // These removals came from authorization, so also remove a mark a sibling updated.
    stored.marks.retain(|current| {
        !base.marks.iter().any(|m| m.device == current.device)
            || changed.marks.iter().any(|m| m.device == current.device)
    });
    for mark in &changed.marks {
        let before = base.marks.iter().find(|m| m.device == mark.device);
        if before == Some(mark) {
            continue;
        }
        let current = stored.marks.iter_mut().find(|m| m.device == mark.device);
        match (before, current) {
            (None, None) => stored.marks.push(mark.clone()),
            (Some(before), Some(current)) if before == current => *current = mark.clone(),
            // Keep a sibling's snapshot or re-grant rather than overwriting it with a stale mark.
            _ => {}
        }
    }
    stored
}

/// Store the syncer's late marks if they changed (or a past store failed). `false` while unsaved.
fn persist_late(topic: [u8; 32], sy: &SyncerCell) -> bool {
    if sy.borrow_mut().take_late_dirty() {
        LATE_UNSAVED.with(|u| u.borrow_mut().insert(topic));
    }
    if !late_unsaved(&topic) {
        return true;
    }
    let stored = load_late(&topic);
    let merged = LATE_BASE.with(|b| {
        let mut b = b.borrow_mut();
        let base = b.entry(topic).or_insert_with(|| stored.clone());
        merge_late_retry(base, sy.borrow().late_marks(), stored)
    });
    if store_late(&topic, &merged) {
        sy.borrow_mut().set_late_marks(merged.clone());
        LATE_BASE.with(|b| b.borrow_mut().insert(topic, merged));
        LATE_UNSAVED.with(|u| u.borrow_mut().remove(&topic));
        return true;
    }
    web_sys::console::warn_1(
        &"riftpipe: couldn't store the late-edit marks — holding the affected text writes".into(),
    );
    false
}

/// Load the stored marks into the compensator's syncer — unless they're unsaved here (the
/// in-memory marks are newer than the store then).
fn reload_late(topic: [u8; 32], sy: &SyncerCell) {
    if sy.borrow().is_compensator() && !late_unsaved(&topic) {
        load_late_into(topic, &mut sy.borrow_mut());
    }
}

/// A pending (not yet durable) compensation of what `a` saves: its path. Its replies must wait
/// until the record write lands ([`send_when_landed`]).
fn compensation_pending(sy: &SyncerCell, a: &Applied) -> Option<String> {
    let path = a.save.as_ref()?;
    sy.borrow().has_pending_compensation(path).then(|| path.clone())
}

/// Once `path`'s queued file + record writes on board `topic` have landed: drop the pending
/// compensations its record holds, store the marks, then queue `msgs` (if the write is still
/// stuck, nothing is sent: anti-entropy carries the compensation later).
fn send_when_landed(
    topic: [u8; 32],
    sy: std::rc::Rc<SyncerCell>,
    out: Option<Out>,
    path: String,
    msgs: Vec<(Option<String>, MeshMsg)>,
) {
    wasm_bindgen_futures::spawn_local(async move {
        crate::opfs::writes_settled(topic, Some(&path)).await;
        if crate::opfs::write_queued(topic, &path) {
            web_sys::console::warn_1(&format!("riftpipe: {path} is still being written — compensation not sent yet").into());
            return;
        }
        if let Some(rec) = crate::opfs::read_record(&topic, &path).await {
            sy.borrow_mut().late_record_saved(&rec);
        }
        persist_late(topic, &sy);
        if late_write_blocked(topic, &sy.borrow(), &path) {
            hold_late_write(topic, path.clone(), None);
            return;
        }
        if let Some(out) = out {
            for (key, m) in &msgs {
                out.push(Scope::Swarm, key.clone(), m);
            }
        }
    });
}

thread_local! {
    /// Per board: `false` = this tab asked for the compensator Web Lock, `true` = holds it.
    static LATE_LOCKS: std::cell::RefCell<std::collections::HashMap<[u8; 32], bool>> = Default::default();
}

/// How this tab got board `topic`'s compensator lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LateLockGrant {
    /// It was free when asked (no other tab of this device held it), or this tab holds it already.
    Free,
    /// Another tab held it; it passed to this live tab when that one closed.
    AfterWait,
}

/// Wait until this tab is board `topic`'s compensator: the Web Lock `riftpipe-late-<hex topic>`,
/// held until the tab closes, so only one tab per device ever compensates. `None` if the
/// browser has no Web Locks API (this tab then never compensates).
pub(crate) async fn acquire_late_lock(topic: [u8; 32]) -> Option<LateLockGrant> {
    loop {
        match LATE_LOCKS.with(|l| l.borrow().get(&topic).copied()) {
            Some(true) => return Some(LateLockGrant::Free),
            Some(false) => gloo_timers::future::TimeoutFuture::new(50).await,
            None => {
                LATE_LOCKS.with(|l| l.borrow_mut().insert(topic, false));
                break;
            }
        }
    }
    let name = format!("riftpipe-late-{}", hex32(&topic));
    let grant = match request_web_lock(&name, true).await {
        Some(true) => Some(LateLockGrant::Free),
        Some(false) => request_web_lock(&name, false).await.filter(|got| *got).map(|_| LateLockGrant::AfterWait),
        None => None,
    };
    LATE_LOCKS.with(|l| match grant {
        Some(_) => l.borrow_mut().insert(topic, true),
        None => l.borrow_mut().remove(&topic),
    });
    grant
}

/// `navigator.locks.request(name, {ifAvailable}, cb)`, held until the tab closes once granted.
/// `Some(true)` once held; `Some(false)` if `if_available` and another context holds it; `None`
/// without the Web Locks API.
async fn request_web_lock(name: &str, if_available: bool) -> Option<bool> {
    use wasm_bindgen::JsCast;
    let window = web_sys::window()?;
    let locks = js_sys::Reflect::get(&window.navigator(), &"locks".into()).ok().filter(|l| !l.is_undefined() && !l.is_null())?;
    let request = js_sys::Reflect::get(&locks, &"request".into()).ok()?.dyn_into::<js_sys::Function>().ok()?;
    let (tx, rx) = futures_channel::oneshot::channel::<bool>();
    let granted = wasm_bindgen::closure::Closure::once_into_js(move |lock: wasm_bindgen::JsValue| -> js_sys::Promise {
        let held = !lock.is_null();
        let _ = tx.send(held);
        if held {
            js_sys::Promise::new(&mut |_, _| {})
        } else {
            js_sys::Promise::resolve(&wasm_bindgen::JsValue::UNDEFINED)
        }
    });
    let options = js_sys::Object::new();
    js_sys::Reflect::set(&options, &"ifAvailable".into(), &if_available.into()).ok()?;
    request.call3(&locks, &name.into(), &options, &granted).ok()?;
    rx.await.ok()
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
    on_merged: crate::tree_sync::OnChange,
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

/// Persist `path`'s durable record for board `topic` after a merge — call right
/// after `on_merged` (which queues the file op), so the record is written after it.
/// No state left for the path (the syncer holds nothing): its record is removed.
fn save_record(topic: [u8; 32], sy: &std::cell::RefCell<riftpipe_core::sync::Syncer>, path: &str) {
    if riftpipe_core::sync::is_wal_path(path) {
        return; // a `.wal` file is its own durable state
    }
    let rec = sy.borrow().durable(path);
    match rec {
        Some(rec) => crate::opfs::queue_record(topic, &rec),
        None => crate::opfs::queue_record_removal(topic, path.to_string()),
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

/// Land what receive produced: the change first (queued file op), then its record.
fn land(
    topic: [u8; 32],
    sy: &std::cell::RefCell<riftpipe_core::sync::Syncer>,
    on_merged: &dyn Fn(Change),
    a: Applied,
) -> Vec<SyncMsg> {
    if let Some(Change::Write { path, bytes }) = &a.change {
        let pending = sy.borrow().has_pending_compensation(path);
        if pending {
            if crate::opfs::write_queued(topic, path) {
                // Don't replace the fingerprint for a file whose write is still in flight.
                hold_late_write(topic, path.clone(), None);
                return Vec::new();
            }
            sy.borrow_mut().prepare_compensation_write(path, bytes);
            if !persist_late(topic, sy) {
                hold_late_write(topic, path.clone(), None);
                return Vec::new();
            }
        }
    }
    if let Some(c) = a.change {
        on_merged(c);
    }
    if let Some(p) = &a.save {
        save_record(topic, sy, p);
    }
    a.replies
}

/// Hold only paths with an unsaved compensation. Once the marks store, materialize those
/// paths from the current syncer, not from a merge result that may predate a user edit.
fn receive_tracked(topic: [u8; 32], sy: &SyncerCell, msg: SyncMsg) -> Vec<Applied> {
    reload_late(topic, sy);
    let base = msg.path().and_then(|path| {
        let s = sy.borrow();
        s.is_compensator().then(|| s.text_edit_base(path)).flatten()
    });
    let mut a = sy.borrow_mut().receive(msg);
    if let Some(path) = a.save.as_ref().filter(|p| sy.borrow().has_pending_compensation(p) && crate::opfs::write_queued(topic, p)) {
        hold_late_write(topic, path.clone(), base);
        persist_late(topic, sy);
        return Vec::new();
    }
    if !persist_late(topic, sy) {
        if let Some(path) = a.save.as_ref().filter(|p| late_write_held(topic, p) || sy.borrow().has_pending_compensation(p)) {
            hold_late_write(topic, path.clone(), base);
            return Vec::new();
        }
        a.replies.retain(|m| m.path().is_none_or(|p| !late_write_blocked(topic, &sy.borrow(), p)));
        return vec![a];
    }
    let held = LATE_HELD.with(|h| {
        let mut h = h.borrow_mut();
        let Some(paths) = h.get_mut(&topic) else { return Vec::new() };
        let ready: Vec<_> = paths.keys().filter(|path| !crate::opfs::write_queued(topic, path)).cloned().collect();
        for path in &ready { paths.remove(path); }
        ready
    });
    let mut out: Vec<_> = held.iter().map(|path| sy.borrow().current_text_write(path)).collect();
    if a.save.as_ref().is_none_or(|path| !held.contains(path) && !late_write_held(topic, path)) {
        a.replies.retain(|m| m.path().is_none_or(|p| {
            !held.iter().any(|path| path == p) && (a.save.as_deref() == Some(p) || !late_write_blocked(topic, &sy.borrow(), p))
        }));
        out.push(a);
    }
    out
}

/// A trust change may have re-granted a revoked device: drop its marks (store + compensator).
#[cfg(test)]
fn retain_late_marks(topic: [u8; 32], sy: &SyncerCell, au: &std::cell::RefCell<Auth>) {
    if !late_unsaved(&topic) {
        load_late_into(topic, &mut sy.borrow_mut());
    }
    let a = au.borrow();
    sy.borrow_mut().retain_late(|d| a.trust.is_authorized(d));
    drop(a);
    persist_late(topic, sy);
}

/// We signed a revoke of `device`: snapshot what this tab holds of it into the board's marks
/// (the store's, or — unsaved here — the compensator's own) and store them.
#[cfg(test)]
fn mark_revoked_in_store(topic: [u8; 32], sy: &SyncerCell, device: [u8; 32]) {
    if !late_unsaved(&topic) {
        load_late_into(topic, &mut sy.borrow_mut());
    }
    sy.borrow_mut().mark_revoked(device);
    persist_late(topic, sy);
}

/// Land each receive result, then sign its replies and hand them to `send` — or, for a
/// compensation not yet durable, queue them once its write lands ([`send_when_landed`]).
fn land_all(
    topic: [u8; 32],
    sy: &std::rc::Rc<SyncerCell>,
    au: &std::cell::RefCell<Auth>,
    on_merged: &dyn Fn(Change),
    out: &Out,
    results: Vec<Applied>,
    mut send: impl FnMut(Option<String>, MeshMsg),
) {
    for a in results {
        let hold = compensation_pending(sy, &a);
        let replies = land(topic, sy, on_merged, a);
        let signed: Vec<(Option<String>, MeshMsg)> = {
            let a = au.borrow();
            replies.into_iter().filter_map(|r| { let key = coalesce_key(&r); a.sign(r).map(|m| (key, m)) }).collect()
        };
        match hold {
            Some(path) => send_when_landed(topic, sy.clone(), Some(out.clone()), path, signed),
            None => {
                for (key, m) in signed {
                    send(key, m);
                }
            }
        }
    }
}

/// Act on auth output produced outside the receive loop: apply its content
/// (firing `on_merged`), then queue its messages, the replies, and (if asked)
/// our full state — all signed/sealed, in order.
fn apply_and_broadcast(
    topic: [u8; 32],
    acc: Accepted,
    sy: &std::rc::Rc<SyncerCell>,
    au: &std::cell::RefCell<Auth>,
    on_merged: &dyn Fn(Change),
    out: &Out,
) {
    let mut msgs = acc.send;
    let defer = au.borrow().view_only();
    sy.borrow_mut().set_defer_conflicts(defer);
    for msg in acc.apply {
        let results = receive_tracked(topic, sy, msg);
        land_all(topic, sy, au, on_merged, out, results, |_, m| msgs.push(m));
    }
    // A reader's request: answered, never trusted (see `Syncer::receive_untrusted_read`).
    for msg in acc.read_only {
        let mut replies = sy.borrow_mut().receive_untrusted_read(msg).replies;
        replies.retain(|m| m.path().is_none_or(|p| !late_write_blocked(topic, &sy.borrow(), p)));
        let a = au.borrow();
        msgs.extend(replies.into_iter().filter_map(|r| a.sign(r)));
    }
    if acc.send_full_state {
        let full = publishable_full_state(topic, &sy.borrow());
        let a = au.borrow();
        msgs.extend(full.into_iter().filter_map(|m| a.sign(m)));
    }
    out.swarm_all(msgs);
}

/// The sync's one outbound queue (see `core::outqueue`) + the drain task's wakeup.
#[derive(Clone)]
struct Out {
    q: std::rc::Rc<std::cell::RefCell<OutQueue>>,
    wake: futures_channel::mpsc::UnboundedSender<()>,
}

impl Out {
    fn push(&self, scope: Scope, key: Option<String>, m: &MeshMsg) {
        self.q.borrow_mut().push(scope, key, m);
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

/// Seal + send queued messages one at a time (frames back-to-back), until every
/// `Out` is dropped. Every frame is AEAD-sealed so only link-holders can
/// read/inject. A failed send must not kill the session (anti-entropy repairs
/// it), but it must be VISIBLE — a silently dropped broadcast reads as "synced".
fn spawn_drain(
    sender: GossipSender,
    cipher: std::rc::Rc<riftpipe_core::crypto::MeshCipher>,
    q: std::rc::Rc<std::cell::RefCell<OutQueue>>,
    mut wake: futures_channel::mpsc::UnboundedReceiver<()>,
) {
    wasm_bindgen_futures::spawn_local(async move {
        while wake.next().await.is_some() {
            loop {
                let next = q.borrow_mut().pop();
                let Some((scope, frames)) = next else { break };
                for b in frames {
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

/// Fire `riftpipe:mesh-status` on `window` with `detail` (a status JSON) so any
/// app on the library can render a status pill.
fn dispatch_status(detail: &str) {
    if let Some(w) = web_sys::window() {
        let init = web_sys::CustomEventInit::new();
        init.set_detail(&wasm_bindgen::JsValue::from_str(detail));
        if let Ok(ev) = web_sys::CustomEvent::new_with_event_init_dict("riftpipe:mesh-status", &init) {
            let _ = w.dispatch_event(&ev);
        }
    }
}

/// Store `(state, peers)` in `cell` and announce it, changed or not — a new
/// session's first status must reach the app even if it equals the cell's
/// initial value (the pill may still show the previous board's).
fn publish_status(cell: &std::cell::RefCell<(LinkState, usize)>, state: LinkState, peers: usize) {
    *cell.borrow_mut() = (state, peers);
    dispatch_status(&status_json(state, peers));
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

async fn begin_compensating(
    topic: [u8; 32], sy: &std::rc::Rc<SyncerCell>, on_merged: &dyn Fn(Change), grant: LateLockGrant,
) {
    let mut checked = std::collections::HashSet::new();
    let mut restored = Vec::new();
    if grant == LateLockGrant::AfterWait {
        let paths: std::collections::BTreeSet<_> = load_late(&topic).marks.into_iter()
            .flat_map(|mark| mark.pending.into_iter().map(|p| p.path)).collect();
        for path in paths {
            crate::opfs::writes_settled(topic, Some(&path)).await;
            let Some(rec) = crate::opfs::read_record(&topic, &path).await else { continue };
            let bytes = crate::opfs::read_path_bytes_in(&topic, &path).await;
            let agent = format!("{}~opfs-{}", sy.borrow().agent(), crate::tree_sync::random_u64());
            let mut disk = riftpipe_core::sync::Syncer::new(&agent);
            if matches!(disk.restore(rec, bytes.as_deref(), js_sys::Date::now() as u64), riftpipe_core::sync::Restored::Unusable) {
                continue;
            }
            checked.insert(path);
            restored.extend(disk.full_state());
        }
    }
    let writes = {
        let mut s = sy.borrow_mut();
        load_late_into(topic, &mut s);
        for msg in restored {
            s.receive(msg);
        }
        s.set_compensator(true);
        match grant {
            LateLockGrant::Free => s.settle_late(),
            LateLockGrant::AfterWait => s.settle_late_after_takeover(&checked),
        }
        s.compensate_all()
    };
    if !persist_late(topic, sy) {
        for write in writes {
            hold_late_write(topic, write.path, Some(write.base));
        }
        return;
    }
    for riftpipe_core::sync::CompensatedText { path, bytes, .. } in writes {
        let _ = land(topic, sy, on_merged, Applied {
            change: Some(Change::Write { path: path.clone(), bytes }), replies: Vec::new(), save: Some(path.clone()),
        });
        send_when_landed(topic, sy.clone(), None, path, Vec::new());
    }
}

impl GossipTreeSync {
    pub fn new(
        mesh: Mesh,
        syncer: riftpipe_core::sync::Syncer,
        on_merged: crate::tree_sync::OnChange,
        auth: Auth,
    ) -> GossipTreeSync {
        use std::cell::RefCell;
        use std::rc::Rc;
        let my_id = *mesh.my_id().as_bytes();
        let (sender, mut receiver, bootstrap, cipher, node, rendezvous) = mesh.into_parts();
        let (stop_tx, stop_rx) = futures_channel::oneshot::channel::<()>();
        let syncer = Rc::new(RefCell::new(syncer));
        let neighbors = Rc::new(RefCell::new(std::collections::BTreeSet::new()));
        let routing = Rc::new(RefCell::new(std::collections::BTreeMap::new()));
        let versions = Rc::new(RefCell::new(riftpipe_core::sync::VersionMonitor::new()));
        let topic = auth.topic;
        let on_merged_storage = on_merged.clone();
        let on_merged_session = on_merged.clone();
        let auth = Rc::new(RefCell::new(auth));
        let session = Rc::new(());
        let recv_session = Rc::downgrade(&session);
        {
            let (sy, on_merged, topic) = (syncer.clone(), on_merged.clone(), topic);
            wasm_bindgen_futures::spawn_local(async move {
                let Some(grant) = acquire_late_lock(topic).await else { return };
                begin_compensating(topic, &sy, &*on_merged, grant).await;
            });
        }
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
        spawn_drain(sender.clone(), cipher.clone(), queue.clone(), wake_rx);
        let out = Out { q: queue, wake: wake_tx };
        let stats = Rc::new(std::cell::Cell::new(MeshStats::default()));

        let (sy, nb, rt, vs, snd, cph, au, st, ot, ms) = (
            syncer.clone(),
            neighbors.clone(),
            routing.clone(),
            versions.clone(),
            sender.clone(),
            cipher.clone(),
            auth.clone(),
            status.clone(),
            out.clone(),
            stats.clone(),
        );
        wasm_bindgen_futures::spawn_local(async move {
            let out = ot;
            // Mirror the library's authoritative neighbor set into the shared
            // cell (for the `connectedPeers()` debug accessor + Presence).
            let snapshot = |receiver: &GossipReceiver| -> Vec<[u8; 32]> {
                receiver.neighbors().map(|n| *n.as_bytes()).collect()
            };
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
                Stop,
                Tick,
                Ae,
                Net(Option<bool>),
                Ev(Option<Result<Event, iroh_gossip::Error>>),
            }
            let mut stop = stop_rx.fuse();
            loop {
                let wake = futures_util::select! {
                    _ = stop => Wake::Stop,
                    _ = ticks.next() => Wake::Tick,
                    _ = ae_ticks.next() => Wake::Ae,
                    n = net_rx.next() => Wake::Net(n),
                    ev = receiver.next().fuse() => Wake::Ev(ev),
                };
                let ev = match wake {
                    Wake::Stop => break,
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
                        let Ok((_, acc)) = trust_action(topic, au.clone(), sy.clone(), recv_session.clone(), TrustAction::Refresh).await else { continue };
                        if recv_session.strong_count() == 0 { break; }
                        apply_and_broadcast(topic, acc, &sy, &au, &*on_merged, &out);
                        let nbrs = snapshot(&receiver);
                        let gen = sy.borrow().generation();
                        // Neighbors-only, or swarm-wide once a neighbor stayed
                        // silent (see `AE_ESCALATE_AFTER`).
                        if let Some(scope) = ae.poll(now, gen, &nbrs) {
                            let hello = sy.borrow().hello();
                            let mm = au.borrow().sign(hello);
                            if let Some(mm) = mm {
                                out.push(scope, None, &mm);
                            }
                        }
                        publish_stats(&ae, lagged, seen_evictions, &out.q.borrow());
                        continue;
                    }
                    Wake::Net(Some(on)) => {
                        online = on;
                        if on {
                            rejoin.on_online(js_sys::Date::now() as u64);
                        }
                        let n = snapshot(&receiver).len();
                        emit_status(&st, link_state(n, ever, online), n);
                        continue;
                    }
                    Wake::Net(None) => continue,
                    Wake::Ev(Some(Ok(ev))) => ev,
                    Wake::Ev(_) => break,
                };
                match ev {
                    Event::Received(m) => {
                        let from = *m.delivered_from.as_bytes();
                        let direct = m.scope.is_direct();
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
                                rt.borrow_mut().insert(id, neighbors);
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
                                let Ok((_, mut acc)) = trust_action(topic, au.clone(), sy.clone(), recv_session.clone(), action).await else { continue };
                                if recv_session.strong_count() == 0 { break; }
                                if let Some(other) = other { acc.merge(au.borrow_mut().accept(other)); }
                                mark_claimed_if_due(&au, topic);
                                for m in &acc.send {
                                    out.swarm(m);
                                }
                                // View-only: a doc seeded here must never win an origin conflict.
                                let defer = au.borrow().view_only();
                                sy.borrow_mut().set_defer_conflicts(defer);
                                for msg in acc.apply {
                                    // An applied Hello feeds anti-entropy: does the
                                    // sender agree with us, or must one side catch up?
                                    // Only a Hello straight from its sender says how
                                    // that neighbor compares to us: a relayed (swarm)
                                    // one names the relayer in `delivered_from`.
                                    let cmp = sy.borrow().compare_hello(&msg).filter(|_| direct);
                                    if let Some(c) = cmp {
                                        ae.on_hello(js_sys::Date::now() as u64, from, c);
                                    }
                                    // Every reply goes swarm-wide — a Hello's too (see
                                    // `SyncMsg::Hello`: a neighbors-only reply can miss
                                    // a requester gossip holds as lazy).
                                    let results = receive_tracked(topic, &sy, msg);
                                    // A reply `Lww` is keyed: the same current-state
                                    // reply to several Hellos collapses while queued.
                                    land_all(topic, &sy, &au, &*on_merged, &out, results, |key, mm| {
                                        out.push(Scope::Swarm, key, &mm)
                                    });
                                }
                                // A link-holder's read request on a Viewer board: answered
                                // without trusting what it claims to hold. It still feeds
                                // anti-entropy, so a reader neighbor counts as answered.
                                let view_only = au.borrow().view_only();
                                for msg in acc.read_only {
                                    let cmp = sy.borrow().compare_hello(&msg).filter(|_| direct).and_then(|c| c.from_reader(view_only));
                                    if let Some(c) = cmp {
                                        ae.on_hello(js_sys::Date::now() as u64, from, c);
                                    }
                                    let mut replies = sy.borrow_mut().receive_untrusted_read(msg).replies;
                                    replies.retain(|m| m.path().is_none_or(|p| !late_write_blocked(topic, &sy.borrow(), p)));
                                    for r in replies {
                                        let key = coalesce_key(&r);
                                        let mm = au.borrow().sign(r);
                                        if let Some(mm) = mm {
                                            out.push(Scope::Swarm, key, &mm);
                                        }
                                    }
                                }
                                if acc.send_full_state {
                                    let full = publishable_full_state(topic, &sy.borrow());
                                    for msg in full {
                                        let key = coalesce_key(&msg);
                                        let mm = au.borrow().sign(msg);
                                        if let Some(mm) = mm {
                                            out.push(Scope::Swarm, key, &mm);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Event::NeighborUp(id) => {
                        let Ok((_, acc)) = trust_action(topic, au.clone(), sy.clone(), recv_session.clone(), TrustAction::Refresh).await else { continue };
                        if recv_session.strong_count() == 0 { break; }
                        apply_and_broadcast(topic, acc, &sy, &au, &*on_merged, &out);
                        let batch = neighbor_up_catchup(&au.borrow(), &sy.borrow(), my_id);
                        for (scope, key, m) in batch {
                            out.push(scope, key, &m);
                        }
                        ae.on_neighbor_up(js_sys::Date::now() as u64, *id.as_bytes());
                        let list = snapshot(&receiver);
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
                        let list = snapshot(&receiver);
                        *nb.borrow_mut() = list.iter().copied().collect();
                        // Total neighbor loss: hyparview refills only from its
                        // passive view — it never re-dials the bootstrap or the
                        // peers we remember. The tick arm retries with backoff.
                        rejoin.on_neighbors(list.len(), js_sys::Date::now() as u64);
                        emit_status(&st, link_state(list.len(), ever, online), list.len());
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
        // mesh may only ever see ONE presence from an old peer. The loop holds
        // a Weak so it dies with the sync (no timer leak past teardown).
        let weak_vs = Rc::downgrade(&versions);
        wasm_bindgen_futures::spawn_local(async move {
            loop {
                gloo_timers::future::TimeoutFuture::new(5_000).await;
                let Some(vs) = weak_vs.upgrade() else { break };
                for p in vs.borrow_mut().tick(js_sys::Date::now() as u64) {
                    report_mismatch(&p);
                }
            }
        });

        // Sibling tabs on this board persist claims/grants/revokes/epochs to
        // localStorage; their `storage` events feed them in here. Weak refs:
        // the listener must not keep a torn-down sync alive.
        let storage = {
            let (wsy, wau) = (Rc::downgrade(&syncer), Rc::downgrade(&auth));
            let (out, on_merged, session) = (out.clone(), on_merged_storage, Rc::downgrade(&session));
            StorageListener::add(move |ev: web_sys::StorageEvent| {
                let Some(key) = ev.key() else { return };
                if key != trust_store_key(&topic) && key != epoch_store_key(&topic) { return; }
                let (Some(sy), Some(au)) = (wsy.upgrade(), wau.upgrade()) else { return };
                let (out, on_merged, session) = (out.clone(), on_merged.clone(), session.clone());
                wasm_bindgen_futures::spawn_local(async move {
                    if let Ok((_, acc)) = trust_action(topic, au.clone(), sy.clone(), session.clone(), TrustAction::Refresh).await {
                        if session.strong_count() == 0 { return; }
                        mark_claimed_if_due(&au, topic);
                        apply_and_broadcast(topic, acc, &sy, &au, &*on_merged, &out);
                    }
                });
            })
        };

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
            on_merged: on_merged_session,
            _storage: storage,
            _node: node,
            _stop: stop_tx,
            status,
            _online,
            _offline,
        }
    }

    pub fn push_text(&self, path: &str, content: &str) {
        if edit_held_text(self.topic, &self.syncer, path, content) {
            return; // The app's file is already saved. Release will write and send the current text.
        }
        let msg = self.syncer.borrow_mut().local_text(path, content);
        if let Some(msg) = msg {
            save_local_record(self.topic, &self.syncer, path, content.as_bytes());
            let mm = self.auth.borrow().sign(msg);
            if self.syncer.borrow().has_pending_compensation(path) {
                send_when_landed(self.topic, self.syncer.clone(), Some(self.out.clone()), path.to_owned(), mm.into_iter().map(|m| (None, m)).collect());
            } else if let Some(mm) = mm {
                self.out.swarm(&mm);
            }
        }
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
        let msg = self.syncer.borrow_mut().local_delete(path);
        if late_write_held(self.topic, path) {
            return;
        }
        if let Some(msg) = msg {
            save_local_delete_record(self.topic, &self.syncer, path);
            let key = coalesce_key(&msg);
            let mm = self.auth.borrow().sign(msg);
            if self.syncer.borrow().has_pending_compensation(path) {
                send_when_landed(self.topic, self.syncer.clone(), Some(self.out.clone()), path.to_owned(), mm.into_iter().map(|m| (key.clone(), m)).collect());
            } else if let Some(mm) = mm {
                self.out.push(Scope::Swarm, key, &mm);
            }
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
    if old.is_some() {
        drop(old);
        dispatch_status(IDLE_STATUS);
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
        .map(|bs| (bs.topic, bs.auth.clone(), bs.syncer.clone(), bs.on_merged.clone(), bs.out.clone())));
    let Some((topic, au, sy, on_merged, out)) = captured else { return Ok(false) };
    let (ok, acc) = trust_action(topic, au.clone(), sy.clone(), session.clone(), action).await?;
    if session.strong_count() == 0 { return Ok(false); }
    mark_claimed_if_due(&au, topic);
    apply_and_broadcast(topic, acc, &sy, &au, &*on_merged, &out);
    Ok(ok)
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
fn neighbor_up_catchup(au: &Auth, sy: &riftpipe_core::sync::Syncer, my_id: [u8; 32]) -> Vec<(Scope, Option<String>, MeshMsg)> {
    let ours = riftpipe_core::sync::PROTOCOL_VERSION;
    let mut out = vec![(Scope::Swarm, None, MeshMsg::Version { id: my_id, proto: ours })];
    let auth_scope = if au.locked() { Scope::Swarm } else { Scope::Neighbors };
    out.extend(au.catchup().into_iter().map(|m| (auth_scope, None, m)));
    out.extend(au.read_request().map(|r| (Scope::Swarm, None, r)));
    out.extend(au.sign(sy.hello()).map(|h| (Scope::Swarm, None, h)));
    for msg in publishable_full_state(au.topic, sy) {
        let key = coalesce_key(&msg);
        out.extend(au.sign(msg).map(|m| (Scope::Neighbors, key, m)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasm_bindgen_test::*;

    /// The NeighborUp `Hello` goes swarm-wide (a neighbors-only one is lost on an
    /// edge both ends hold lazy); the full-state catch-up stays neighbors-only.
    #[wasm_bindgen_test]
    fn neighbor_up_hello_goes_swarm_wide() {
        let au = Auth::load(DeviceKey::from_seed(&[71; 32]), riftpipe_core::crypto::generate_secret());
        let mut sy = riftpipe_core::sync::Syncer::new("nu");
        sy.local_text("a.md", "alpha\n").expect("a local edit");
        let batch = neighbor_up_catchup(&au, &sy, [7; 32]);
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
        let batch = neighbor_up_catchup(&a, &sy, [7; 32]);
        let auth: Vec<Scope> = batch
            .iter()
            .filter(|(_, _, m)| matches!(m, MeshMsg::Trust(_) | MeshMsg::Epoch(_)))
            .map(|(s, _, _)| *s)
            .collect();
        assert!(auth.len() >= 2, "genesis + epoch 1: {auth:?}");
        assert!(auth.iter().all(|s| *s == Scope::Swarm), "{auth:?}");

        // A Viewer board too: a link-holder that missed it would never learn it's view-only.
        a.set_access(AccessMode::LinkViewer).expect("the owner opens it up");
        let batch = neighbor_up_catchup(&a, &sy, [7; 32]);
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
            Auth::load(DeviceKey::from_seed(&[83; 32]), riftpipe_core::crypto::topic_from_secret(&s2)),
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
    fn late_marks_round_trip_through_local_storage() {
        let topic = riftpipe_core::crypto::generate_secret();
        assert_eq!(load_late(&topic), LateMarks::default());
        let marks = LateMarks {
            marks: vec![riftpipe_core::provenance::LateMark {
                device: [3; 32],
                held: Default::default(),
                origins: Default::default(),
                pending: Vec::new(),
            }],
        };
        store_late(&topic, &marks);
        assert_eq!(load_late(&topic), marks);
        local_storage().unwrap().remove_item(&late_store_key(&topic)).unwrap();
    }

    #[wasm_bindgen_test]
    async fn the_late_lock_is_reentrant_within_a_tab() {
        let topic = riftpipe_core::crypto::generate_secret();
        assert_eq!(acquire_late_lock(topic).await, Some(LateLockGrant::Free));
        let again = Box::pin(acquire_late_lock(topic));
        let timeout = gloo_timers::future::TimeoutFuture::new(1000);
        match futures_util::future::select(again, timeout).await {
            futures_util::future::Either::Left((held, _)) => assert_eq!(held, Some(LateLockGrant::Free)),
            futures_util::future::Either::Right(_) => panic!("a second acquire in the same tab timed out"),
        }
    }

    /// Another context (a second tab) asking for a held compensator lock is refused; a tab that
    /// waited for it learns the lock passed to it (`AfterWait`) once the holder lets go.
    #[wasm_bindgen_test]
    async fn the_late_lock_excludes_another_tab_and_reports_a_handover() {
        use wasm_bindgen::JsCast;
        let topic = riftpipe_core::crypto::generate_secret();
        assert_eq!(acquire_late_lock(topic).await, Some(LateLockGrant::Free));
        let name = format!("riftpipe-late-{}", hex32(&topic));
        assert_eq!(request_web_lock(&name, true).await, Some(false), "a second holder is refused");

        let other = riftpipe_core::crypto::generate_secret();
        let hold = js_sys::Function::new_with_args(
            "name",
            "let release; const held = new Promise(r => release = r); navigator.locks.request(name, () => held); return release;",
        );
        let release = hold
            .call1(&wasm_bindgen::JsValue::NULL, &format!("riftpipe-late-{}", hex32(&other)).into())
            .unwrap()
            .dyn_into::<js_sys::Function>()
            .unwrap();
        sleep_ms(50).await;
        let waiting = wasm_bindgen_futures::JsFuture::from(wasm_bindgen_futures::future_to_promise(async move {
            Ok(wasm_bindgen::JsValue::from(acquire_late_lock(other).await == Some(LateLockGrant::AfterWait)))
        }));
        sleep_ms(100).await;
        assert_eq!(LATE_LOCKS.with(|l| l.borrow().get(&other).copied()), Some(false), "still waiting");
        release.call0(&wasm_bindgen::JsValue::NULL).unwrap();
        assert_eq!(waiting.await.unwrap().as_bool(), Some(true));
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
            let state = load_trust_locked(&lock, topic, device).await?;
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

    const LP: &str = "card.md";

    fn late_dev(n: u8) -> [u8; 32] {
        DeviceKey::from_seed(&[n; 32]).id()
    }

    /// `s`'s full state of `LP`.
    fn late_full(s: &riftpipe_core::sync::Syncer) -> Vec<SyncMsg> {
        s.full_state().into_iter().filter(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == LP)).collect()
    }

    /// R (the compensator tab, seed 111), member B (112) and the revoked C (113): R revokes C
    /// through `mark_revoked_in_store`, then C's late delete reaches B. Returns R and B's copy.
    fn late_board(topic: [u8; 32]) -> (std::rc::Rc<SyncerCell>, Vec<SyncMsg>) {
        use riftpipe_core::provenance::device_agent;
        use riftpipe_core::sync::Syncer;
        let mut r = Syncer::new(device_agent(&late_dev(111), 1));
        let mut b = Syncer::new(device_agent(&late_dev(112), 2));
        let mut c = Syncer::new(device_agent(&late_dev(113), 3));
        r.set_compensator(true);
        let seed = r.local_text(LP, "hello world\n").unwrap();
        let bytes = postcard::to_allocvec(&seed).unwrap();
        b.receive(postcard::from_bytes(&bytes).unwrap());
        c.receive(seed);
        let r = std::rc::Rc::new(std::cell::RefCell::new(r));
        mark_revoked_in_store(topic, &r, late_dev(113));
        let stored = load_late(&topic);
        assert_eq!(stored.marks.len(), 1, "revoke_device's marks reach the store");
        assert_eq!(stored.marks[0].device, late_dev(113));
        assert!(stored.marks[0].held.get(LP).is_none(), "C wrote nothing R held");
        let late = c.local_text(LP, "world\n").unwrap();
        b.receive(late);
        (r, late_full(&b))
    }

    #[wasm_bindgen_test]
    async fn recovery_web_takeover_missing_vs_error() {
        let topic = riftpipe_core::crypto::generate_secret();
        let (old, relay) = late_board(topic);
        for msg in relay { receive_tracked(topic, &old, msg); }
        assert!(load_late(&topic).marks[0].pending.len() == 1);
        drop(old);
        let takeover = Rc::new(SyncerCell::new(riftpipe_core::sync::Syncer::new("takeover")));
        begin_compensating(topic, &takeover, &|_| {}, LateLockGrant::AfterWait).await;
        assert!(takeover.borrow().durable(LP).is_some(), "confirmed Missing must recover exact first-card operations without a relay resend");
    }

    #[wasm_bindgen_test]
    fn recovery_web_equal_bytes_wait_for_ops() {
        let topic = riftpipe_core::crypto::generate_secret();
        let (r, relay) = late_board(topic);
        for msg in relay { receive_tracked(topic, &r, msg); }
        let au = Auth::load(DeviceKey::from_seed(&[111; 32]), topic);
        let messages = neighbor_up_catchup(&au, &r.borrow(), [7; 32]);
        assert!(!messages.iter().any(|(_, _, m)| matches!(m, MeshMsg::Sync(SyncMsg::Hello { versions, .. }) if versions.iter().any(|(p, _)| p == LP))),
            "Hello advertises undo operations before the canonical record is written");
    }

    #[wasm_bindgen_test]
    fn recovery_web_file_failure_keeps_teammate_text() {
        let topic = riftpipe_core::crypto::generate_secret();
        let (r, relay) = late_board(topic);
        let mut teammate = riftpipe_core::sync::Syncer::new("teammate");
        for msg in relay { teammate.receive(msg); }
        teammate.local_text(LP, "world from teammate\n");
        for msg in late_full(&teammate) { receive_tracked(topic, &r, msg); }
        // An installation failure leaves no saved edit base in the old driver.
        hold_late_write(topic, LP.into(), None);
        assert!(edit_held_text(topic, &r, LP, "hello world\nmy work\n"));
        let change = r.borrow().current_text_write(LP).change.unwrap();
        assert!(matches!(change, Change::Write { bytes, .. } if bytes.windows(8).any(|b| b == b"teammate")),
            "a save based on the old visible file must not delete the teammate's unseen text");
    }

    fn forget_late(topic: &[u8; 32]) {
        local_storage().unwrap().remove_item(&late_store_key(topic)).unwrap();
        LATE_UNSAVED.with(|u| u.borrow_mut().remove(topic));
        LATE_BASE.with(|b| b.borrow_mut().remove(topic));
        LATE_HELD.with(|h| h.borrow_mut().remove(topic));
    }

    #[wasm_bindgen_test]
    fn receive_tracked_compensates_and_stores_the_marks_first() {
        let topic = riftpipe_core::crypto::generate_secret();
        let (r, from_b) = late_board(topic);
        let mut results = Vec::new();
        for m in from_b {
            results.extend(receive_tracked(topic, &r, m));
        }
        assert_eq!(results.len(), 1);
        assert!(matches!(&results[0].change, Some(Change::Write { bytes, .. }) if bytes == b"hello world\n"));
        assert!(results[0].replies.iter().any(|m| matches!(m, SyncMsg::TextDelta { .. })), "the compensation");
        assert_eq!(compensation_pending(&r, &results[0]).as_deref(), Some(LP), "its replies wait for the write");
        let stored = load_late(&topic);
        assert_eq!(stored.marks[0].pending.len(), 1, "stored before anything lands");
        assert_eq!(&stored, r.borrow().late_marks());
        forget_late(&topic);
    }

    fn fill_late_test_storage() -> Vec<String> {
        let store = local_storage().unwrap();
        // Fill it to the last byte: chunks halve whenever one no longer fits.
        let mut fill = Vec::new();
        let mut size = 1usize << 20;
        while size > 0 && fill.len() < 1000 {
            let key = format!("riftpipe-test-fill-{}", fill.len());
            if store.set_item(&key, &"x".repeat(size)).is_ok() {
                fill.push(key);
            } else {
                size /= 2;
            }
        }
        fill
    }

    /// localStorage full: only the compensating path is held; the stale store isn't reloaded
    /// over the newer in-memory marks. Releasing it must land the latest edit, not the old result.
    #[wasm_bindgen_test]
    fn a_user_edit_survives_a_held_compensation() {
        let topic = riftpipe_core::crypto::generate_secret();
        let (r, from_b) = late_board(topic);
        let store = local_storage().unwrap();
        let fill = fill_late_test_storage();
        let mut teammate = riftpipe_core::sync::Syncer::new("teammate");
        for m in from_b {
            teammate.receive(m);
        }
        teammate.local_text(LP, "world from a teammate\n");
        let results: Vec<_> = late_full(&teammate).into_iter().flat_map(|m| receive_tracked(topic, &r, m)).collect();
        let still_full = !store_late(&topic, r.borrow().late_marks());
        let edited_held_text = edit_held_text(topic, &r, LP, "hello world\nmy work\n");
        let mut peer = riftpipe_core::sync::Syncer::new("another-card");
        let other = receive_tracked(topic, &r, peer.local_text("other.md", "another card\n").unwrap());
        for key in &fill {
            store.remove_item(key).unwrap();
        }
        assert!(still_full, "the test filled localStorage");
        assert!(edited_held_text);
        assert!(results.is_empty(), "the compensating path waits while its marks can't be stored");
        assert!(other.into_iter().any(|a| matches!(a.change, Some(Change::Write { path, .. }) if path == "other.md")),
            "an unrelated path does not wait");
        assert!(late_unsaved(&topic));
        assert!(load_late(&topic).marks[0].pending.is_empty(), "the store is stale");
        assert_eq!(r.borrow().late_marks().marks[0].pending.len(), 1);

        let hello = r.borrow().hello();
        let results = receive_tracked(topic, &r, hello);
        assert!(!late_unsaved(&topic));
        assert!(results.iter().any(|a| matches!(&a.change, Some(Change::Write { path, bytes })
            if path == LP && bytes == b"hello world from a teammate\nmy work\n")), "release lands both edits");
        assert!(results.iter().flat_map(|a| &a.replies).any(|m| matches!(m, SyncMsg::TextDelta { path, .. } if path == LP)),
            "the compensation is released with its updated file");
        assert_eq!(load_late(&topic).marks[0].pending.len(), 1, "the in-memory marks were stored, not replaced");
        forget_late(&topic);
    }

    #[wasm_bindgen_test]
    fn compensation_waits_for_the_record_in_replies_and_catchup() {
        let topic = riftpipe_core::crypto::generate_secret();
        let (r, from_b) = late_board(topic);
        for m in from_b {
            receive_tracked(topic, &r, m); // marks decide, but nothing has written the OPFS record
        }
        r.borrow_mut().local_text("other.md", "another card\n");
        let au = Auth::load(DeviceKey::from_seed(&[111; 32]), topic);
        let batch = neighbor_up_catchup(&au, &r.borrow(), [7; 32]);
        let paths: Vec<_> = batch.iter().filter_map(|(_, _, m)| match m {
            MeshMsg::Sync(SyncMsg::TextDelta { path, .. }) => Some(path.as_str()),
            _ => None,
        }).collect();
        assert_eq!(paths, vec!["other.md"], "catch-up only sends the unrelated path");
        let hello = SyncMsg::Hello { versions: Vec::new(), lww_versions: Vec::new() };
        let results = receive_tracked(topic, &r, hello);
        assert!(!results.iter().flat_map(|a| &a.replies).any(|m| m.path() == Some(LP)), "Hello replies wait");
        forget_late(&topic);
    }

    #[wasm_bindgen_test]
    fn retrying_a_mark_store_keeps_another_tabs_newer_marks() {
        let topic = riftpipe_core::crypto::generate_secret();
        let (r, _) = late_board(topic);
        let original_device = late_dev(113);
        let other_device = late_dev(117);
        let ours_device = late_dev(118);
        let fill = fill_late_test_storage();
        mark_revoked_in_store(topic, &r, ours_device);
        let store = local_storage().unwrap();
        for key in fill {
            store.remove_item(&key).unwrap();
        }
        assert!(late_unsaved(&topic));
        let mut sibling = riftpipe_core::sync::Syncer::new("sibling-tab");
        sibling.set_late_marks(load_late(&topic));
        sibling.mark_revoked(other_device);
        assert!(store_late(&topic, sibling.late_marks()));
        assert!(persist_late(topic, &r));
        let devices: std::collections::BTreeSet<_> = load_late(&topic).marks.into_iter().map(|m| m.device).collect();
        assert_eq!(devices, [original_device, other_device, ours_device].into_iter().collect());
        forget_late(&topic);
    }

    #[wasm_bindgen_test]
    async fn takeover_settles_pending_against_opfs_not_the_live_tab() {
        for record_landed in [false, true] {
            let topic = riftpipe_core::crypto::generate_secret();
            let (old, from_b) = late_board(topic);
            let tab = std::rc::Rc::new(SyncerCell::new(riftpipe_core::sync::Syncer::new("takeover")));
            for msg in from_b {
                let copy = postcard::from_bytes(&postcard::to_allocvec(&msg).unwrap()).unwrap();
                tab.borrow_mut().receive(copy);
                receive_tracked(topic, &old, msg);
            }
            let before = tab.borrow().durable(LP).unwrap();
            let after = old.borrow().durable(LP).unwrap();
            let (text, record) = if record_landed { ("hello world\n", &after) } else { ("world\n", &before) };
            crate::opfs::write_path_in(&topic, LP, text.as_bytes()).await.unwrap();
            crate::opfs::queue_record(topic, record);
            crate::opfs::flush_records().await;

            let writes = std::cell::RefCell::new(Vec::new());
            begin_compensating(topic, &tab, &|c| writes.borrow_mut().push(c), LateLockGrant::AfterWait).await;
            let state = tab.borrow().current_text_write(LP);
            assert!(matches!(state.change, Some(Change::Write { bytes, .. }) if bytes == b"hello world\n"),
                "the live tab resumes the undo immediately, landed={record_landed}");
            if record_landed {
                assert!(writes.borrow().is_empty(), "the old tab already wrote it");
                assert_eq!(tab.borrow().durable(LP).unwrap(), after, "reuse the saved CRDT ops, not a second undo");
            } else {
                assert_eq!(writes.borrow().len(), 1, "recompute the lost undo now");
            }
            crate::opfs::flush_records().await;
            forget_late(&topic);
        }
    }

    /// A re-grant drops the device's mark from the store and from the compensator's syncer;
    /// other devices' marks stay.
    #[wasm_bindgen_test]
    fn retain_late_marks_drops_a_regranted_device() {
        use riftpipe_core::provenance::{LateMark, LateMarks};
        let mut a = Auth::load(DeviceKey::from_seed(&[114; 32]), riftpipe_core::crypto::generate_secret());
        let mut m = Auth::load(DeviceKey::from_seed(&[115; 32]), a.topic);
        claim_and_grant(&mut a, &mut m, &mut []);
        let topic = a.topic;
        let mark = |device| LateMark { device, held: Default::default(), origins: Default::default(), pending: Vec::new() };
        assert!(store_late(&topic, &LateMarks { marks: vec![mark(m.my_id()), mark(late_dev(116))] }));
        let mut sy = riftpipe_core::sync::Syncer::new("t");
        sy.set_compensator(true);
        let sy = std::cell::RefCell::new(sy);
        retain_late_marks(topic, &sy, &std::cell::RefCell::new(a));
        let devices = |marks: &LateMarks| marks.marks.iter().map(|m| m.device).collect::<Vec<_>>();
        assert_eq!(devices(&load_late(&topic)), vec![late_dev(116)]);
        assert_eq!(devices(sy.borrow().late_marks()), vec![late_dev(116)]);
        forget_late(&topic);
    }
}
