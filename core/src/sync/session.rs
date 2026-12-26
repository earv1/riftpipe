//! Sans-I/O gossip mesh session state machine (`MeshSession`).
//!
//! Composes [`AntiEntropy`], [`OutQueue`], [`MeshAssembler`], [`VersionMonitor`],
//! [`Rejoin`], [`PeerBook`], [`AuthCompleteAnswers`], and link-joined catch-up
//! tracking ([`AuthCompletes`] / [`CatchUpSource`]) behind a single deterministic
//! [`MeshSession::handle`] step (`MeshInput -> Vec<MeshEffect>`), plus shared
//! catch-up and held-path publication helpers ([`neighbor_up_catchup`],
//! [`auth_catchup`], [`auth_complete_answer`]) coordinating alongside
//! [`AuthSession`] and [`Syncer`].
//!
//! Pure Rust, wasm-safe, no I/O, no ambient clock: drivers pass explicit `now_ms`
//! (monotonic or epoch ms, consistent within a session) and `unix_now_secs` (for
//! persisted [`PeerBook`] timestamps), and execute the returned [`MeshEffect`]s.

use std::collections::{BTreeMap, BTreeSet};

use crate::network::reconnect::{link_state, rejoin_targets, LinkState, PeerBook, Rejoin};
use crate::security::auth_session::AuthSession;
use crate::security::identity::ClaimDelegation;
use crate::sync::antientropy::{AeStats, AntiEntropy};
use crate::sync::outqueue::{OutQueue, Scope};
use crate::sync::pacer::BulkPacer;
use crate::sync::resync::{DigestAction, ManualResyncAction, OutOfSyncTracker};
use crate::sync::telemetry::{OutQueueStats, SyncTelemetryCounters};
use crate::sync::{
    AuthCompleteAnswers, HelloCmp, MeshAssembler, MeshMsg, PeerVersion, SyncMode, SyncMsg, Syncer,
    VersionMonitor, AUTH_COMPLETE_REQUEST_MS, PROTOCOL_VERSION,
};

/// Minimum interval between `LogLagged` effects (10 s) so a burst of gossip lag
/// events does not flood logs.
pub const LAG_LOG_INTERVAL_MS: u64 = 10_000;

/// Anti-entropy and outbound-queue diagnostic counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MeshStats {
    pub ae: AeStats,
    /// Gossip `Lagged` events (the transport dropped inbound messages).
    pub lagged: u64,
    /// Partial chunked messages the assembler evicted.
    pub evictions: u64,
    /// Queued messages dropped over the outbound byte budget.
    pub shed: u64,
    /// Queued LWW updates replaced by a newer one for the same path.
    pub coalesced: u64,
    /// Messages currently waiting in the outbound queue.
    pub queued: usize,
    /// Number of automatic out-of-sync full resends triggered.
    pub out_of_sync_resends: u64,
    /// Estimated bytes still queued in the outbound [`BulkPacer`].
    pub bulk_pending_bytes: usize,
}

/// A direct sender whose Hellos a link-joined session may catch up to: one that
/// holds the board's full auth log and sent it ahead of its Hello, so once we
/// have caught up with it, we know every claim it knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatchUpSource {
    /// The link's host (`bootstrap`), as before `MeshMsg::AuthComplete`: an
    /// older host never sends one, and the host's auth log arrives ahead of its
    /// Hello.
    Host,
    /// A peer that sent us `MeshMsg::AuthComplete` itself, naming the `founder`
    /// of its trust log.
    AuthComplete { founder: Option<[u8; 32]> },
}

impl CatchUpSource {
    /// The sender of a direct message, if it is a valid catch-up source: its
    /// latest `AuthComplete`, else the link's host while that may still count as
    /// a pre-`AuthComplete` host. Only for a link-joined session (`bootstrap.is_some()`).
    pub fn of(
        from: [u8; 32],
        direct: bool,
        bootstrap: Option<[u8; 32]>,
        auth_completes: &AuthCompletes,
    ) -> Option<Self> {
        if !direct || bootstrap.is_none() {
            return None;
        }
        match auth_completes.founders.get(&from) {
            Some(&founder) => Some(Self::AuthComplete { founder }),
            None => (bootstrap == Some(from) && auth_completes.of_host(from)).then_some(Self::Host),
        }
    }

    /// Whether a Hello from this sender counts for catch-up when our trust log
    /// names `ours` as its founder. A sender that knows a claim we haven't
    /// applied yet doesn't count until we have.
    pub fn counts(self, ours: Option<[u8; 32]>) -> bool {
        match self {
            Self::Host => true,
            Self::AuthComplete { founder } => founder.is_none() || founder == ours,
        }
    }
}

/// Direct neighbors that told us straight that they hold the board's full auth
/// log (`MeshMsg::AuthComplete`), with the founder each named last, and the loss
/// counter that invalidates stale entries.
#[derive(Debug, Default)]
pub struct AuthCompletes {
    pub founders: BTreeMap<[u8; 32], Option<[u8; 32]>>,
    /// Every peer that ever sent us `AuthComplete` directly. Such a peer never
    /// falls back to `CatchUpSource::Host`.
    pub senders: BTreeSet<[u8; 32]>,
    /// How many times inbound messages were lost (`Lagged` or dropped lane batch).
    pub losses: u64,
    /// When we last sent `MeshMsg::AuthCompleteRequest`.
    pub last_request_ms: Option<u64>,
}

impl AuthCompletes {
    /// Note an `AuthComplete` from `from`. Counts only when direct and `id == from != my_id`.
    pub fn note(
        &mut self,
        from: [u8; 32],
        direct: bool,
        my_id: [u8; 32],
        id: [u8; 32],
        founder: Option<[u8; 32]>,
    ) {
        if direct && id == from && id != my_id {
            self.founders.insert(id, founder);
            self.senders.insert(id);
        }
    }

    fn of_host(&self, host: [u8; 32]) -> bool {
        self.losses == 0 && !self.senders.contains(&host)
    }

    /// `peer` is no longer a direct neighbor (`NeighborDown`).
    pub fn forget(&mut self, peer: [u8; 32]) {
        self.founders.remove(&peer);
    }

    /// Inbound messages were lost: any entry may be stale until a fresh
    /// `AuthComplete` arrives after the gap.
    pub fn lost(&mut self) {
        self.founders.clear();
        self.losses += 1;
    }

    /// Whether to broadcast `MeshMsg::AuthCompleteRequest` at `now_ms`: since a
    /// loss, every [`AUTH_COMPLETE_REQUEST_MS`] while a claim still waits.
    pub fn request_due(&mut self, now_ms: u64, waits: bool) -> bool {
        let due = self.losses > 0
            && waits
            && self
                .last_request_ms
                .is_none_or(|at| now_ms.saturating_sub(at) >= AUTH_COMPLETE_REQUEST_MS);
        if due {
            self.last_request_ms = Some(now_ms);
        }
        due
    }
}

/// Configuration for creating a [`MeshSession`].
#[derive(Clone, Copy, Debug)]
pub struct MeshSessionConfig {
    pub my_id: [u8; 32],
    pub bootstrap: Option<[u8; 32]>,
    pub seed: u64,
    pub now_ms: u64,
    pub online: bool,
    /// Optional cap on reconnect backoff (e.g. `Some(REJOIN_LONELY_HOST_MAX_MS)`
    /// for a native host without a bootstrap).
    pub rejoin_max_ms: Option<u64>,
}

