//! Gossip session event loop, outbound queue drain, recovery timer, lane worker, and catch-up helpers.

use super::auth::Auth;
use super::node::Mesh;
use super::session::GossipTreeSync;
use super::store::{
    epoch_store_key, hex32, load_peer_book, persist_peer_book, trust_store_key, LateLease,
    TrustAction,
};
use super::text_recovery::{DirectHello, LaneRequest, MeshText, Publish, RetryReason};
use crate::sync::recovery::SessionRebirths;
use futures_util::{FutureExt, StreamExt};
use iroh::EndpointId;
use iroh_gossip::{Event, GossipReceiver, GossipSender};
use riftpipe_core::network::reconnect::{link_state, rejoin_targets, LinkState, Rejoin};
use riftpipe_core::sync::antientropy::{AeStats, AntiEntropy, AE_TICK_MS};
use riftpipe_core::sync::outqueue::{coalesce_key, OutQueue, Scope};
use riftpipe_core::sync::MeshMsg;
use std::rc::Rc;

/// A `storage` event listener on `window`, removed when dropped (the closure
/// must not outlive its registration).
pub(super) struct StorageListener {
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
pub(super) struct WindowListener {
    event: &'static str,
    closure: wasm_bindgen::closure::Closure<dyn FnMut(web_sys::Event)>,
}

impl WindowListener {
    pub(super) fn add(event: &'static str, f: impl FnMut(web_sys::Event) + 'static) -> Option<WindowListener> {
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

/// The sync's one outbound queue (see `core::outqueue`) + the drain task's wakeup.
#[derive(Clone)]
pub(super) struct Out {
    pub(super) q: std::rc::Rc<std::cell::RefCell<OutQueue>>,
    pub(super) wake: futures_channel::mpsc::UnboundedSender<()>,
}

impl Out {
    pub(super) fn push(&self, scope: Scope, key: Option<String>, m: &MeshMsg) {
        self.q.borrow_mut().push(scope, key, m);
        let _ = self.wake.unbounded_send(());
    }
    pub(super) fn swarm(&self, m: &MeshMsg) {
        self.push(Scope::Swarm, None, m)
    }
    pub(super) fn swarm_all(&self, msgs: Vec<MeshMsg>) {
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
    cipher: std::rc::Rc<riftpipe_core::security::crypto::MeshCipher>,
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
pub(super) struct MeshStats {
    pub(super) ae: AeStats,
    /// Gossip `Lagged` events (the library dropped messages for us).
    pub(super) lagged: u64,
    /// Partial chunked messages the assembler dropped.
    pub(super) evictions: u64,
    /// Queued messages dropped over the outbound byte budget.
    pub(super) shed: u64,
    /// Queued LWW updates replaced by a newer one for the same path.
    pub(super) coalesced: u64,
    /// Messages waiting in the outbound queue.
    pub(super) queued: usize,
}

/// Write the board's OPFS claimed-marker once it first has a founder, so the
/// claim survives a lost localStorage (see [`Auth::set_claimed_hint`]).
pub(super) fn mark_claimed_if_due(auth: &std::rc::Rc<std::cell::RefCell<Auth>>, topic: [u8; 32]) {
    if auth.borrow_mut().take_claim_to_mark() {
        wasm_bindgen_futures::spawn_local(async move { crate::storage::opfs::mark_board_claimed(&topic).await });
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
pub(super) fn status_json(state: LinkState, peers: usize) -> String {
    format!(r#"{{"state":"{}","peers":{peers}}}"#, state.as_str())
}

/// The status with no active session (`meshStatus()`, and the event on teardown).
pub(super) const IDLE_STATUS: &str = r#"{"state":"idle","peers":0}"#;

/// How often the recovery task checks the board's text files while nothing is pending (every second
/// otherwise). This idle sweep catches a checkout edited outside `produce` and a sibling tab's commit
/// whose wake was missed.
pub(super) const RECOVERY_IDLE_SWEEP_MS: f64 = 30_000.0;

/// The text lane's recovery, off the receive loop: a wake or the idle sweep
/// ([`RECOVERY_IDLE_SWEEP_MS`]) starts a sweep of every text path; the pending tick (every second
/// while something is pending) retries the blocked ones and carries an unfinished sweep on. Sends on
/// `released` after a wake or a retry that released a held path, so the loop starts an anti-entropy
/// round.
pub(super) fn spawn_recovery(
    lane: Rc<MeshText>,
    mut wakes: futures_channel::mpsc::Receiver<RetryReason>,
    released: futures_channel::mpsc::UnboundedSender<()>,
) {
    wasm_bindgen_futures::spawn_local(async move {
        let mut last = js_sys::Date::now();
        loop {
            let mut tick = gloo_timers::future::TimeoutFuture::new(1_000).fuse();
            let woken = futures_util::select! {
                wake = wakes.next() => match wake {
                    Some(reason) => Some(reason),
                    None => break,
                },
                _ = tick => None,
            };
            if !lane.session_alive() {
                break;
            }
            let now = js_sys::Date::now();
            let sweep = now - last >= RECOVERY_IDLE_SWEEP_MS;
            if woken.is_none() && !sweep && !lane.retry_pending() {
                continue;
            }
            let reason = woken.unwrap_or(if sweep {
                RetryReason::IdleSweep
            } else {
                RetryReason::Pending
            });
            if reason.sweeps() {
                // A sibling tab from before the record token may have written records without
                // setting it, so recheck every cached record against OPFS. (A sibling wake has
                // already forgotten them in the recovery WakeListener, before this loop ran.)
                crate::storage::opfs::forget_known_records(&lane.topic());
                last = now;
            }
            let changed = lane.clone().retry(reason).await;
            if (woken.is_some() || changed) && released.unbounded_send(()).is_err() {
                break;
            }
        }
    });
}

/// The most receive-loop requests [`spawn_lane_worker`] hands to one [`MeshText::process_batch`].
const LANE_BATCH_MAX: usize = 16;

/// A direct sender whose Hellos this session may catch up to: one that holds the board's full
/// auth log and sent it to us ahead of its Hello, so once we have caught up with it, we know
/// every claim it knows (SECURITY.md → *Known limits*).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CatchUpSource {
    /// The link's host (`bootstrap`), as before `MeshMsg::AuthComplete`: an older host never sends
    /// one, and the host's auth log arrives ahead of its Hello.
    Host,
    /// A peer that sent us `MeshMsg::AuthComplete` itself, naming the `founder` of its trust log.
    AuthComplete { founder: Option<[u8; 32]> },
}

impl CatchUpSource {
    /// The sender of a direct message, if it is one: its latest `AuthComplete`, else the link's host,
    /// while that may still count as a host from before `AuthComplete` (`AuthCompletes::of_host`).
    /// Only for a session that joined by a link (`bootstrap`): one that hosts the board has no
    /// claim wait, and catches up with no one, as before.
    pub(super) fn of(from: [u8; 32], direct: bool, bootstrap: Option<[u8; 32]>, auth_completes: &AuthCompletes) -> Option<Self> {
        if !direct || bootstrap.is_none() {
            return None;
        }
        match auth_completes.founders.get(&from) {
            Some(&founder) => Some(Self::AuthComplete { founder }),
            None => (bootstrap == Some(from) && auth_completes.of_host(from)).then_some(Self::Host),
        }
    }

    /// Whether a Hello from this sender counts for catch-up when our trust log names `ours` as its
    /// founder. A sender that knows a claim we haven't applied yet doesn't count until we have:
    /// a claim made in between would fork us off that board.
    pub(super) fn counts(self, ours: Option<[u8; 32]>) -> bool {
        match self {
            Self::Host => true,
            Self::AuthComplete { founder } => founder.is_none() || founder == ours,
        }
    }
}

/// The neighbors that told us straight that they hold the board's full auth log
/// (`MeshMsg::AuthComplete`), with the founder each named last, and what makes those entries stale.
/// An entry lasts only while its peer stays our neighbor: a peer that learned a claim while away
/// would otherwise still count as naming none, should its fresh `AuthComplete` and trust log be lost
/// on reconnect. Its next neighbor catch-up sends a fresh one. Every entry goes when we lose
/// messages (`AuthCompletes::lost`): the lost ones may hold a newer `AuthComplete`, the claim it
/// names, or a `NeighborDown`, from a peer that is still our neighbor.
#[derive(Default)]
pub(super) struct AuthCompletes {
    pub(super) founders: std::collections::BTreeMap<[u8; 32], Option<[u8; 32]>>,
    /// Every peer that ever sent us one straight. Such a peer never counts as a host from before
    /// `AuthComplete` (`CatchUpSource::Host`, whose Hellos count whatever claim it knows), only by
    /// its current entry.
    pub(super) senders: std::collections::BTreeSet<[u8; 32]>,
    /// How many times we lost messages. A lane message tagged before the latest loss counts for
    /// catch-up no more (`LaneTag::Message`); since the first, the link's host counts only by
    /// `AuthComplete`: its auth log may be among the lost.
    pub(super) losses: u64,
    /// When we last asked the neighbors for a fresh `AuthComplete` (`MeshMsg::AuthCompleteRequest`).
    pub(super) last_request_ms: Option<u64>,
}

impl AuthCompletes {
    /// An `AuthComplete` from `from`. It counts only from the peer it names, straight: a relayed
    /// one says nothing about what reached us from that peer, and in what order.
    pub(super) fn note(&mut self, from: [u8; 32], direct: bool, my_id: [u8; 32], id: [u8; 32], founder: Option<[u8; 32]>) {
        if direct && id == from && id != my_id {
            self.founders.insert(id, founder);
            self.senders.insert(id);
        }
    }

    /// Whether the link's host `host` may still count as a host from before `AuthComplete`: it never
    /// sent one, and we have lost no message this session.
    fn of_host(&self, host: [u8; 32]) -> bool {
        self.losses == 0 && !self.senders.contains(&host)
    }

    /// `peer` is no longer our neighbor (`Event::NeighborDown`).
    pub(super) fn forget(&mut self, peer: [u8; 32]) {
        self.founders.remove(&peer);
    }

    /// We lost received messages (gossip `Lagged`, a lane batch that failed): any entry may be
    /// stale, so only an `AuthComplete` that arrives after the gap counts.
    pub(super) fn lost(&mut self) {
        self.founders.clear();
        self.losses += 1;
    }

    /// Whether to send `MeshMsg::AuthCompleteRequest` at `now_ms`: since a loss, every
    /// `AUTH_COMPLETE_REQUEST_MS` while the claim still `waits` for catch-up. An `AuthComplete` alone
    /// doesn't stop it: its sender may leave before its Hello lands, or lie.
    pub(super) fn request_due(&mut self, now_ms: u64, waits: bool) -> bool {
        let due = self.losses > 0
            && waits
            && self.last_request_ms.is_none_or(|at| now_ms.saturating_sub(at) >= riftpipe_core::sync::AUTH_COMPLETE_REQUEST_MS);
        if due {
            self.last_request_ms = Some(now_ms);
        }
        due
    }
}

/// The claim wait's side of a gossip event, for a link-joined session: `NeighborDown` forgets that
/// neighbor's `AuthComplete`; `Lagged` lost messages ([`lost_messages`]).
pub(super) fn catch_up_on_event(event: &Event, auth_completes: &mut AuthCompletes, lane: &MeshText) {
    match event {
        Event::NeighborDown(id) => auth_completes.forget(*id.as_bytes()),
        Event::Lagged => lost_messages(auth_completes, lane),
        _ => {}
    }
}

/// We lost received messages: forget every `AuthComplete` ([`AuthCompletes::lost`]) and the Hello a
/// catch-up waits to confirm, which may predate a lost claim.
pub(super) fn lost_messages(auth_completes: &mut AuthCompletes, lane: &MeshText) {
    auth_completes.lost();
    lane.forget_catch_up_hello();
}

/// What the receive loop does with a lane request's result.
pub(super) enum LaneTag {
    /// A received data message: its Hello comparisons feed anti-entropy and catch-up (when its
    /// sender is a `CatchUpSource` and we lost no message since: `losses` is `AuthCompletes::losses`
    /// when it was received).
    Message { from: [u8; 32], catch_up: Option<CatchUpSource>, losses: u64 },
    /// An anti-entropy Hello (`Publish::Hello`; a failure counts as a loss) or the catch-up for a
    /// new neighbor (`Publish::Neighbor`).
    Publication(Publish),
}

/// The receive loop's side of the lane worker's results: which publications wait in the lane, and
/// what each result tells anti-entropy and catch-up.
#[derive(Default)]
pub(super) struct LaneResults {
    /// Each publication waits in the lane at most once: a second copy queued behind it would
    /// publish the same state again. Cleared when its result comes back.
    queued_publications: Vec<Publish>,
}

impl LaneResults {
    /// Whether to send `publication` to the lane: false while a copy of it is still queued.
    pub(super) fn queue(&mut self, publication: Publish) -> bool {
        if self.queued_publications.contains(&publication) {
            return false;
        }
        self.queued_publications.push(publication);
        true
    }

    pub(super) fn settle(
        &mut self,
        lane: &Rc<MeshText>,
        ae: &mut AntiEntropy,
        auth_completes: &mut AuthCompletes,
        now: u64,
        tag: LaneTag,
        result: Result<Vec<DirectHello>, ()>,
    ) {
        match (tag, result) {
            (LaneTag::Message { .. }, Err(())) => {
                // A batch that can't take the lock drops every message in it, a trust entry too.
                lost_messages(auth_completes, lane);
                ae.on_loss(now);
            }
            (LaneTag::Message { from, catch_up, losses }, Ok(hellos)) => {
                let catch_up = catch_up.filter(|_| losses == auth_completes.losses);
                for hello in hellos {
                    let cmp = match hello {
                        DirectHello::Writer { comparison, inventory, inventory_blocked } => {
                            if catch_up.is_some_and(|source| source.counts(lane.founder())) {
                                lane.remember_catch_up_hello(inventory, comparison.filter(|_| !inventory_blocked));
                            }
                            comparison
                        }
                        DirectHello::Reader(cmp) => Some(cmp),
                    };
                    if let Some(cmp) = cmp {
                        ae.on_hello(now, from, cmp);
                    }
                }
            }
            (LaneTag::Publication(publication), result) => {
                self.queued_publications.retain(|queued| *queued != publication);
                if matches!((publication, result), (Publish::Hello(_), Err(()))) {
                    ae.on_loss(now);
                }
            }
        }
    }
}

/// The text lane's message processing, off the receive loop: drains queued requests in order,
/// up to [`LANE_BATCH_MAX`] per [`MeshText::process_batch`], and sends each result back tagged.
fn spawn_lane_worker(
    lane: Rc<MeshText>,
    mut requests: futures_channel::mpsc::UnboundedReceiver<(LaneTag, LaneRequest)>,
    results: futures_channel::mpsc::UnboundedSender<(LaneTag, Result<Vec<DirectHello>, ()>)>,
) {
    wasm_bindgen_futures::spawn_local(async move {
        let mut pending = std::collections::VecDeque::new();
        loop {
            if pending.is_empty() {
                match requests.next().await {
                    Some(request) => pending.push_back(request),
                    None => break,
                }
            }
            while pending.len() < LANE_BATCH_MAX {
                match requests.try_recv() {
                    Ok(request) => pending.push_back(request),
                    Err(_) => break,
                }
            }
            if !lane.session_alive() {
                break;
            }
            let (mut tags, batch): (std::collections::VecDeque<_>, Vec<_>) = pending.drain(..).unzip();
            let (processed, rest) = lane.clone().process_batch(batch).await;
            for result in processed {
                let tag = tags.pop_front().expect("a tag per processed request");
                if results.unbounded_send((tag, result)).is_err() {
                    return;
                }
            }
            pending.extend(tags.into_iter().zip(rest));
        }
    });
}

pub(super) fn dispatch_mesh_event(event: &str, detail: &str) {
    if let Some(w) = web_sys::window() {
        let init = web_sys::CustomEventInit::new();
        init.set_detail(&wasm_bindgen::JsValue::from_str(detail));
        if let Ok(ev) = web_sys::CustomEvent::new_with_event_init_dict(event, &init) {
            let _ = w.dispatch_event(&ev);
        }
    }
}

pub(super) fn dispatch_auth_change(topic: &[u8; 32]) {
    dispatch_mesh_event("riftpipe:auth-change", &hex32(topic));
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

impl GossipTreeSync {
    pub fn new(
        mesh: Mesh,
        syncer: riftpipe_core::sync::Syncer,
        on_merged: crate::sync::tree_sync::OnChange,
        auth: Auth,
    ) -> GossipTreeSync {
        Self::with_rebirths(mesh, syncer, on_merged, auth, SessionRebirths::default())
    }

    pub(crate) fn with_rebirths(
        mesh: Mesh,
        syncer: riftpipe_core::sync::Syncer,
        on_merged: crate::sync::tree_sync::OnChange,
        auth: Auth,
        rebirths: SessionRebirths,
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
        let topic = auth.topic();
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
        spawn_drain(sender.clone(), cipher.clone(), queue.clone(), wake_rx);
        let out = Out { q: queue, wake: wake_tx };
        let stats = Rc::new(std::cell::Cell::new(MeshStats::default()));
        let held = Rc::new(std::cell::Cell::new(false));
        let (late_lease, acquire) = LateLease::start(topic, held.clone());
        let text = Rc::new(MeshText::new(topic, syncer.clone(), auth.clone(), Rc::downgrade(&session), held, out.clone(), on_merged, rebirths, bootstrap.is_some(), my_id));
        let (recovery_tx, recovery_rx) = futures_channel::mpsc::channel(1);
        {
            let mut wake = recovery_tx.clone();
            wasm_bindgen_futures::spawn_local(async move {
                if acquire.await.is_some() { let _ = wake.try_send(RetryReason::Lease); }
            });
        }
        let recovery_wake = crate::sync::recovery::WakeListener::new(topic, {
            let mut wake = recovery_tx.clone();
            move || { let _ = wake.try_send(RetryReason::SiblingWake); }
        });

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
        let ask_au = auth.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let out = ot;
            lane.clone().retry(RetryReason::Startup).await;
            let (released_tx, mut released_rx) = futures_channel::mpsc::unbounded::<()>();
            spawn_recovery(lane.clone(), recovery_rx, released_tx);
            let (lane_tx, lane_rx) = futures_channel::mpsc::unbounded();
            let (processed_tx, mut processed_rx) = futures_channel::mpsc::unbounded();
            spawn_lane_worker(lane.clone(), lane_rx, processed_tx);
            let request = |tag: LaneTag, action: TrustAction, incoming: Option<MeshMsg>, direct: Option<[u8; 32]>, publish: Publish| {
                let _ = lane_tx.unbounded_send((tag, LaneRequest { action, incoming, direct, publish }));
            };
            let mut lane_results = LaneResults::default();
            let publish = |lane_results: &mut LaneResults, publication: Publish| {
                if lane_results.queue(publication) {
                    request(LaneTag::Publication(publication), TrustAction::Refresh, None, None, publication);
                }
            };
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
            let mut auth_completes = AuthCompletes::default();
            let mut auth_complete_answers = riftpipe_core::sync::AuthCompleteAnswers::default();
            let bootstrap_id = bootstrap.map(|b| *b.as_bytes());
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
                Released,
                Processed(Option<(LaneTag, Result<Vec<DirectHello>, ()>)>),
                Net(Option<bool>),
                Ev(Option<Result<Event, iroh_gossip::Error>>),
            }
            let mut stop = stop_rx.fuse();
            loop {
                let wake = futures_util::select! {
                    _ = stop => Wake::Stop,
                    _ = ticks.next() => Wake::Tick,
                    _ = ae_ticks.next() => Wake::Ae,
                    _ = released_rx.next() => Wake::Released,
                    p = processed_rx.next() => Wake::Processed(p),
                    n = net_rx.next() => Wake::Net(n),
                    ev = receiver.next().fuse() => Wake::Ev(ev),
                };
                let ev = match wake {
                    Wake::Stop => break,
                    Wake::Released => {
                        ae.on_loss(js_sys::Date::now() as u64);
                        continue;
                    }
                    Wake::Processed(None) => break,
                    Wake::Processed(Some((tag, result))) => {
                        lane_results.settle(&lane, &mut ae, &mut auth_completes, js_sys::Date::now() as u64, tag, result);
                        continue;
                    }
                    Wake::Tick => {
                        let now = js_sys::Date::now() as u64;
                        let ask = ask_au.borrow_mut().ask_due(now);
                        if let Some(ask) = ask {
                            out.swarm(&ask);
                        }
                        // Swarm-wide like a Hello; only a neighbor answers (it must come straight).
                        if auth_completes.request_due(now, lane.claim_waits_for_catch_up()) {
                            out.swarm(&MeshMsg::AuthCompleteRequest);
                        }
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
                        let nbrs = snapshot(&receiver);
                        let gen = sy.borrow().generation();
                        if let Some(scope) = ae.poll(now, gen, &nbrs) {
                            publish(&mut lane_results, Publish::Hello(scope));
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
                catch_up_on_event(&ev, &mut auth_completes, &lane);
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
                            MeshMsg::AuthComplete { id, founder } => auth_completes.note(from, direct, my_id, id, founder),
                            // A waiting joiner lost our AuthComplete: say it again, with the auth log
                            // ahead of it and a Hello after, if we hold the board's full auth log.
                            MeshMsg::AuthCompleteRequest => {
                                if direct && lane.holds_full_auth_log() && auth_complete_answers.due(from, js_sys::Date::now() as u64) {
                                    publish(&mut lane_results, Publish::AuthComplete);
                                }
                            }
                            MeshMsg::ClaimDelegation(d) => {
                                if ask_au.borrow_mut().ingest_gossip_delegation(d) {
                                    dispatch_auth_change(&topic);
                                }
                            }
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
                                let catch_up = CatchUpSource::of(from, direct, bootstrap_id, &auth_completes);
                                let losses = auth_completes.losses;
                                request(LaneTag::Message { from, catch_up, losses }, action, other, direct.then_some(from), Publish::None);
                            }
                        }
                    }
                    Event::NeighborUp(id) => {
                        publish(&mut lane_results, Publish::Neighbor(my_id));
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
            let mut wake = recovery_tx;
            StorageListener::add(move |ev: web_sys::StorageEvent| {
                let Some(key) = ev.key() else { return };
                if key != trust_store_key(&topic) && key != epoch_store_key(&topic) { return; }
                let _ = wake.try_send(RetryReason::SiblingTrust);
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
pub(super) fn neighbor_up_catchup(
    au: &Auth,
    sy: &riftpipe_core::sync::Syncer,
    my_id: [u8; 32],
    blocked: impl Fn(&str) -> bool,
    auth_complete: bool,
) -> Vec<(Scope, Option<String>, MeshMsg)> {
    let ours = riftpipe_core::sync::PROTOCOL_VERSION;
    let mut out = vec![(Scope::Swarm, None, MeshMsg::Version { id: my_id, proto: ours })];
    out.extend(auth_catchup(au, my_id, auth_complete).into_iter().map(|(scope, m)| (scope, None, m)));
    out.extend(au.read_request().map(|r| (Scope::Swarm, None, r)));
    out.extend(sy.hello().without_blocked_paths(&blocked).and_then(|hello| au.sign(hello)).map(|h| (Scope::Swarm, None, h)));
    for msg in sy.full_state().into_iter().filter_map(|m| m.without_blocked_paths(&blocked)) {
        let key = coalesce_key(&msg);
        out.extend(au.sign(msg).map(|m| (Scope::Neighbors, key, m)));
    }
    out
}

/// Our auth state for a neighbor: every trust entry, epoch announce and our outstanding ask
/// (swarm-wide on a claimed board, else to neighbors); then, when this session holds the board's
/// full auth log (`auth_complete`, see `MeshText::holds_full_auth_log`), `MeshMsg::AuthComplete`
/// naming us and our founder, swarm-wide like the Hello that follows it.
pub(super) fn auth_catchup(au: &Auth, my_id: [u8; 32], auth_complete: bool) -> Vec<(Scope, MeshMsg)> {
    let auth_scope = if au.locked() { Scope::Swarm } else { Scope::Neighbors };
    let mut out: Vec<(Scope, MeshMsg)> = au.catchup().into_iter().map(|m| (auth_scope, m)).collect();
    // A board known to be claimed whose genesis we lack (`claimed_hint`) would read as unclaimed.
    if auth_complete && (au.trust().founder().is_some() || !au.locked()) {
        out.push((Scope::Swarm, MeshMsg::AuthComplete { id: my_id, founder: au.trust().founder() }));
    }
    out
}

