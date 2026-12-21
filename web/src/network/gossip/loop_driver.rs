//! Gossip session event loop, outbound queue drain, recovery timer, lane worker, and catch-up helpers.

use super::auth::Auth;
use super::node::Mesh;
use super::session::GossipTreeSync;
use super::store::{
    epoch_store_key, hex32, load_peer_book, persist_peer_book, trust_store_key, LateLease,
    TrustAction,
};
use super::text_recovery::{DirectHello, LaneRequest, MeshText, Publish, ResyncSignal, RetryReason};
use crate::sync::recovery::SessionRebirths;
use futures_util::{FutureExt, StreamExt};
use iroh::EndpointId;
use iroh_gossip::{Event, GossipReceiver, GossipSender};
use riftpipe_core::network::reconnect::LinkState;
use riftpipe_core::sync::antientropy::{AntiEntropy, AE_TICK_MS};
use riftpipe_core::sync::outqueue::{OutQueue, Scope};
use riftpipe_core::sync::pacer::PACE_TICK_MS;
use riftpipe_core::sync::session::{self as core_session, MeshEffect, MeshInput, MeshSession, MeshSessionConfig};
pub(super) use riftpipe_core::sync::session::{AuthCompletes, CatchUpSource};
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
    pub(super) fn push_bulk(&self, scope: Scope, key: Option<String>, m: &MeshMsg) {
        self.q.borrow_mut().push_bulk(scope, key, m);
        let _ = self.wake.unbounded_send(());
    }
    pub(super) fn queued_bytes(&self) -> usize {
        self.q.borrow().queued_bytes()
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

/// The claim wait's side of a gossip event, for a link-joined session: `NeighborDown` forgets that
/// neighbor's `AuthComplete`; `Lagged` lost messages ([`lost_messages`]).
#[cfg(test)]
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

/// Notify the page that auth, membership, or pending-request state reported by
/// `authState()`, `boardMembers()`, or `pendingRequests()` changed (the
/// `riftpipe:auth` counterpart to `riftpipe:invite`). Must only be called with
/// no `GOSSIP` or `Auth` `RefCell` borrows held so listeners can read auth state
/// synchronously.
pub(super) fn notify_auth_change() {
    if let Some(w) = web_sys::window() {
        if let Ok(ev) = web_sys::Event::new("riftpipe:auth") {
            let _ = w.dispatch_event(&ev);
        }
    }
}

pub(super) fn dispatch_auth_change(topic: &[u8; 32]) {
    dispatch_mesh_event("riftpipe:auth-change", &hex32(topic));
    notify_auth_change();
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
        Self::with_options(mesh, syncer, on_merged, auth, rebirths, None, None, false, false)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_options(
        mesh: Mesh,
        syncer: riftpipe_core::sync::Syncer,
        on_merged: crate::sync::tree_sync::OnChange,
        auth: Auth,
        rebirths: SessionRebirths,
        board_secret: Option<riftpipe_core::security::crypto::BoardSecret>,
        server_hint: Option<riftpipe_core::security::ticket::ServerHint>,
        fresh_invite: bool,
        is_host: bool,
    ) -> GossipTreeSync {
        use std::cell::RefCell;
        use std::rc::Rc;
        let my_id = *mesh.my_id().as_bytes();
        let (sender, mut receiver, bootstrap, cipher, node, rendezvous) = mesh.into_parts();
        let (stop_tx, stop_rx) = futures_channel::oneshot::channel::<()>();
        let syncer = Rc::new(RefCell::new(syncer));
        let topic = auth.topic();
        let auth = Rc::new(RefCell::new(auth));
        let session = Rc::new(());
        mark_claimed_if_due(&auth, topic);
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

        // Shared sans-I/O gossip session state machine (owns PeerBook, Rejoin,
        // AntiEntropy, MeshAssembler, VersionMonitor, AuthCompletes, neighbors,
        // routing table, and link status).
        let mesh_session = Rc::new(RefCell::new(MeshSession::new(
            MeshSessionConfig {
                my_id,
                bootstrap: bootstrap.map(|b| *b.as_bytes()),
                seed: (js_sys::Math::random() * 9_007_199_254_740_992.0) as u64,
                now_ms: js_sys::Date::now() as u64,
                online: navigator_online(),
                rejoin_max_ms: None,
            },
            load_peer_book(&topic),
        )));

        let held = Rc::new(std::cell::Cell::new(false));
        let (late_lease, acquire) = LateLease::start(topic, held.clone());
        let (resync_tx, mut resync_rx) = futures_channel::mpsc::unbounded::<()>();
        let (wake_trigger_tx, mut wake_trigger_rx) =
            futures_channel::mpsc::unbounded::<super::session::WakeTrigger>();
        let last_server_sync_ms = Rc::new(std::cell::Cell::new(None::<u64>));
        let wake_node = node.clone();
        let wake_last_sync = last_server_sync_ms.clone();
        let server_hint = Rc::new(RefCell::new(server_hint));
        let wake_server_hint = server_hint.clone();
        let text = Rc::new(MeshText::new(
            topic,
            syncer.clone(),
            auth.clone(),
            mesh_session.clone(),
            Rc::downgrade(&session),
            held,
            out.clone(),
            on_merged,
            rebirths,
            bootstrap.is_some(),
            my_id,
        ));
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

        let (sy, ms, snd, cph, ot, lane, ask_au) = (
            syncer.clone(),
            mesh_session.clone(),
            sender.clone(),
            cipher.clone(),
            out.clone(),
            text.clone(),
            auth.clone(),
        );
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
            let snapshot = |receiver: &GossipReceiver| -> Vec<[u8; 32]> {
                receiver.neighbors().map(|n| *n.as_bytes()).collect()
            };
            // Always announce a new session's initial status so the app pill updates
            // even if it equals the previous board's state.
            let (init_state, init_peers) = ms.borrow().status();
            dispatch_mesh_event("riftpipe:mesh-status", &status_json(init_state, init_peers));

            let mut ticks = gloo_timers::future::IntervalStream::new(1_000).fuse();
            let mut ae_ticks = gloo_timers::future::IntervalStream::new(AE_TICK_MS as u32).fuse();
            let mut pace_ticks = gloo_timers::future::IntervalStream::new(PACE_TICK_MS as u32).fuse();
            let mut version_ticks = gloo_timers::future::IntervalStream::new(5_000).fuse();
            enum BrowserWakeResult {
                UpToDate { updated_ms: u64 },
                PendingNoChange,
                Woke {
                    reason: crate::wake::WakeReason,
                    force_pending: bool,
                    outcome: Result<crate::wake::WakeOutcome, crate::wake::WakeError>,
                },
            }
            let (wake_done_tx, mut wake_done_rx) =
                futures_channel::mpsc::unbounded::<BrowserWakeResult>();
            let mut wake_backoff = crate::wake::WakeBackoff::new();
            let mut wake_in_flight = false;
            let mut edit_wake_due_ms: Option<u64> = None;
            let mut missing_peer_due_ms: Option<u64> = None;
            let mut invite_wake_pending = fresh_invite && wake_server_hint.borrow().is_some();
            let mut request_access_wake_pending = false;
            const EDIT_WAKE_DELAY_MS: u64 = 10_000;
            const MISSING_PEER_WAKE_DELAY_MS: u64 = 5_000;
            enum Wake {
                Stop,
                Tick,
                Ae,
                Pace,
                ManualResync(Option<()>),
                Version,
                Released,
                Processed(Option<(LaneTag, Result<Vec<DirectHello>, ()>)>),
                Net(Option<bool>),
                ServerTrigger(Option<super::session::WakeTrigger>),
                ServerDone(Option<BrowserWakeResult>),
                Ev(Option<Result<Event, iroh_gossip::Error>>),
            }
            let mut stop = stop_rx.fuse();
            loop {
                let wake = futures_util::select! {
                    _ = stop => Wake::Stop,
                    _ = ticks.next() => Wake::Tick,
                    _ = ae_ticks.next() => Wake::Ae,
                    _ = pace_ticks.next() => Wake::Pace,
                    r = resync_rx.next() => Wake::ManualResync(r),
                    _ = version_ticks.next() => Wake::Version,
                    _ = released_rx.next() => Wake::Released,
                    p = processed_rx.next() => Wake::Processed(p),
                    n = net_rx.next() => Wake::Net(n),
                    t = wake_trigger_rx.next() => Wake::ServerTrigger(t),
                    d = wake_done_rx.next() => Wake::ServerDone(d),
                    ev = receiver.next().fuse() => Wake::Ev(ev),
                };
                let ev = match wake {
                    Wake::Stop => break,
                    Wake::Released => {
                        let _ = ms.borrow_mut().handle(MeshInput::LossObserved {
                            now_ms: js_sys::Date::now() as u64,
                            inbound_lost: false,
                        });
                        continue;
                    }
                    Wake::Processed(None) => break,
                    Wake::Processed(Some((tag, result))) => {
                        let now = js_sys::Date::now() as u64;
                        {
                            let mut session = ms.borrow_mut();
                            let (ae, auth_completes) = session.ae_and_auth_completes_mut();
                            lane_results.settle(&lane, ae, auth_completes, now, tag, result);
                        }
                        let signals = lane.take_resync_signals();
                        if !signals.is_empty() {
                            let local_digest = sy.borrow().sync_digest();
                            let mut effects = Vec::new();
                            for sig in signals {
                                match sig {
                                    ResyncSignal::Digest { from, digest } => {
                                        effects.extend(ms.borrow_mut().handle(MeshInput::PeerStateDigest {
                                            from,
                                            remote_digest: digest,
                                            local_digest,
                                            now_ms: now,
                                        }));
                                    }
                                    ResyncSignal::Request { from } => {
                                        effects.extend(ms.borrow_mut().handle(MeshInput::PeerResyncRequest {
                                            from,
                                            now_ms: now,
                                        }));
                                    }
                                }
                            }
                            for eff in effects {
                                match eff {
                                    MeshEffect::PublishHello { scope } => {
                                        publish(&mut lane_results, Publish::Hello(scope));
                                    }
                                    MeshEffect::SendResyncRequest => {
                                        if ask_au.borrow().view_only() {
                                            publish(&mut lane_results, Publish::Hello(Scope::Swarm));
                                        } else {
                                            publish(&mut lane_results, Publish::ResyncRequest);
                                        }
                                    }
                                    MeshEffect::TriggerPacedFullResend
                                        if !lane.catch_up_held() && !ask_au.borrow().view_only() =>
                                    {
                                        publish(&mut lane_results, Publish::FullResend);
                                    }
                                    _ => {}
                                }
                            }
                        }
                        continue;
                    }
                    Wake::Pace => {
                        if ms.borrow().has_pending_bulk() {
                            let effects = ms.borrow_mut().handle(MeshInput::PaceTick {
                                out_queued_bytes: out.queued_bytes(),
                            });
                            for eff in effects {
                                if let MeshEffect::SendBulk { items } = eff {
                                    for (scope, key, msg) in items {
                                        if let Some(mm) = ask_au.borrow().sign(msg) {
                                            out.push_bulk(scope, key, &mm);
                                        }
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    Wake::ManualResync(Some(())) => {
                        let effects = ms.borrow_mut().handle(MeshInput::ManualResync {
                            now_ms: js_sys::Date::now() as u64,
                        });
                        for eff in effects {
                            match eff {
                                MeshEffect::PublishHello { scope } => {
                                    publish(&mut lane_results, Publish::Hello(scope));
                                }
                                MeshEffect::SendResyncRequest if !ask_au.borrow().view_only() => {
                                    publish(&mut lane_results, Publish::ResyncRequest);
                                }
                                MeshEffect::TriggerPacedFullResend
                                    if !lane.catch_up_held() && !ask_au.borrow().view_only() =>
                                {
                                    publish(&mut lane_results, Publish::FullResend);
                                }
                                _ => {}
                            }
                        }
                        continue;
                    }
                    Wake::ManualResync(None) => continue,
                    Wake::Version => {
                        let effects = ms.borrow_mut().handle(MeshInput::VersionTick {
                            now_ms: js_sys::Date::now() as u64,
                        });
                        for eff in effects {
                            if let MeshEffect::ProtocolMismatch(p) = eff {
                                report_mismatch(&p);
                            }
                        }
                        continue;
                    }
                    Wake::ServerTrigger(Some(trig)) => {
                        let now = js_sys::Date::now() as u64;
                        match trig {
                            super::session::WakeTrigger::Edit => {
                                edit_wake_due_ms = Some(now.saturating_add(EDIT_WAKE_DELAY_MS));
                            }
                            super::session::WakeTrigger::RequestAccess => {
                                request_access_wake_pending = true;
                            }
                        }
                        continue;
                    }
                    Wake::ServerTrigger(None) => continue,
                    Wake::ServerDone(Some(res)) => {
                        wake_in_flight = false;
                        let now = js_sys::Date::now() as u64;
                        let mut rearm = |reason: crate::wake::WakeReason, force_pending: bool| {
                            if force_pending {
                                request_access_wake_pending = true;
                                return;
                            }
                            match reason {
                                crate::wake::WakeReason::Invite => {
                                    invite_wake_pending = true;
                                }
                                crate::wake::WakeReason::Edit => {
                                    edit_wake_due_ms =
                                        Some(edit_wake_due_ms.map_or(now, |t| t.min(now)));
                                }
                                crate::wake::WakeReason::Catchup => {
                                    missing_peer_due_ms =
                                        Some(missing_peer_due_ms.map_or(now, |t| t.min(now)));
                                }
                            }
                        };
                        match res {
                            BrowserWakeResult::UpToDate { updated_ms } => {
                                wake_last_sync.set(Some(updated_ms));
                                wake_backoff.record_success(now);
                            }
                            BrowserWakeResult::PendingNoChange => {
                                wake_backoff.record_success(now);
                            }
                            BrowserWakeResult::Woke {
                                reason,
                                force_pending,
                                outcome: Ok(crate::wake::WakeOutcome::Timeout { saved: false, .. }),
                            } => {
                                wake_backoff.record_backoff(now, None);
                                rearm(reason, force_pending);
                            }
                            BrowserWakeResult::Woke { outcome: Ok(outcome), .. } => {
                                wake_backoff.record_success(now);
                                if matches!(
                                    outcome,
                                    crate::wake::WakeOutcome::Settled { .. }
                                        | crate::wake::WakeOutcome::NoPeer { saved: true }
                                        | crate::wake::WakeOutcome::Timeout { saved: true, .. }
                                ) {
                                    wake_last_sync.set(Some(now));
                                }
                            }
                            BrowserWakeResult::Woke {
                                reason,
                                force_pending,
                                outcome: Err(crate::wake::WakeError::RateLimited { retry_after_secs }),
                            }
                            | BrowserWakeResult::Woke {
                                reason,
                                force_pending,
                                outcome: Err(crate::wake::WakeError::ServerError { retry_after_secs, .. }),
                            } => {
                                wake_backoff.record_backoff(now, retry_after_secs);
                                rearm(reason, force_pending);
                            }
                            BrowserWakeResult::Woke {
                                reason,
                                force_pending,
                                outcome: Err(crate::wake::WakeError::Unauthorized),
                            } => {
                                wake_backoff.record_backoff(now, Some(300));
                                rearm(reason, force_pending);
                            }
                            BrowserWakeResult::Woke {
                                reason,
                                force_pending,
                                outcome: Err(_),
                            } => {
                                wake_backoff.record_backoff(now, None);
                                rearm(reason, force_pending);
                            }
                        }
                        continue;
                    }
                    Wake::ServerDone(None) => continue,
                    Wake::Tick => {
                        let now = js_sys::Date::now() as u64;
                        let ask = ask_au.borrow_mut().ask_due(now);
                        if let Some(ask) = ask {
                            out.swarm(&ask);
                        }
                        let mut effects = ms.borrow_mut().handle(MeshInput::AuthCompleteRequestTick {
                            now_ms: now,
                            claim_waits_for_catch_up: lane.claim_waits_for_catch_up(),
                        });
                        effects.extend(ms.borrow_mut().handle(MeshInput::RejoinTick {
                            now_ms: now,
                            unix_now_secs: 0,
                            peer_max_age_secs: None,
                        }));
                        for eff in effects {
                            match eff {
                                MeshEffect::Send { scope, key, msg } => out.push(scope, key, &msg),
                                MeshEffect::Rejoin { targets, .. } => {
                                    if let Some(r) = &rendezvous {
                                        r.want_peers();
                                    }
                                    let targets: Vec<EndpointId> = targets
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
                                _ => {}
                            }
                        }
                        // On-demand board server wake check (head-check first + backoff).
                        if let Some(secret) = board_secret {
                            let allow_dev = crate::wake::allow_dev_urls();
                            let active = {
                                let a = ask_au.borrow();
                                crate::wake::resolve_active_server(
                                    a.locked(),
                                    a.trust(),
                                    wake_server_hint.borrow().as_ref(),
                                    allow_dev,
                                )
                            };
                            if let Some(active) = active {
                                let (server_connected, no_neighbors) = {
                                    let ms_ref = ms.borrow();
                                    let nbrs = ms_ref.neighbors();
                                    (nbrs.iter().any(|n| *n == active.endpoint_id), nbrs.is_empty())
                                };
                                if server_connected {
                                    missing_peer_due_ms = None;
                                    invite_wake_pending = false;
                                    request_access_wake_pending = false;
                                } else if no_neighbors && missing_peer_due_ms.is_none() {
                                    missing_peer_due_ms = Some(now.saturating_add(MISSING_PEER_WAKE_DELAY_MS));
                                }
                                let due_reason = if request_access_wake_pending {
                                    Some((crate::wake::WakeReason::Invite, true))
                                } else if invite_wake_pending {
                                    Some((crate::wake::WakeReason::Invite, false))
                                } else if edit_wake_due_ms.is_some_and(|t| now >= t) {
                                    Some((crate::wake::WakeReason::Edit, false))
                                } else if missing_peer_due_ms.is_some_and(|t| now >= t) {
                                    Some((crate::wake::WakeReason::Catchup, false))
                                } else {
                                    None
                                };
                                if let Some((reason, force_pending)) = due_reason {
                                    if !wake_in_flight && !server_connected && navigator_online() && wake_backoff.can_wake(now) {
                                        request_access_wake_pending = false;
                                        invite_wake_pending = false;
                                        edit_wake_due_ms = None;
                                        missing_peer_due_ms = None;
                                        wake_in_flight = true;
                                        let (snapshot, device_key, use_device_auth) = {
                                            let a = ask_au.borrow();
                                            let s = sy.borrow();
                                            let input = s.head_state_input();
                                            let snap = crate::wake::HeadCheckSnapshot::capture(
                                                secret,
                                                a.mode(),
                                                a.trust(),
                                                Some(a.epochs()),
                                                &input,
                                                a.is_pending_member(),
                                            );
                                            let dk = riftpipe_core::security::identity::DeviceKey::from_seed(&a.identity().seed());
                                            let use_dev = riftpipe_core::network::wake::should_use_device_wake_auth(
                                                &active,
                                                a.trust(),
                                                &a.my_id(),
                                            );
                                            (snap, dk, use_dev)
                                        };
                                        let peer_addr = wake_node.addr();
                                        let done_tx = wake_done_tx.clone();
                                        wasm_bindgen_futures::spawn_local(async move {
                                            let head = crate::wake::check_head_snapshot(&active, &snapshot, allow_dev).await;
                                            let result = match head {
                                                crate::wake::HeadCheck::UpToDate { updated_ms } => {
                                                    BrowserWakeResult::UpToDate { updated_ms }
                                                }
                                                crate::wake::HeadCheck::PendingNoChange if !force_pending => {
                                                    BrowserWakeResult::PendingNoChange
                                                }
                                                _ => {
                                                    let dk_opt = if use_device_auth { Some(&device_key) } else { None };
                                                    BrowserWakeResult::Woke {
                                                        reason,
                                                        force_pending,
                                                        outcome: crate::wake::send_wake(
                                                            &active,
                                                            &secret,
                                                            dk_opt,
                                                            &peer_addr,
                                                            reason,
                                                            allow_dev,
                                                        )
                                                        .await,
                                                    }
                                                }
                                            };
                                            let _ = done_tx.unbounded_send(result);
                                        });
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    Wake::Ae => {
                        let now = js_sys::Date::now() as u64;
                        let shed = out.q.borrow().shed();
                        let nbrs = snapshot(&receiver);
                        let gen = sy.borrow().generation();
                        let effects = ms.borrow_mut().handle(MeshInput::AeTick {
                            now_ms: now,
                            generation: gen,
                            neighbors: nbrs,
                            external_shed: Some(shed),
                        });
                        for eff in effects {
                            match eff {
                                MeshEffect::LogAssemblerEvicted { count } => {
                                    web_sys::console::info_1(
                                        &format!(
                                            "[mesh] dropped {count} partial message(s) — anti-entropy will repair"
                                        )
                                        .into(),
                                    );
                                }
                                MeshEffect::LogOutboundShed { count } => {
                                    web_sys::console::info_1(
                                        &format!(
                                            "[mesh] outbound queue over budget — shed {count} message(s); anti-entropy will repair"
                                        )
                                        .into(),
                                    );
                                }
                                MeshEffect::PublishHello { scope } => {
                                    publish(&mut lane_results, Publish::Hello(scope));
                                }
                                MeshEffect::SendStateDigest
                                    if !lane.catch_up_held() && !ask_au.borrow().view_only() =>
                                {
                                    publish(&mut lane_results, Publish::StateDigest);
                                }
                                MeshEffect::SendResyncRequest => {
                                    if ask_au.borrow().view_only() {
                                        publish(&mut lane_results, Publish::Hello(Scope::Swarm));
                                    } else {
                                        publish(&mut lane_results, Publish::ResyncRequest);
                                    }
                                }
                                MeshEffect::TriggerPacedFullResend
                                    if !lane.catch_up_held() && !ask_au.borrow().view_only() =>
                                {
                                    publish(&mut lane_results, Publish::FullResend);
                                }
                                _ => {}
                            }
                        }
                        continue;
                    }
                    Wake::Net(Some(on)) => {
                        let effects = ms.borrow_mut().handle(MeshInput::OnlineChanged {
                            online: on,
                            now_ms: js_sys::Date::now() as u64,
                        });
                        for eff in effects {
                            if let MeshEffect::LinkStatusChanged { state, peers } = eff {
                                dispatch_mesh_event("riftpipe:mesh-status", &status_json(state, peers));
                            }
                        }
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
                        let Some(plain) = cph.open(&m.content) else { continue };
                        let effects = ms.borrow_mut().handle(MeshInput::Frame {
                            from,
                            direct,
                            plain,
                            now_ms: js_sys::Date::now() as u64,
                            unix_now_secs: 0,
                            can_answer_auth_complete: lane.holds_full_auth_log(),
                        });
                        for eff in effects {
                            match eff {
                                MeshEffect::ProtocolMismatch(p) => report_mismatch(&p),
                                MeshEffect::PersistPeerBook => persist_peer_book(ms.borrow().book()),
                                MeshEffect::AnswerAuthComplete { .. } => {
                                    publish(&mut lane_results, Publish::AuthComplete);
                                }
                                MeshEffect::ClaimDelegation(d) => {
                                    let accepted = ask_au.borrow_mut().ingest_gossip_delegation(d);
                                    if accepted {
                                        dispatch_auth_change(&topic);
                                    }
                                }
                                MeshEffect::DeliverMessage { from, direct, catch_up, losses, msg } => {
                                    let (action, other) = match msg {
                                        MeshMsg::Trust(e) => (TrustAction::Receive(e), None),
                                        other => (TrustAction::Refresh, Some(other)),
                                    };
                                    request(
                                        LaneTag::Message { from, catch_up, losses },
                                        action,
                                        other,
                                        direct.then_some(from),
                                        Publish::None,
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                    Event::NeighborUp(id) => {
                        let list = snapshot(&receiver);
                        let effects = ms.borrow_mut().handle(MeshInput::NeighborUp {
                            peer: *id.as_bytes(),
                            neighbors: list,
                            now_ms: js_sys::Date::now() as u64,
                            unix_now_secs: 0,
                        });
                        for eff in effects {
                            match eff {
                                MeshEffect::PublishNeighborCatchup { .. } => {
                                    publish(&mut lane_results, Publish::Neighbor(my_id));
                                }
                                MeshEffect::Send { scope, key, msg } => out.push(scope, key, &msg),
                                MeshEffect::PersistPeerBook => persist_peer_book(ms.borrow().book()),
                                MeshEffect::LinkStatusChanged { state, peers } => {
                                    dispatch_mesh_event("riftpipe:mesh-status", &status_json(state, peers));
                                }
                                _ => {}
                            }
                        }
                    }
                    Event::NeighborDown(id) => {
                        let list = snapshot(&receiver);
                        let effects = ms.borrow_mut().handle(MeshInput::NeighborDown {
                            peer: *id.as_bytes(),
                            neighbors: list,
                            now_ms: js_sys::Date::now() as u64,
                            unix_now_secs: 0,
                        });
                        for eff in effects {
                            match eff {
                                MeshEffect::Send { scope, key, msg } => out.push(scope, key, &msg),
                                MeshEffect::PersistPeerBook => persist_peer_book(ms.borrow().book()),
                                MeshEffect::LinkStatusChanged { state, peers } => {
                                    dispatch_mesh_event("riftpipe:mesh-status", &status_json(state, peers));
                                }
                                _ => {}
                            }
                        }
                    }
                    Event::Lagged => {
                        let effects = ms.borrow_mut().handle(MeshInput::Lagged {
                            now_ms: js_sys::Date::now() as u64,
                        });
                        for eff in effects {
                            match eff {
                                MeshEffect::InboundLost => lane.forget_catch_up_hello(),
                                MeshEffect::LogLagged => {
                                    web_sys::console::warn_1(
                                        &"[mesh] receiver lagged — gossip dropped messages; anti-entropy will repair".into(),
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                    // `Event` is non_exhaustive; a future variant carries nothing we act on.
                    _ => {}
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
            mesh: mesh_session,
            auth,
            session,
            _late_lease: late_lease,
            text,
            _recovery_wake: recovery_wake,
            _storage: storage,
            _node: node,
            _stop: stop_tx,
            resync_tx,
            board_secret,
            server_hint,
            last_server_sync_ms,
            wake_trigger_tx,
            is_host,
            _online,
            _offline,
        }
    }
}

/// What we send when a neighbor comes up, in send order (delegates to
/// [`core_session::neighbor_up_catchup`]).
pub(super) fn neighbor_up_catchup(
    au: &Auth,
    sy: &riftpipe_core::sync::Syncer,
    my_id: [u8; 32],
    blocked: impl Fn(&str) -> bool,
    auth_complete: bool,
) -> Vec<(Scope, Option<String>, MeshMsg)> {
    core_session::neighbor_up_catchup(au.session(), sy, my_id, true, auth_complete, false, false, blocked)
}

/// Our auth state for a neighbor (delegates to [`core_session::auth_catchup`]).
pub(super) fn auth_catchup(au: &Auth, my_id: [u8; 32], auth_complete: bool) -> Vec<(Scope, MeshMsg)> {
    core_session::auth_catchup(au.session(), my_id, true, auth_complete, false)
        .into_iter()
        .map(|(scope, _, m)| (scope, m))
        .collect()
}