/// Inputs fed into [`MeshSession::handle`].
#[derive(Debug)]
pub enum MeshInput {
    /// A decrypted gossip frame arrived from `from`.
    Frame {
        from: [u8; 32],
        direct: bool,
        plain: Vec<u8>,
        now_ms: u64,
        /// Unix timestamp in seconds for [`PeerBook`] last-seen tracking (0 if unused).
        unix_now_secs: u64,
        /// Whether this session currently holds the full auth log and may answer
        /// a direct `AuthCompleteRequest`.
        can_answer_auth_complete: bool,
    },
    /// A direct neighbor connected (`Event::NeighborUp`).
    NeighborUp {
        peer: [u8; 32],
        /// Authoritative current neighbor list from the gossip transport.
        neighbors: Vec<[u8; 32]>,
        now_ms: u64,
        unix_now_secs: u64,
    },
    /// A direct neighbor disconnected (`Event::NeighborDown`).
    NeighborDown {
        peer: [u8; 32],
        /// Authoritative current neighbor list from the gossip transport.
        neighbors: Vec<[u8; 32]>,
        now_ms: u64,
        unix_now_secs: u64,
    },
    /// The gossip receiver lagged and dropped inbound messages (`Event::Lagged`).
    Lagged { now_ms: u64 },
    /// Network connectivity changed (browser `online` / `offline` events).
    OnlineChanged { online: bool, now_ms: u64 },
    /// Periodic reconnect tick (1 s). When `peer_max_age_secs` is `Some`, stale
    /// [`PeerBook`] entries are pruned before computing rejoin targets.
    RejoinTick {
        now_ms: u64,
        unix_now_secs: u64,
        peer_max_age_secs: Option<u64>,
    },
    /// Periodic anti-entropy tick (`AE_TICK_MS`).
    ///
    /// Pass `external_shed: Some(shed)` if the driver drains an external shared
    /// [`OutQueue`]; pass `None` to inspect the session's own [`OutQueue`].
    AeTick {
        now_ms: u64,
        generation: u64,
        neighbors: Vec<[u8; 32]>,
        external_shed: Option<u64>,
    },
    /// Periodic version-grace expiry tick (5 s).
    VersionTick { now_ms: u64 },
    /// A direct `Hello` comparison completed (feeds [`AntiEntropy::on_hello`]).
    HelloObserved {
        from: [u8; 32],
        cmp: HelloCmp,
        now_ms: u64,
    },
    /// A relayed `Hello` comparison completed (feeds [`AntiEntropy::on_relayed_hello`]).
    RelayedHelloObserved { cmp: HelloCmp, now_ms: u64 },
    /// An out-of-band loss occurred (e.g. a released recovery path, a dropped
    /// async lane batch, or a failed Hello publish).
    LossObserved {
        now_ms: u64,
        /// `true` if inbound messages may have been lost (invalidates [`AuthCompletes`]).
        inbound_lost: bool,
    },
    /// Check whether a waiting link-joined session should broadcast `AuthCompleteRequest`.
    AuthCompleteRequestTick {
        now_ms: u64,
        claim_waits_for_catch_up: bool,
    },
    /// Periodic bulk pacer tick (`PACE_TICK_MS`) while [`MeshSession::has_pending_bulk`] is true.
    PaceTick { out_queued_bytes: usize },
    /// A peer's `SyncMsg::StateDigest` arrived; compare against our local live-state digest.
    PeerStateDigest {
        from: [u8; 32],
        remote_digest: [u8; 32],
        local_digest: [u8; 32],
        now_ms: u64,
    },
    /// A peer's `SyncMsg::ResyncRequest` arrived.
    PeerResyncRequest { from: [u8; 32], now_ms: u64 },
    /// Explicit operator/user resync request.
    ManualResync { now_ms: u64 },
    /// Record whether an authenticated peer advertises a restricted inbound scope (`ScopedHello`
    /// vs plain `Hello`) so its `StateDigest` never false-triggers `OutOfSyncTracker`.
    PeerScopeObserved {
        peer: [u8; 32],
        scoped: bool,
        now_ms: u64,
    },
}

/// Side effects emitted by [`MeshSession::handle`] for the transport/storage/UI driver.
pub enum MeshEffect {
    /// Broadcast a control message (`Version`, `Presence`, `AuthCompleteRequest`).
    Send {
        scope: Scope,
        key: Option<String>,
        msg: MeshMsg,
    },
    /// Publish the neighbor-up catch-up batch (via [`neighbor_up_catchup`]) BEFORE
    /// executing the `Send(Presence)` that follows in the effect list.
    PublishNeighborCatchup { peer: [u8; 32] },
    /// Answer a direct `AuthCompleteRequest` (via [`auth_complete_answer`]).
    AnswerAuthComplete { from: [u8; 32] },
    /// Anti-entropy scheduled a `Hello` broadcast at `scope`.
    PublishHello { scope: Scope },
    /// A reassembled non-control message (`Trust`, `Request`, `Epoch`, `Sealed`,
    /// `Sync`, `SignedSync`) ready for auth + syncer processing.
    DeliverMessage {
        from: [u8; 32],
        direct: bool,
        msg: MeshMsg,
        catch_up: Option<CatchUpSource>,
        losses: u64,
    },
    /// A `ClaimDelegation` message arrived over gossip.
    ClaimDelegation(ClaimDelegation),
    /// A peer's protocol version mismatched ours (or a pre-versioning peer timed out).
    ProtocolMismatch(PeerVersion),
    /// The [`PeerBook`] changed and should be persisted.
    PersistPeerBook,
    /// Rejoin backoff fired: trigger rendezvous lookup (if configured) and dial `targets`.
    Rejoin {
        targets: Vec<[u8; 32]>,
        next_at_ms: Option<u64>,
    },
    /// Live link status changed (`(state, peers)` differs from previous).
    LinkStatusChanged { state: LinkState, peers: usize },
    /// Inbound messages were lost: forget any pending catch-up Hello confirmation.
    InboundLost,
    /// Log a gossip `Lagged` warning (throttled to [`LAG_LOG_INTERVAL_MS`]).
    LogLagged,
    /// Log that [`MeshAssembler`] evicted `count` incomplete chunked message(s).
    LogAssemblerEvicted { count: u64 },
    /// Log that [`OutQueue`] shed `count` queued message(s) over budget.
    LogOutboundShed { count: u64 },
    /// Broadcast our live-state `SyncMsg::StateDigest` to direct neighbors.
    SendStateDigest,
    /// Broadcast `SyncMsg::ResyncRequest` swarm-wide.
    SendResyncRequest,
    /// Enqueue a paced full-state resend (`syncer.full_state()`, filtered by mode/recovery).
    TriggerPacedFullResend,
    /// A paced batch of bulk sync messages ready to sign and push into [`OutQueue::push_bulk`].
    SendBulk { items: Vec<(Scope, Option<String>, SyncMsg)> },
}

/// Maximum number of scoped peers tracked in [`PeerScopeTable`] before evicting the oldest entry.
pub const PEER_SCOPE_MAX_PEERS: usize = 256;

/// Bounded table of peers known to have restricted inbound scope (`ScopedHello`).
#[derive(Clone, Debug, Default)]
struct PeerScopeTable {
    scoped: BTreeMap<[u8; 32], u64>,
}

impl PeerScopeTable {
    fn observe(&mut self, peer: [u8; 32], is_scoped: bool, now_ms: u64) {
        if !is_scoped {
            self.scoped.remove(&peer);
            return;
        }
        self.scoped.insert(peer, now_ms);
        if self.scoped.len() > PEER_SCOPE_MAX_PEERS {
            if let Some((&oldest_peer, _)) = self.scoped.iter().min_by_key(|(_, &ts)| ts) {
                self.scoped.remove(&oldest_peer);
            }
        }
    }

    fn remove(&mut self, peer: &[u8; 32]) {
        self.scoped.remove(peer);
    }

    fn is_scoped(&self, peer: &[u8; 32]) -> bool {
        self.scoped.contains_key(peer)
    }
}

/// Sans-I/O gossip mesh session state machine.
pub struct MeshSession {
    my_id: [u8; 32],
    bootstrap: Option<[u8; 32]>,
    assembler: MeshAssembler,
    out_queue: OutQueue,
    ae: AntiEntropy,
    versions: VersionMonitor,
    rejoin: Rejoin,
    book: PeerBook,
    auth_complete_answers: AuthCompleteAnswers,
    auth_completes: AuthCompletes,
    neighbors: BTreeSet<[u8; 32]>,
    routing: BTreeMap<[u8; 32], Vec<[u8; 32]>>,
    ever_connected: bool,
    online: bool,
    last_status: (LinkState, usize),
    lagged: u64,
    last_lag_log_ms: Option<u64>,
    seen_evictions: u64,
    seen_shed: u64,
    sync_mode: SyncMode,
    pacer: BulkPacer,
    resync: OutOfSyncTracker,
    peer_scopes: PeerScopeTable,
    hello_sent_total: u64,
    state_digest_sent_total: u64,
    resync_req_sent_total: u64,
}

impl MeshSession {
    /// Construct a new session from `config` and an initial (possibly restored) [`PeerBook`].
    pub fn new(config: MeshSessionConfig, book: PeerBook) -> Self {
        let mut rejoin = match config.rejoin_max_ms {
            Some(max) => Rejoin::with_max(max),
            None => Rejoin::new(),
        };
        rejoin.on_neighbors(0, config.now_ms);
        let initial_status = (link_state(0, false, config.online), 0);
        Self {
            my_id: config.my_id,
            bootstrap: config.bootstrap,
            assembler: MeshAssembler::new(),
            out_queue: OutQueue::new(),
            ae: AntiEntropy::new(config.now_ms, config.seed),
            versions: VersionMonitor::new(),
            rejoin,
            book,
            auth_complete_answers: AuthCompleteAnswers::default(),
            auth_completes: AuthCompletes::default(),
            neighbors: BTreeSet::new(),
            routing: BTreeMap::new(),
            ever_connected: false,
            online: config.online,
            last_status: initial_status,
            lagged: 0,
            last_lag_log_ms: None,
            seen_evictions: 0,
            seen_shed: 0,
            sync_mode: SyncMode::ReadWrite,
            pacer: BulkPacer::new(),
            resync: OutOfSyncTracker::new(config.now_ms),
            peer_scopes: PeerScopeTable::default(),
            hello_sent_total: 0,
            state_digest_sent_total: 0,
            resync_req_sent_total: 0,
        }
    }

    /// Process one [`MeshInput`] and return the resulting [`MeshEffect`]s in order.
    pub fn handle(&mut self, input: MeshInput) -> Vec<MeshEffect> {
        let mut effects = Vec::new();
        match input {
            MeshInput::Frame {
                from,
                direct,
                plain,
                now_ms,
                unix_now_secs,
                can_answer_auth_complete,
            } => {
                let Some(gm) = self.assembler.feed(&plain) else {
                    return effects;
                };
                match gm {
                    MeshMsg::Presence { id, neighbors } => {
                        if id != self.my_id {
                            if let Some(p) = self.versions.on_presence(id, now_ms) {
                                effects.push(MeshEffect::ProtocolMismatch(p));
                            }
                            if self.book.note_at(id, self.my_id, unix_now_secs) {
                                self.rejoin.on_book_change(now_ms);
                                effects.push(MeshEffect::PersistPeerBook);
                            }
                        }
                        self.routing.insert(id, neighbors);
                    }
                    MeshMsg::Version { id, proto } => {
                        if id != self.my_id {
                            if let Some(p) = self.versions.on_version(id, proto) {
                                effects.push(MeshEffect::ProtocolMismatch(p));
                            }
                        }
                    }
                    // `MeshAssembler::feed` never yields a nested `Chunk`.
                    MeshMsg::Chunk { .. } => {}
                    MeshMsg::AuthComplete { id, founder } => {
                        self.auth_completes.note(from, direct, self.my_id, id, founder);
                    }
                    MeshMsg::AuthCompleteRequest => {
                        if direct
                            && can_answer_auth_complete
                            && self.auth_complete_answers.due(from, now_ms)
                        {
                            effects.push(MeshEffect::AnswerAuthComplete { from });
                        }
                    }
                    MeshMsg::ClaimDelegation(d) => {
                        effects.push(MeshEffect::ClaimDelegation(d));
                    }
                    other => {
                        let catch_up =
                            CatchUpSource::of(from, direct, self.bootstrap, &self.auth_completes);
                        let losses = self.auth_completes.losses;
                        effects.push(MeshEffect::DeliverMessage {
                            from,
                            direct,
                            msg: other,
                            catch_up,
                            losses,
                        });
                    }
                }
            }
            MeshInput::NeighborUp {
                peer,
                neighbors,
                now_ms,
                unix_now_secs,
            } => {
                effects.push(MeshEffect::PublishNeighborCatchup { peer });
                self.ae.on_neighbor_up(now_ms, peer);
                self.neighbors = neighbors.iter().copied().collect();
                let count = self.neighbors.len();
                self.routing.insert(self.my_id, neighbors.clone());
                effects.push(MeshEffect::Send {
                    scope: Scope::Swarm,
                    key: None,
                    msg: MeshMsg::Presence {
                        id: self.my_id,
                        neighbors,
                    },
                });
                if self.book.note_at(peer, self.my_id, unix_now_secs) {
                    self.rejoin.on_book_change(now_ms);
                    effects.push(MeshEffect::PersistPeerBook);
                }
                self.ever_connected = true;
                self.rejoin.on_neighbors(count, now_ms);
                self.check_status_change(&mut effects);
            }
            MeshInput::NeighborDown {
                peer,
                neighbors,
                now_ms,
                unix_now_secs,
            } => {
                self.auth_completes.forget(peer);
                self.resync.on_neighbor_down(peer);
                self.peer_scopes.remove(&peer);
                if self.book.touch(peer, unix_now_secs) {
                    effects.push(MeshEffect::PersistPeerBook);
                }
                self.neighbors = neighbors.iter().copied().collect();
                let count = self.neighbors.len();
                if count == 0 {
                    self.pacer.clear();
                }
                self.routing.insert(self.my_id, neighbors.clone());
                effects.push(MeshEffect::Send {
                    scope: Scope::Swarm,
                    key: None,
                    msg: MeshMsg::Version {
                        id: self.my_id,
                        proto: PROTOCOL_VERSION,
                    },
                });
                effects.push(MeshEffect::Send {
                    scope: Scope::Swarm,
                    key: None,
                    msg: MeshMsg::Presence {
                        id: self.my_id,
                        neighbors,
                    },
                });
                self.rejoin.on_neighbors(count, now_ms);
                self.check_status_change(&mut effects);
            }
            MeshInput::Lagged { now_ms } => {
                self.lagged += 1;
                self.auth_completes.lost();
                effects.push(MeshEffect::InboundLost);
                if self
                    .last_lag_log_ms
                    .is_none_or(|t| now_ms.saturating_sub(t) >= LAG_LOG_INTERVAL_MS)
                {
                    self.last_lag_log_ms = Some(now_ms);
                    effects.push(MeshEffect::LogLagged);
                }
                self.ae.on_loss(now_ms);
            }
            MeshInput::OnlineChanged { online, now_ms } => {
                self.online = online;
                if online {
                    self.rejoin.on_online(now_ms);
                }
                self.check_status_change(&mut effects);
            }
            MeshInput::RejoinTick {
                now_ms,
                unix_now_secs,
                peer_max_age_secs,
            } => {
                if self.online && self.rejoin.due(now_ms) {
                    if let Some(max_age) = peer_max_age_secs {
                        if self.book.prune(unix_now_secs, max_age) {
                            effects.push(MeshEffect::PersistPeerBook);
                        }
                    }
                    let targets = rejoin_targets(self.bootstrap, &self.book, self.my_id);
                    effects.push(MeshEffect::Rejoin {
                        targets,
                        next_at_ms: self.rejoin.next_at(),
                    });
                }
            }
            MeshInput::AeTick {
                now_ms,
                generation,
                neighbors,
                external_shed,
            } => {
                let ev = self.assembler.evictions();
                if ev != self.seen_evictions {
                    let count = ev - self.seen_evictions;
                    self.seen_evictions = ev;
                    self.ae.on_loss(now_ms);
                    effects.push(MeshEffect::LogAssemblerEvicted { count });
                }
                let shed = external_shed.unwrap_or_else(|| self.out_queue.shed());
                if shed != self.seen_shed {
                    let count = shed - self.seen_shed;
                    self.seen_shed = shed;
                    self.ae.on_loss(now_ms);
                    effects.push(MeshEffect::LogOutboundShed { count });
                }
                if let Some(scope) = self.ae.poll(now_ms, generation, &neighbors) {
                    self.hello_sent_total += 1;
                    effects.push(MeshEffect::PublishHello { scope });
                }
                if self.resync.tick(
                    now_ms,
                    &self.sync_mode,
                    !neighbors.is_empty(),
                    self.pacer.is_active(),
                ) {
                    self.state_digest_sent_total += 1;
                    effects.push(MeshEffect::SendStateDigest);
                }
            }
            MeshInput::VersionTick { now_ms } => {
                for p in self.versions.tick(now_ms) {
                    effects.push(MeshEffect::ProtocolMismatch(p));
                }
            }
            MeshInput::HelloObserved { from, cmp, now_ms } => {
                self.ae.on_hello(now_ms, from, cmp);
            }
            MeshInput::RelayedHelloObserved { cmp, now_ms } => {
                self.ae.on_relayed_hello(now_ms, cmp);
            }
            MeshInput::LossObserved {
                now_ms,
                inbound_lost,
            } => {
                if inbound_lost {
                    self.auth_completes.lost();
                    effects.push(MeshEffect::InboundLost);
                }
                self.ae.on_loss(now_ms);
            }
            MeshInput::AuthCompleteRequestTick {
                now_ms,
                claim_waits_for_catch_up,
            } => {
                if self
                    .auth_completes
                    .request_due(now_ms, claim_waits_for_catch_up)
                {
                    effects.push(MeshEffect::Send {
                        scope: Scope::Swarm,
                        key: None,
                        msg: MeshMsg::AuthCompleteRequest,
                    });
                }
            }
            MeshInput::PaceTick { out_queued_bytes } => {
                let items = self.pacer.drain_tick(out_queued_bytes);
                if !items.is_empty() {
                    effects.push(MeshEffect::SendBulk { items });
                }
            }
            MeshInput::PeerStateDigest {
                from,
                remote_digest,
                local_digest,
                now_ms,
            } => {
                if !self.sync_mode.allows_all_inbound() || self.peer_scopes.is_scoped(&from) {
                    return effects;
                }
                match self.resync.on_peer_digest(
                    from,
                    remote_digest,
                    local_digest,
                    now_ms,
                    &self.sync_mode,
                    self.pacer.is_active(),
                ) {
                    DigestAction::None => {}
                    DigestAction::SendHello => {
                        self.hello_sent_total += 1;
                        effects.push(MeshEffect::PublishHello { scope: Scope::Neighbors });
                    }
                    DigestAction::SendResyncRequest => {
                        self.resync_req_sent_total += 1;
                        effects.push(MeshEffect::SendResyncRequest);
                    }
                    DigestAction::TriggerFullResendAndRequest => {
                        self.resync_req_sent_total += 1;
                        effects.push(MeshEffect::SendResyncRequest);
                        effects.push(MeshEffect::TriggerPacedFullResend);
                    }
                }
            }
            MeshInput::PeerResyncRequest { from: _, now_ms } => {
                if self.resync.on_resync_request(
                    now_ms,
                    &self.sync_mode,
                    self.pacer.is_active(),
                ) {
                    effects.push(MeshEffect::TriggerPacedFullResend);
                }
            }
            MeshInput::ManualResync { now_ms } => {
                match self.resync.request_manual_resync(now_ms, &self.sync_mode) {
                    ManualResyncAction::HelloOnly => {
                        self.hello_sent_total += 1;
                        effects.push(MeshEffect::PublishHello { scope: Scope::Swarm });
                    }
                    ManualResyncAction::HelloAndRequest => {
                        self.hello_sent_total += 1;
                        self.resync_req_sent_total += 1;
                        effects.push(MeshEffect::PublishHello { scope: Scope::Swarm });
                        effects.push(MeshEffect::SendResyncRequest);
                    }
                    ManualResyncAction::HelloRequestAndResend => {
                        self.hello_sent_total += 1;
                        self.resync_req_sent_total += 1;
                        effects.push(MeshEffect::PublishHello { scope: Scope::Swarm });
                        effects.push(MeshEffect::SendResyncRequest);
                        effects.push(MeshEffect::TriggerPacedFullResend);
                    }
                }
            }
            MeshInput::PeerScopeObserved { peer, scoped, now_ms } => {
                self.peer_scopes.observe(peer, scoped, now_ms);
                if scoped {
                    self.resync.on_neighbor_down(peer);
                }
            }
        }
        effects
    }

    fn check_status_change(&mut self, effects: &mut Vec<MeshEffect>) {
        let peers = self.neighbors.len();
        let state = link_state(peers, self.ever_connected, self.online);
        if self.last_status != (state, peers) {
            self.last_status = (state, peers);
            effects.push(MeshEffect::LinkStatusChanged { state, peers });
        }
    }

    pub fn my_id(&self) -> [u8; 32] {
        self.my_id
    }

    pub fn bootstrap(&self) -> Option<[u8; 32]> {
        self.bootstrap
    }

    pub fn neighbors(&self) -> &BTreeSet<[u8; 32]> {
        &self.neighbors
    }

    pub fn routing(&self) -> &BTreeMap<[u8; 32], Vec<[u8; 32]>> {
        &self.routing
    }

    pub fn versions(&self) -> &VersionMonitor {
        &self.versions
    }

    pub fn book(&self) -> &PeerBook {
        &self.book
    }

    pub fn book_mut(&mut self) -> &mut PeerBook {
        &mut self.book
    }

    pub fn rejoin(&self) -> &Rejoin {
        &self.rejoin
    }

    pub fn auth_completes(&self) -> &AuthCompletes {
        &self.auth_completes
    }

    pub fn auth_completes_mut(&mut self) -> &mut AuthCompletes {
        &mut self.auth_completes
    }

    pub fn ae(&self) -> &AntiEntropy {
        &self.ae
    }

    pub fn ae_mut(&mut self) -> &mut AntiEntropy {
        &mut self.ae
    }

    /// Mutable access to both [`AntiEntropy`] and [`AuthCompletes`] simultaneously
    /// (for async lane settlement).
    pub fn ae_and_auth_completes_mut(&mut self) -> (&mut AntiEntropy, &mut AuthCompletes) {
        (&mut self.ae, &mut self.auth_completes)
    }

    /// Current connection status `(state, neighbor_count)`.
    pub fn status(&self) -> (LinkState, usize) {
        self.last_status
    }

    /// Diagnostic counters using this session's built-in [`OutQueue`].
    pub fn stats(&self) -> MeshStats {
        self.stats_with_queue(&self.out_queue)
    }

    /// Diagnostic counters using an external shared [`OutQueue`].
    pub fn stats_with_queue(&self, q: &OutQueue) -> MeshStats {
        MeshStats {
            ae: self.ae.stats(),
            lagged: self.lagged,
            evictions: self.assembler.evictions(),
            shed: q.shed(),
            coalesced: q.coalesced(),
            queued: q.len(),
            out_of_sync_resends: self.resync.mismatch_resends(),
            bulk_pending_bytes: self.pacer.pending_bytes(),
        }
    }

    /// Record an out-of-band `Hello`/`ScopedHello` sent by the driver (for example during
    /// [`neighbor_up_catchup`]).
    pub fn record_hello_sent(&mut self) {
        self.hello_sent_total += 1;
    }

    /// Read-only snapshot of this session's built-in [`OutQueue`] metrics.
    pub fn out_queue_stats(&self) -> OutQueueStats {
        self.out_queue.stats()
    }

    /// Monotonic sync telemetry counters using this session's built-in [`OutQueue`].
    pub fn telemetry_counters(&self) -> SyncTelemetryCounters {
        self.telemetry_counters_with(&self.out_queue, None)
    }

    /// Monotonic sync telemetry counters using an external shared [`OutQueue`] and optional [`Syncer`].
    pub fn telemetry_counters_with(
        &self,
        q: &OutQueue,
        syncer: Option<&Syncer>,
    ) -> SyncTelemetryCounters {
        let (hello_diff_files_total, hello_diff_bytes_total) = match syncer {
            Some(s) => (s.hello_diff_files_total(), s.hello_diff_bytes_total()),
            None => (0, 0),
        };
        SyncTelemetryCounters {
            lagged_total: self.lagged,
            assembler_evicted_total: self.assembler.evictions(),
            outbound_shed_total: q.shed(),
            outbound_coalesced_total: q.coalesced(),
            hello_sent_total: self.hello_sent_total,
            hello_diff_files_total,
            hello_diff_bytes_total,
            state_digest_sent_total: self.state_digest_sent_total,
            resync_req_sent_total: self.resync_req_sent_total,
            mismatch_resends_total: self.resync.mismatch_resends(),
        }
    }

    pub fn sync_mode(&self) -> &SyncMode {
        &self.sync_mode
    }

    pub fn set_sync_mode(&mut self, mode: SyncMode) {
        self.sync_mode = mode;
    }

    /// Queue bulk catch-up replies for paced emission via [`MeshInput::PaceTick`].
    pub fn enqueue_bulk(&mut self, scope: Scope, msgs: Vec<SyncMsg>) {
        self.pacer.enqueue(scope, msgs);
    }

    /// Replace any pending bulk queue with a paced full-state resend.
    pub fn enqueue_full_resend(&mut self, scope: Scope, msgs: Vec<SyncMsg>) {
        self.pacer.replace_full_resend(scope, msgs);
    }

    /// True while the bulk pacer has messages waiting to drain.
    pub fn has_pending_bulk(&self) -> bool {
        self.pacer.is_active()
    }

    /// Estimated bytes still queued in the bulk pacer.
    pub fn bulk_pending_bytes(&self) -> usize {
        self.pacer.pending_bytes()
    }

    /// Enqueue a message into this session's built-in [`OutQueue`].
    pub fn enqueue(&mut self, scope: Scope, key: Option<String>, msg: &MeshMsg) {
        self.out_queue.push(scope, key, msg);
    }

    /// Enqueue a batch of `(scope, key, msg)` tuples (such as from [`neighbor_up_catchup`]).
    pub fn enqueue_batch(&mut self, batch: &[(Scope, Option<String>, MeshMsg)]) {
        for (scope, key, msg) in batch {
            self.out_queue.push(*scope, key.clone(), msg);
        }
    }

    /// Enqueue every [`MeshEffect::Send`] in `effects` into this session's [`OutQueue`].
    pub fn enqueue_send_effects(&mut self, effects: &[MeshEffect]) {
        for effect in effects {
            if let MeshEffect::Send { scope, key, msg } = effect {
                self.out_queue.push(*scope, key.clone(), msg);
            }
        }
    }

    /// Pop the next encoded frame batch from this session's [`OutQueue`].
    pub fn pop_outbound(&mut self) -> Option<(Scope, Vec<Vec<u8>>)> {
        self.out_queue.pop()
    }

    pub fn out_queue(&self) -> &OutQueue {
        &self.out_queue
    }

    pub fn out_queue_mut(&mut self) -> &mut OutQueue {
        &mut self.out_queue
    }

    /// Touch all current `neighbors` in the [`PeerBook`] at `unix_now_secs` (used on
    /// clean shutdown so recent peers stay fresh). Returns `true` if the book changed.
    pub fn touch_neighbors(&mut self, neighbors: &[[u8; 32]], unix_now_secs: u64) -> bool {
        let mut changed = false;
        for id in neighbors {
            changed |= self.book.touch(*id, unix_now_secs);
        }
        changed
    }
}

/// Auth state to send on `NeighborUp` or in answer to `AuthCompleteRequest`:
/// every trust entry, then every accepted epoch announce (plus our own
/// outstanding ask when `include_own_ask` is true), tagged `Scope::Swarm` on a
/// locked board and `Scope::Neighbors` on an unlocked board; followed by
/// `MeshMsg::AuthComplete` (swarm-wide) when `send_auth_complete` is true and
/// either the board is unlocked or we hold its genesis (`founder.is_some()`).
///
/// Returns empty while `auth_blocked` is true (e.g. an unfinished revoke holds
/// back the auth log).
pub fn auth_catchup(
    auth: &AuthSession,
    my_id: [u8; 32],
    include_own_ask: bool,
    send_auth_complete: bool,
    auth_blocked: bool,
) -> Vec<(Scope, Option<String>, MeshMsg)> {
    if auth_blocked {
        return Vec::new();
    }
    let mut out: Vec<(Scope, Option<String>, MeshMsg)> = auth
        .auth_catchup_scoped(include_own_ask)
        .into_iter()
        .map(|(scope, m)| (scope, None, m))
        .collect();
    if send_auth_complete && (auth.founder().is_some() || !auth.locked()) {
        out.push((
            Scope::Swarm,
            None,
            MeshMsg::AuthComplete {
                id: my_id,
                founder: auth.founder(),
            },
        ));
    }
    out
}

/// Answer to a direct neighbor's `MeshMsg::AuthCompleteRequest`: the auth
/// catch-up with `AuthComplete`, then a signed `Hello` (swarm-wide) with held
/// paths filtered out via `blocked`.
///
/// Returns empty if `AuthComplete` would not be sent (joiner without full auth
/// log, unfinished revoke, or claimed board whose genesis we lack).
pub fn auth_complete_answer(
    auth: &AuthSession,
    syncer: &Syncer,
    my_id: [u8; 32],
    include_own_ask: bool,
    send_auth_complete: bool,
    auth_blocked: bool,
    blocked: impl Fn(&str) -> bool,
) -> Vec<(Scope, Option<String>, MeshMsg)> {
    auth_complete_answer_in_mode(
        auth,
        syncer,
        my_id,
        include_own_ask,
        send_auth_complete,
        auth_blocked,
        blocked,
        &SyncMode::ReadWrite,
    )
}

/// [`auth_complete_answer`] under `mode`. Preserves `AuthComplete`, auth catch-up, and `Hello`
/// in sink mode so sinks still advertise disk state and request missing files.
#[allow(clippy::too_many_arguments)]
pub fn auth_complete_answer_in_mode(
    auth: &AuthSession,
    syncer: &Syncer,
    my_id: [u8; 32],
    include_own_ask: bool,
    send_auth_complete: bool,
    auth_blocked: bool,
    blocked: impl Fn(&str) -> bool,
    mode: &SyncMode,
) -> Vec<(Scope, Option<String>, MeshMsg)> {
    let mut out = auth_catchup(
        auth,
        my_id,
        include_own_ask,
        send_auth_complete,
        auth_blocked,
    );
    if !out
        .iter()
        .any(|(_, _, m)| matches!(m, MeshMsg::AuthComplete { .. }))
    {
        return Vec::new();
    }
    if let Some(hello) = syncer
        .hello_for_mode(mode)
        .without_blocked_paths(&blocked)
        .and_then(|h| mode.filter_outbound(h))
    {
        if let Some(signed) = auth.sign_mesh(hello) {
            out.push((Scope::Swarm, None, signed));
        }
    }
    out
}

/// What we send when a neighbor comes up, in exact wire order:
/// 1. Our protocol `Version` (swarm) — MUST precede `Presence` so peers can
///    deduce pre-versioning peers.
/// 2. Auth catch-up (trust log, epoch announces, optional own ask, optional
///    `AuthComplete`), omitted when `auth_blocked` is true.
/// 3. Our read request while approved/restricted but keyless (swarm).
/// 4. Our `Hello` (swarm), with held paths filtered via `blocked`.
///
/// Data synchronization happens via `Hello` diffing rather than a blind `full_state()` blast.
#[allow(clippy::too_many_arguments)]
pub fn neighbor_up_catchup(
    auth: &AuthSession,
    syncer: &Syncer,
    my_id: [u8; 32],
    include_own_ask: bool,
    send_auth_complete: bool,
    auth_blocked: bool,
    expand_reborn: bool,
    blocked: impl Fn(&str) -> bool,
) -> Vec<(Scope, Option<String>, MeshMsg)> {
    neighbor_up_catchup_in_mode(
        auth,
        syncer,
        my_id,
        include_own_ask,
        send_auth_complete,
        auth_blocked,
        expand_reborn,
        blocked,
        &SyncMode::ReadWrite,
    )
}

/// [`neighbor_up_catchup`] under `mode`: preserves `Version`, auth catch-up, `auth.read_request()`,
/// and `Hello` without blindly blasting `full_state()`.
#[allow(clippy::too_many_arguments)]
pub fn neighbor_up_catchup_in_mode(
    auth: &AuthSession,
    syncer: &Syncer,
    my_id: [u8; 32],
    include_own_ask: bool,
    send_auth_complete: bool,
    auth_blocked: bool,
    _expand_reborn: bool,
    blocked: impl Fn(&str) -> bool,
    mode: &SyncMode,
) -> Vec<(Scope, Option<String>, MeshMsg)> {
    let mut out = vec![(
        Scope::Swarm,
        None,
        MeshMsg::Version {
            id: my_id,
            proto: PROTOCOL_VERSION,
        },
    )];
    if auth_blocked {
        return out;
    }
    out.extend(auth_catchup(
        auth,
        my_id,
        include_own_ask,
        send_auth_complete,
        false,
    ));
    if let Some(req) = auth.read_request() {
        out.push((Scope::Swarm, None, req));
    }
    if let Some(hello) = syncer
        .hello_for_mode(mode)
        .without_blocked_paths(&blocked)
        .and_then(|h| mode.filter_outbound(h))
    {
        if let Some(signed) = auth.sign_mesh(hello) {
            out.push((Scope::Swarm, None, signed));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network::reconnect::{REJOIN_LONELY_HOST_MAX_MS, REJOIN_MAX_MS, REJOIN_MIN_MS};
    use crate::security::auth_session::AuthConfig;
    use crate::security::identity::{BoardBinding, DeviceKey};
    use crate::sync::antientropy::{AE_ESCALATE_AFTER, AE_IMAX_MS, AE_IMIN_MS};
    use crate::sync::outqueue::OUT_QUEUE_MAX_BYTES;
    use crate::sync::{
        encode_mesh_frames, AUTH_COMPLETE_ANSWER_MS, MESH_CHUNK_PAYLOAD, VERSION_GRACE_MS,
    };

    fn make_session(
        my_id: [u8; 32],
        bootstrap: Option<[u8; 32]>,
        rejoin_max_ms: Option<u64>,
    ) -> MeshSession {
        MeshSession::new(
            MeshSessionConfig {
                my_id,
                bootstrap,
                seed: 42,
                now_ms: 0,
                online: true,
                rejoin_max_ms,
            },
            PeerBook::new([0xaa; 32]),
        )
    }

    #[test]
    fn neighbor_up_catchup_orders_version_auth_complete_hello_and_filters_held_paths() {
        let key = DeviceKey::from_seed(&[4; 32]);
        let mut auth = AuthSession::with_identity(
            DeviceKey::from_seed(&[4; 32]),
            BoardBinding::legacy([0x11; 32]),
            AuthConfig::native(),
        );
        auth.add_trust(key.genesis());
        let _ = auth.startup();

        let mut sy = Syncer::new("host");
        sy.local_text("open.md", "visible\n").unwrap();
        sy.local_text("held.md", "secret-held\n").unwrap();
        sy.local_lww("meta.json", b"{}".to_vec(), 1);

        let batch = neighbor_up_catchup(
            &auth,
            &sy,
            [7; 32],
            false,
            true,
            false,
            false,
            |p| p == "held.md",
        );

        assert!(matches!(
            batch[0],
            (Scope::Swarm, None, MeshMsg::Version { id, proto })
            if id == [7; 32] && proto == PROTOCOL_VERSION
        ));
        let trust_pos = batch
            .iter()
            .position(|(s, _, m)| *s == Scope::Swarm && matches!(m, MeshMsg::Trust(_)))
            .expect("trust log swarm-wide on claimed board");
        let complete_pos = batch
            .iter()
            .position(|(s, _, m)| {
                *s == Scope::Swarm
                    && matches!(m, MeshMsg::AuthComplete { id, founder } if *id == [7; 32] && *founder == Some(key.id()))
            })
            .expect("AuthComplete after trust log");
        let sealed_positions: Vec<(usize, Scope)> = batch
            .iter()
            .enumerate()
            .filter(|(_, (_, _, m))| matches!(m, MeshMsg::Sealed(_)))
            .map(|(i, (s, _, _))| (i, *s))
            .collect();
        assert!(trust_pos < complete_pos, "trust precedes AuthComplete");
        assert_eq!(
            sealed_positions.len(),
            1,
            "Hello-first NeighborUp emits only Hello (no blind full_state)"
        );
        assert_eq!(
            sealed_positions[0].1,
            Scope::Swarm,
            "Hello is swarm-wide and the only sealed sync msg"
        );
        assert!(complete_pos < sealed_positions[0].0, "AuthComplete precedes Hello");

        // Open board check: held.md must not appear in Hello, and zero data messages are sent.
        let open_auth = AuthSession::new(AuthConfig::native());
        let open_batch = neighbor_up_catchup(
            &open_auth,
            &sy,
            [7; 32],
            false,
            true,
            false,
            false,
            |p| p == "held.md",
        );
        for (_, _, m) in &open_batch {
            if let MeshMsg::Sync(sync) = m {
                match sync {
                    SyncMsg::Hello { versions, lww_versions } => {
                        assert!(versions.iter().any(|(p, _)| p == "open.md"));
                        assert!(
                            !versions.iter().any(|(p, _)| p == "held.md"),
                            "held path filtered from Hello"
                        );
                        assert!(lww_versions.iter().any(|(p, _)| p == "meta.json"));
                    }
                    SyncMsg::TextDelta { path, .. } => {
                        assert_ne!(path, "held.md", "held path filtered from full_state");
                    }
                    _ => {}
                }
            }
        }

        // Auth-blocked host sends only Version and answers nothing to AuthCompleteRequest.
        let blocked_batch =
            neighbor_up_catchup(&auth, &sy, [7; 32], false, true, true, false, |_| false);
        assert_eq!(blocked_batch.len(), 1);
        assert!(matches!(blocked_batch[0].2, MeshMsg::Version { .. }));
        assert!(auth_complete_answer(&auth, &sy, [7; 32], false, true, true, |_| false).is_empty());
        assert!(!auth_complete_answer(&auth, &sy, [7; 32], false, true, false, |_| false).is_empty());
    }

    #[test]
    fn neighbor_up_and_down_drive_status_peerbook_and_reconnect_backoff() {
        let me = [1; 32];
        let boot = [2; 32];
        let mut s = make_session(me, Some(boot), None);
        assert_eq!(s.status(), (LinkState::Waiting, 0));

        // NeighborUp emits PublishNeighborCatchup BEFORE Presence, updates status & book.
        let fx = s.handle(MeshInput::NeighborUp {
            peer: boot,
            neighbors: vec![boot],
            now_ms: 100,
            unix_now_secs: 1_700_000_000,
        });
        let catchup_idx = fx
            .iter()
            .position(|e| matches!(e, MeshEffect::PublishNeighborCatchup { peer } if *peer == boot))
            .expect("PublishNeighborCatchup");
        let presence_idx = fx
            .iter()
            .position(|e| {
                matches!(
                    e,
                    MeshEffect::Send {
                        scope: Scope::Swarm,
                        msg: MeshMsg::Presence { id, neighbors },
                        ..
                    } if *id == me && neighbors == &vec![boot]
                )
            })
            .expect("Presence sent");
        assert!(catchup_idx < presence_idx, "catchup (Version) before Presence");
        assert!(fx.iter().any(|e| matches!(e, MeshEffect::PersistPeerBook)));
        assert!(fx.iter().any(|e| matches!(
            e,
            MeshEffect::LinkStatusChanged {
                state: LinkState::Connected,
                peers: 1
            }
        )));
        assert_eq!(s.status(), (LinkState::Connected, 1));
        assert_eq!(s.book().ids(), &[boot]);

        // NeighborDown to 0 peers sends Version before Presence, transitions to Reconnecting,
        // and schedules exponential backoff from REJOIN_MIN_MS up to REJOIN_MAX_MS.
        let fx = s.handle(MeshInput::NeighborDown {
            peer: boot,
            neighbors: vec![],
            now_ms: 1_000,
            unix_now_secs: 1_700_000_010,
        });
        let ver_idx = fx
            .iter()
            .position(|e| matches!(e, MeshEffect::Send { msg: MeshMsg::Version { .. }, .. }))
            .expect("Version sent");
        let pres_idx = fx
            .iter()
            .position(|e| matches!(e, MeshEffect::Send { msg: MeshMsg::Presence { .. }, .. }))
            .expect("Presence sent");
        assert!(ver_idx < pres_idx, "Version precedes Presence on NeighborDown");
        assert!(fx.iter().any(|e| matches!(
            e,
            MeshEffect::LinkStatusChanged {
                state: LinkState::Reconnecting,
                peers: 0
            }
        )));

        // Rejoin fires at 1_000 + 1_000 = 2_000, then +2_000 = 4_000, +4_000 = 8_000,
        // +8_000 = 16_000, +16_000 = 32_000 (capped at REJOIN_MAX_MS).
        let mut fired_at = Vec::new();
        for t in (1_000..=50_000).step_by(500) {
            let fx = s.handle(MeshInput::RejoinTick {
                now_ms: t,
                unix_now_secs: 1_700_000_010,
                peer_max_age_secs: None,
            });
            for e in fx {
                if let MeshEffect::Rejoin { targets, .. } = e {
                    assert_eq!(targets, vec![boot]);
                    fired_at.push(t);
                }
            }
        }
        let gaps: Vec<u64> = fired_at.windows(2).map(|w| w[1] - w[0]).collect();
        assert_eq!(
            &gaps[..5],
            &[
                REJOIN_MIN_MS * 2,
                REJOIN_MIN_MS * 4,
                REJOIN_MIN_MS * 8,
                REJOIN_MAX_MS,
                REJOIN_MAX_MS
            ]
        );

        // Going offline suppresses rejoin; coming back online fires immediately.
        let fx = s.handle(MeshInput::OnlineChanged {
            online: false,
            now_ms: 51_000,
        });
        assert!(fx.iter().any(|e| matches!(
            e,
            MeshEffect::LinkStatusChanged {
                state: LinkState::Offline,
                peers: 0
            }
        )));
        assert!(s
            .handle(MeshInput::RejoinTick {
                now_ms: 100_000,
                unix_now_secs: 1_700_000_100,
                peer_max_age_secs: None,
            })
            .is_empty());

        let fx = s.handle(MeshInput::OnlineChanged {
            online: true,
            now_ms: 100_500,
        });
        assert!(fx.iter().any(|e| matches!(
            e,
            MeshEffect::LinkStatusChanged {
                state: LinkState::Reconnecting,
                peers: 0
            }
        )));
        let fx = s.handle(MeshInput::RejoinTick {
            now_ms: 100_500,
            unix_now_secs: 1_700_000_100,
            peer_max_age_secs: None,
        });
        assert!(fx.iter().any(|e| matches!(e, MeshEffect::Rejoin { .. })));

        // Lonely host respects custom rejoin_max_ms.
        let mut host = make_session(me, None, Some(REJOIN_LONELY_HOST_MAX_MS));
        let mut t = 0u64;
        for _ in 0..12 {
            t += REJOIN_LONELY_HOST_MAX_MS;
            let _ = host.handle(MeshInput::RejoinTick {
                now_ms: t,
                unix_now_secs: 1_700_000_000,
                peer_max_age_secs: None,
            });
        }
        assert_eq!(host.rejoin().next_at(), Some(t + REJOIN_LONELY_HOST_MAX_MS));
    }

    #[test]
    fn chunk_reassembly_and_antientropy_escalation() {
        let me = [1; 32];
        let peer = [2; 32];
        let mut s = make_session(me, Some(peer), None);
        let _ = s.handle(MeshInput::NeighborUp {
            peer,
            neighbors: vec![peer],
            now_ms: 0,
            unix_now_secs: 0,
        });

        // Large LWW payload splits into multiple chunk frames and reassembles cleanly.
        let big = MeshMsg::Sync(SyncMsg::Lww {
            path: "blob.bin".into(),
            version: 7,
            bytes: vec![0x5a; MESH_CHUNK_PAYLOAD * 2 + 17],
        });
        let frames = encode_mesh_frames(&big);
        assert_eq!(frames.len(), 3);
        let mut delivered = None;
        for (i, plain) in frames.into_iter().enumerate() {
            let fx = s.handle(MeshInput::Frame {
                from: peer,
                direct: true,
                plain,
                now_ms: 100 + i as u64,
                unix_now_secs: 0,
                can_answer_auth_complete: false,
            });
            for e in fx {
                if let MeshEffect::DeliverMessage { msg, .. } = e {
                    delivered = Some(msg);
                }
            }
        }
        assert!(matches!(
            delivered,
            Some(MeshMsg::Sync(SyncMsg::Lww { ref path, version: 7, ref bytes }))
            if path == "blob.bin" && bytes.len() == MESH_CHUNK_PAYLOAD * 2 + 17
        ));

        // Silent neighbor escalates anti-entropy Hello from Neighbors to Swarm after
        // AE_ESCALATE_AFTER unanswered rounds.
        let mut scopes = Vec::new();
        let mut t = 0u64;
        while scopes.len() <= AE_ESCALATE_AFTER as usize {
            t += AE_IMAX_MS + 1_000;
            let fx = s.handle(MeshInput::AeTick {
                now_ms: t,
                generation: 0,
                neighbors: vec![peer],
                external_shed: None,
            });
            for e in fx {
                if let MeshEffect::PublishHello { scope } = e {
                    scopes.push(scope);
                }
            }
        }
        assert!(
            scopes[..AE_ESCALATE_AFTER as usize]
                .iter()
                .all(|sc| *sc == Scope::Neighbors),
            "first {AE_ESCALATE_AFTER} rounds stay Neighbors: {scopes:?}"
        );
        assert_eq!(
            *scopes.last().unwrap(),
            Scope::Swarm,
            "silent neighbor escalates to Swarm: {scopes:?}"
        );

        // Answering with a direct Hello resets escalation back to Neighbors.
        let _ = s.handle(MeshInput::HelloObserved {
            from: peer,
            cmp: HelloCmp::default(),
            now_ms: t + 100,
        });
        let fx = s.handle(MeshInput::AeTick {
            now_ms: t + AE_IMAX_MS + 5_000,
            generation: 0,
            neighbors: vec![peer],
            external_shed: None,
        });
        assert!(fx.iter().any(|e| matches!(
            e,
            MeshEffect::PublishHello {
                scope: Scope::Neighbors
            }
        )));

        // Lagged throttles LogLagged to 10s, increments lagged + losses, and invalidates AuthCompletes.
        let fx1 = s.handle(MeshInput::Lagged { now_ms: t + 1_000 });
        assert!(fx1.iter().any(|e| matches!(e, MeshEffect::LogLagged)));
        assert!(fx1.iter().any(|e| matches!(e, MeshEffect::InboundLost)));
        let fx2 = s.handle(MeshInput::Lagged { now_ms: t + 2_000 });
        assert!(!fx2.iter().any(|e| matches!(e, MeshEffect::LogLagged)), "throttled within 10s");
        let fx3 = s.handle(MeshInput::Lagged {
            now_ms: t + 1_000 + LAG_LOG_INTERVAL_MS,
        });
        assert!(fx3.iter().any(|e| matches!(e, MeshEffect::LogLagged)), "logged again after 10s");
        assert_eq!(s.stats().lagged, 3);
    }

    #[test]
    fn version_monitor_reports_mismatch_and_pre_versioning_grace_expiry() {
        let me = [1; 32];
        let old_peer = [2; 32];
        let silent_v0 = [3; 32];
        let mut s = make_session(me, None, None);

        // Explicit mismatched Version flags immediately (once).
        let ver_frame = encode_mesh_frames(&MeshMsg::Version {
            id: old_peer,
            proto: PROTOCOL_VERSION + 1,
        })
        .pop()
        .unwrap();
        let fx = s.handle(MeshInput::Frame {
            from: old_peer,
            direct: true,
            plain: ver_frame.clone(),
            now_ms: 100,
            unix_now_secs: 0,
            can_answer_auth_complete: true,
        });
        assert!(fx.iter().any(|e| matches!(
            e,
            MeshEffect::ProtocolMismatch(p) if p.id == old_peer && p.proto == PROTOCOL_VERSION + 1
        )));
        assert!(s
            .handle(MeshInput::Frame {
                from: old_peer,
                direct: true,
                plain: ver_frame,
                now_ms: 200,
                unix_now_secs: 0,
                can_answer_auth_complete: true,
            })
            .is_empty());

        // Single bare Presence flags as v0 once VERSION_GRACE_MS elapses on VersionTick.
        let pres_frame = encode_mesh_frames(&MeshMsg::Presence {
            id: silent_v0,
            neighbors: vec![me],
        })
        .pop()
        .unwrap();
        let fx = s.handle(MeshInput::Frame {
            from: silent_v0,
            direct: true,
            plain: pres_frame,
            now_ms: 1_000,
            unix_now_secs: 0,
            can_answer_auth_complete: true,
        });
        assert!(!fx.iter().any(|e| matches!(e, MeshEffect::ProtocolMismatch(_))));
        assert!(s
            .handle(MeshInput::VersionTick {
                now_ms: 1_000 + VERSION_GRACE_MS - 1,
            })
            .is_empty());
        let fx = s.handle(MeshInput::VersionTick {
            now_ms: 1_000 + VERSION_GRACE_MS,
        });
        assert!(fx.iter().any(|e| matches!(
            e,
            MeshEffect::ProtocolMismatch(p) if p.id == silent_v0 && p.proto == 0
        )));
    }

    #[test]
    fn outqueue_shed_triggers_antientropy_recovery_round() {
        let me = [1; 32];
        let peer = [2; 32];
        let mut s = make_session(me, Some(peer), None);
        let _ = s.handle(MeshInput::NeighborUp {
            peer,
            neighbors: vec![peer],
            now_ms: 0,
            unix_now_secs: 0,
        });

        // Push distinct large messages until OutQueue exceeds OUT_QUEUE_MAX_BYTES and sheds.
        let payload = vec![0x42u8; 256 * 1024];
        let count = (OUT_QUEUE_MAX_BYTES / payload.len()) + 3;
        for i in 0..count {
            let msg = MeshMsg::Sync(SyncMsg::Lww {
                path: format!("f{i}.bin"),
                version: 1,
                bytes: payload.clone(),
            });
            s.enqueue(Scope::Swarm, Some(format!("f{i}.bin")), &msg);
        }
        assert!(s.out_queue().shed() > 0, "queue must shed past budget");

        // On the next AE tick, session observes the shed delta, logs it, and forces an
        // anti-entropy repair Hello well before AE_IMAX_MS.
        let fx = s.handle(MeshInput::AeTick {
            now_ms: AE_IMIN_MS + 100,
            generation: 0,
            neighbors: vec![peer],
            external_shed: None,
        });
        assert!(fx
            .iter()
            .any(|e| matches!(e, MeshEffect::LogOutboundShed { count } if *count > 0)));
        assert!(
            fx.iter().any(|e| matches!(e, MeshEffect::PublishHello { .. })),
            "shedding forces an immediate anti-entropy repair round"
        );
        assert_eq!(s.stats().shed, s.out_queue().shed());
        assert_eq!(s.stats().ae.losses, 1);

        // Drain confirms frames pop cleanly.
        assert!(s.pop_outbound().is_some());
    }

    #[test]
    fn auth_complete_request_and_answer_rate_limit_and_catch_up_source() {
        let me = [1; 32];
        let host = [2; 32];
        let member = [3; 32];
        let founder = [9; 32];
        let mut s = make_session(me, Some(host), None);

        // Direct AuthComplete from member records CatchUpSource::AuthComplete.
        let ac = encode_mesh_frames(&MeshMsg::AuthComplete {
            id: member,
            founder: Some(founder),
        })
        .pop()
        .unwrap();
        let _ = s.handle(MeshInput::Frame {
            from: member,
            direct: true,
            plain: ac,
            now_ms: 100,
            unix_now_secs: 0,
            can_answer_auth_complete: false,
        });

        let hello = encode_mesh_frames(&MeshMsg::Sync(SyncMsg::Hello {
            versions: Default::default(),
            lww_versions: Default::default(),
        }))
        .pop()
        .unwrap();
        let fx = s.handle(MeshInput::Frame {
            from: member,
            direct: true,
            plain: hello,
            now_ms: 200,
            unix_now_secs: 0,
            can_answer_auth_complete: false,
        });
        assert!(fx.iter().any(|e| matches!(
            e,
            MeshEffect::DeliverMessage {
                from,
                catch_up: Some(CatchUpSource::AuthComplete { founder: Some(f) }),
                losses: 0,
                ..
            } if *from == member && *f == founder
        )));

        // After Lagged, AuthCompleteRequestTick emits AuthCompleteRequest every AUTH_COMPLETE_REQUEST_MS.
        let _ = s.handle(MeshInput::Lagged { now_ms: 300 });
        let fx = s.handle(MeshInput::AuthCompleteRequestTick {
            now_ms: 400,
            claim_waits_for_catch_up: true,
        });
        assert!(fx.iter().any(|e| matches!(
            e,
            MeshEffect::Send {
                scope: Scope::Swarm,
                msg: MeshMsg::AuthCompleteRequest,
                ..
            }
        )));
        assert!(s
            .handle(MeshInput::AuthCompleteRequestTick {
                now_ms: 400 + AUTH_COMPLETE_REQUEST_MS - 1,
                claim_waits_for_catch_up: true,
            })
            .is_empty());

        // Host answers direct AuthCompleteRequest, rate-limited by AUTH_COMPLETE_ANSWER_MS.
        let mut host_s = make_session(host, None, None);
        let req = encode_mesh_frames(&MeshMsg::AuthCompleteRequest)
            .pop()
            .unwrap();
        let fx1 = host_s.handle(MeshInput::Frame {
            from: me,
            direct: true,
            plain: req.clone(),
            now_ms: 1_000,
            unix_now_secs: 0,
            can_answer_auth_complete: true,
        });
        assert!(fx1
            .iter()
            .any(|e| matches!(e, MeshEffect::AnswerAuthComplete { from } if *from == me)));
        let fx2 = host_s.handle(MeshInput::Frame {
            from: me,
            direct: true,
            plain: req.clone(),
            now_ms: 1_000 + AUTH_COMPLETE_ANSWER_MS - 1,
            unix_now_secs: 0,
            can_answer_auth_complete: true,
        });
        assert!(fx2.is_empty(), "rate-limited within AUTH_COMPLETE_ANSWER_MS");
        let fx3 = host_s.handle(MeshInput::Frame {
            from: me,
            direct: true,
            plain: req,
            now_ms: 1_000 + AUTH_COMPLETE_ANSWER_MS,
            unix_now_secs: 0,
            can_answer_auth_complete: true,
        });
        assert!(fx3
            .iter()
            .any(|e| matches!(e, MeshEffect::AnswerAuthComplete { from } if *from == me)));
    }

    #[test]
    fn session_out_of_sync_digest_pacer_and_manual_resync_flow() {
        use crate::sync::pacer::PACE_QUEUE_HIGH_WATERMARK;
        use crate::sync::resync::{DIGEST_CHECK_INTERVAL_MS, OUT_OF_SYNC_CONFIRM_MS, RESEND_COOLDOWN_MS};

        let me = [1; 32];
        let peer = [2; 32];
        let mut s = make_session(me, Some(peer), None);
        s.handle(MeshInput::NeighborUp {
            peer,
            neighbors: vec![peer],
            now_ms: 100,
            unix_now_secs: 1_700_000_000,
        });

        // Periodic AeTick emits SendStateDigest once DIGEST_CHECK_INTERVAL_MS elapses.
        let fx = s.handle(MeshInput::AeTick {
            now_ms: DIGEST_CHECK_INTERVAL_MS,
            generation: 0,
            neighbors: vec![peer],
            external_shed: None,
        });
        assert!(fx.iter().any(|e| matches!(e, MeshEffect::SendStateDigest)));

        // First digest mismatch emits Hello; confirmed mismatch emits ResyncRequest + TriggerPacedFullResend.
        let fx_first = s.handle(MeshInput::PeerStateDigest {
            from: peer,
            remote_digest: [9; 32],
            local_digest: [1; 32],
            now_ms: 40_000,
        });
        assert!(fx_first.iter().any(|e| matches!(e, MeshEffect::PublishHello { scope: Scope::Neighbors })));
        assert!(!fx_first.iter().any(|e| matches!(e, MeshEffect::TriggerPacedFullResend)));

        let fx_confirm = s.handle(MeshInput::PeerStateDigest {
            from: peer,
            remote_digest: [9; 32],
            local_digest: [1; 32],
            now_ms: 40_000 + OUT_OF_SYNC_CONFIRM_MS,
        });
        assert!(fx_confirm.iter().any(|e| matches!(e, MeshEffect::SendResyncRequest)));
        assert!(fx_confirm.iter().any(|e| matches!(e, MeshEffect::TriggerPacedFullResend)));
        assert_eq!(s.stats().out_of_sync_resends, 1);

        // Enqueue bulk resend and drain via PaceTick; stalls above watermark, drains below.
        s.enqueue_full_resend(
            Scope::Swarm,
            vec![SyncMsg::Lww { path: "big.bin".into(), version: 1, bytes: vec![0; 1024] }],
        );
        assert!(s.has_pending_bulk());
        assert!(s.stats().bulk_pending_bytes > 0);
        assert!(s.handle(MeshInput::PaceTick { out_queued_bytes: PACE_QUEUE_HIGH_WATERMARK }).is_empty());
        let drained = s.handle(MeshInput::PaceTick { out_queued_bytes: 0 });
        assert!(drained.iter().any(|e| matches!(e, MeshEffect::SendBulk { items } if items.len() == 1)));
        assert!(!s.has_pending_bulk());

        // Cooldown suppresses PeerResyncRequest until RESEND_COOLDOWN_MS elapses.
        assert!(s.handle(MeshInput::PeerResyncRequest { from: peer, now_ms: 50_000 + RESEND_COOLDOWN_MS - 1 }).is_empty());
        let fx_req = s.handle(MeshInput::PeerResyncRequest { from: peer, now_ms: 50_000 + RESEND_COOLDOWN_MS });
        assert!(fx_req.iter().any(|e| matches!(e, MeshEffect::TriggerPacedFullResend)));

        // ManualResync works for ReadWrite, Sink, and Scoped.
        let fx_manual_rw = s.handle(MeshInput::ManualResync { now_ms: 200_000 });
        assert!(fx_manual_rw.iter().any(|e| matches!(e, MeshEffect::PublishHello { scope: Scope::Swarm })));
        assert!(fx_manual_rw.iter().any(|e| matches!(e, MeshEffect::SendResyncRequest)));
        assert!(fx_manual_rw.iter().any(|e| matches!(e, MeshEffect::TriggerPacedFullResend)));

        s.set_sync_mode(SyncMode::sink());
        let fx_manual_sink = s.handle(MeshInput::ManualResync { now_ms: 201_000 });
        assert!(fx_manual_sink.iter().any(|e| matches!(e, MeshEffect::PublishHello { scope: Scope::Swarm })));
        assert!(fx_manual_sink.iter().any(|e| matches!(e, MeshEffect::SendResyncRequest)));
        assert!(!fx_manual_sink.iter().any(|e| matches!(e, MeshEffect::TriggerPacedFullResend)));

        s.set_sync_mode(SyncMode::scoped(["in/"], ["out/"]));
        let fx_manual_scoped = s.handle(MeshInput::ManualResync { now_ms: 202_000 });
        assert!(fx_manual_scoped.iter().any(|e| matches!(e, MeshEffect::PublishHello { scope: Scope::Swarm })));
        assert!(!fx_manual_scoped.iter().any(|e| matches!(e, MeshEffect::SendResyncRequest)));
        assert!(!fx_manual_scoped.iter().any(|e| matches!(e, MeshEffect::TriggerPacedFullResend)));
    }

    #[test]
    fn scoped_local_mode_suppresses_outbound_and_inbound_state_digest() {
        let mut s = make_session([1; 32], None, Some(1_000));
        s.set_sync_mode(SyncMode::scoped(["in/"], ["out/"]));
        let peer = [2; 32];
        s.handle(MeshInput::NeighborUp {
            peer,
            neighbors: vec![peer],
            now_ms: 1_100,
            unix_now_secs: 1,
        });

        let fx_tick = s.handle(MeshInput::AeTick {
            now_ms: 1_000 + crate::sync::resync::DIGEST_CHECK_INTERVAL_MS + 10,
            generation: 0,
            neighbors: vec![peer],
            external_shed: Some(0),
        });
        assert!(!fx_tick.iter().any(|e| matches!(e, MeshEffect::SendStateDigest)));

        // Repeated mismatching PeerStateDigest ticks must never trigger Hello or full resend.
        for t in [2_000u64, 20_000, 100_000] {
            let fx = s.handle(MeshInput::PeerStateDigest {
                from: peer,
                remote_digest: [0xAA; 32],
                local_digest: [0xBB; 32],
                now_ms: t,
            });
            assert!(fx.is_empty(), "scoped peer must ignore PeerStateDigest at t={t}");
        }
    }

    #[test]
    fn peer_scope_table_suppresses_digest_and_evicts_on_neighbor_down() {
        let mut s = make_session([1; 32], None, Some(1_000));
        let peer = [2; 32];
        s.handle(MeshInput::NeighborUp {
            peer,
            neighbors: vec![peer],
            now_ms: 1_100,
            unix_now_secs: 1,
        });

        assert!(s
            .handle(MeshInput::PeerScopeObserved {
                peer,
                scoped: true,
                now_ms: 1_200,
            })
            .is_empty());

        for t in [2_000u64, 20_000, 100_000] {
            let fx = s.handle(MeshInput::PeerStateDigest {
                from: peer,
                remote_digest: [0xAA; 32],
                local_digest: [0xBB; 32],
                now_ms: t,
            });
            assert!(fx.is_empty(), "known scoped peer must not trigger out-of-sync");
        }

        // NeighborDown evicts the peer scope entry; subsequent digest is processed normally.
        s.handle(MeshInput::NeighborDown {
            peer,
            neighbors: vec![],
            now_ms: 101_000,
            unix_now_secs: 101,
        });
        let fx_after = s.handle(MeshInput::PeerStateDigest {
            from: peer,
            remote_digest: [0xAA; 32],
            local_digest: [0xBB; 32],
            now_ms: 102_000,
        });
        assert!(fx_after.iter().any(|e| matches!(e, MeshEffect::PublishHello { .. })));
    }

    #[test]
    fn peer_scope_table_clears_when_unscoped_and_enforces_cap() {
        let mut table = PeerScopeTable::default();
        let p0 = [0; 32];
        table.observe(p0, true, 10);
        assert!(table.is_scoped(&p0));
        table.observe(p0, false, 20);
        assert!(!table.is_scoped(&p0));

        // Insert PEER_SCOPE_MAX_PEERS + 10 distinct peers with monotonically increasing timestamps.
        for i in 0..(PEER_SCOPE_MAX_PEERS + 10) {
            let mut pid = [0u8; 32];
            pid[..4].copy_from_slice(&(i as u32).to_be_bytes());
            table.observe(pid, true, 1_000 + i as u64);
        }
        assert_eq!(table.scoped.len(), PEER_SCOPE_MAX_PEERS);
        // Oldest 10 (0..10) were evicted; newest survive.
        let mut oldest = [0u8; 32];
        oldest[..4].copy_from_slice(&0u32.to_be_bytes());
        assert!(!table.is_scoped(&oldest));
        let mut newest = [0u8; 32];
        newest[..4].copy_from_slice(&((PEER_SCOPE_MAX_PEERS + 9) as u32).to_be_bytes());
        assert!(table.is_scoped(&newest));
    }

    #[test]
    fn neighbor_up_catchup_in_mode_emits_scoped_hello_for_scoped_mode() {
        let auth = AuthSession::new(AuthConfig::native());
        let mut syncer = Syncer::new("peer");
        let _ = syncer.local_text("in/a.md", "hi\n").unwrap();

        let rw = neighbor_up_catchup_in_mode(
            &auth,
            &syncer,
            [1; 32],
            false,
            false,
            false,
            false,
            |_| false,
            &SyncMode::ReadWrite,
        );
        assert!(rw.iter().any(|(_, _, m)| matches!(m, MeshMsg::Sync(SyncMsg::Hello { .. }))));

        let scoped_mode = SyncMode::scoped(["in/"], ["out/"]);
        let scoped = neighbor_up_catchup_in_mode(
            &auth,
            &syncer,
            [1; 32],
            false,
            false,
            false,
            false,
            |_| false,
            &scoped_mode,
        );
        assert!(scoped
            .iter()
            .any(|(_, _, m)| matches!(m, MeshMsg::Sync(SyncMsg::ScopedHello { .. }))));
        assert!(!scoped
            .iter()
            .any(|(_, _, m)| matches!(m, MeshMsg::Sync(SyncMsg::Hello { .. }))));
    }
}
