//! Inbound apply, catch-up confirmation, batch processing, and recovery retry for [`MeshText`].

use super::*;
use crate::network::gossip::auth::Accepted;
use crate::network::gossip::loop_driver::{
    auth_catchup, dispatch_mesh_event, mark_claimed_if_due, neighbor_up_catchup, notify_auth_change,
};
use crate::network::gossip::store::{hex32, update_trust_locked, TrustAction};
use crate::storage::opfs;
use crate::sync::recovery::{with_recovery_lock, RecoveryLock, TextInput};
use crate::perf;
use riftpipe_core::sync::outqueue::Scope;
use riftpipe_core::sync::{HelloCmp, MeshMsg, SyncMsg};
use std::rc::Rc;
use wasm_bindgen::JsValue;

#[derive(Default)]
struct ProcessOutcome {
    notify: Vec<Delivery>,
    auth_changed: bool,
}

impl MeshText {
    pub(super) async fn apply_locked(
        &self,
        lock: &RecoveryLock,
        acc: Accepted,
        direct: Option<[u8; 32]>,
        notify: &mut Vec<Delivery>,
    ) -> Result<Vec<DirectHello>, JsValue> {
        if self.session.strong_count() == 0 {
            return Ok(Vec::new());
        }
        self.out.swarm_all(acc.send);
        let mut comparisons = Vec::new();
        let defer = self.au.borrow().view_only();
        self.sy.borrow_mut().set_defer_conflicts(defer);
        for msg in acc.apply {
            // A wrong channel or noncanonical alias may not mutate a text
            // path through the ordinary file/record queue.
            if is_disallowed_text_channel(&msg, opfs::addresses_text) {
                continue;
            }
            if let Some(path) = mutation_path(&msg).map(str::to_owned) {
                if let Err(e) = self
                    .path_locked(
                        lock,
                        &path,
                        TextInput::Admitted {
                            message: msg,
                            defer_conflicts: defer,
                            resync_cache: Some(self.sy.clone()),
                        },
                        notify,
                    )
                    .await
                {
                    warn(&e);
                }
            } else {
                let paths = self.checked_reply_locked(lock, &msg).await?;
                let inventory = match (direct, &msg) {
                    (Some(_), SyncMsg::Hello { versions, lww_versions }) => {
                        Some(SyncMsg::Hello { versions: versions.clone(), lww_versions: lww_versions.clone() })
                    }
                    (Some(_), SyncMsg::ScopedHello { inbound, versions, lww_versions }) => {
                        Some(SyncMsg::ScopedHello {
                            inbound: inbound.clone(),
                            versions: versions.clone(),
                            lww_versions: lww_versions.clone(),
                        })
                    }
                    _ => None,
                };
                if let SyncMsg::StateDigest { digest } = msg {
                    if !self.catch_up_held() && paths.is_empty() {
                        self.resync_signals.borrow_mut().push(ResyncSignal::Digest {
                            from: direct.unwrap_or([0; 32]),
                            digest,
                        });
                    }
                    continue;
                }
                if matches!(msg, SyncMsg::ResyncRequest) {
                    self.resync_signals.borrow_mut().push(ResyncSignal::Request {
                        from: direct.unwrap_or([0; 32]),
                    });
                    continue;
                }
                let blocked = |p: &str| paths.contains(p);
                let Some(msg) = msg.without_blocked_paths(blocked) else {
                    continue;
                };
                if let Some(inventory) = inventory {
                    let comparison = self.sy.borrow().compare_hello_excluding(&msg, blocked);
                    let inventory_blocked = hello_names_any(&inventory, &paths);
                    comparisons.push(DirectHello::Writer { comparison, inventory, inventory_blocked });
                }
                self.receive(msg, &blocked, notify);
            }
        }
        for msg in acc.read_only {
            let paths = self.checked_reply_locked(lock, &msg).await?;
            if matches!(msg, SyncMsg::StateDigest { .. } | SyncMsg::ResyncRequest) {
                continue;
            }
            let blocked = |p: &str| paths.contains(p);
            let Some(msg) = msg.without_blocked_paths(blocked) else {
                continue;
            };
            let is_hello = matches!(msg, SyncMsg::Hello { .. } | SyncMsg::ScopedHello { .. });
            comparisons.extend(
                self.sy
                    .borrow()
                    .compare_hello_excluding(&msg, blocked)
                    .filter(|_| direct.is_some())
                    .and_then(|c| c.from_reader(defer))
                    .map(DirectHello::Reader),
            );
            let replies = self.sy.borrow_mut().receive_untrusted_read(msg).replies;
            if is_hello {
                let bulk: Vec<SyncMsg> = replies
                    .into_iter()
                    .filter_map(|m| m.without_blocked_paths(&blocked))
                    .collect();
                if !bulk.is_empty() {
                    self.mesh.borrow_mut().enqueue_bulk(Scope::Swarm, bulk);
                }
            } else {
                for reply in replies {
                    self.sign(Scope::Swarm, reply, &blocked);
                }
            }
        }
        for msg in acc.drop_sync {
            if is_disallowed_text_channel(&msg, opfs::addresses_text) {
                continue;
            }
            let applied = self.sy.borrow_mut().receive_drop(msg);
            match applied.change {
                Some(Change::Write { path, bytes }) if is_text_path(&path) => {
                    if let Err(e) = opfs::write_path_in(&self.topic, &path, &bytes).await {
                        warn(&e);
                        continue;
                    }
                    let rec = self.sy.borrow().durable(&path);
                    if let Some(rec) = rec {
                        if let Err(e) = opfs::write_record_checked(&self.topic, &rec).await {
                            warn(&e);
                        }
                    }
                    notify.push(Delivery::Text(Change::Write { path, bytes }));
                }
                Some(change @ (Change::Write { .. } | Change::WalAppend { .. })) => {
                    let record = applied.save.and_then(|path| {
                        (!is_wal_path(&path) && !is_text_path(&path))
                            .then(|| self.sy.borrow().durable(&path).map(|rec| (path, Some(rec))))
                            .flatten()
                    });
                    notify.push(Delivery::Ordinary {
                        change: Some(change),
                        record,
                    });
                }
                _ => {}
            }
        }
        if acc.send_full_state {
            let paths = self.checked_publication_locked(lock).await?;
            let blocked = |p: &str| paths.contains(p);
            let bulk: Vec<SyncMsg> = self
                .sy
                .borrow()
                .full_state()
                .into_iter()
                .filter_map(|m| m.without_blocked_paths(&blocked))
                .collect();
            if !bulk.is_empty() {
                self.mesh.borrow_mut().enqueue_bulk(Scope::Swarm, bulk);
            }
        }
        Ok(comparisons)
    }

    pub(in crate::network::gossip) fn caught_up(&self) -> bool {
        self.caught_up.get()
    }

    /// A claim must wait: this session joined by a link, the board isn't known to be claimed,
    /// and we haven't caught up yet with the link's host or another peer that holds the board's
    /// full auth log (its auth log comes ahead of its Hello; see `CatchUpSource`). A claim made
    /// now would fork this device off a board another device may have claimed.
    pub(in crate::network::gossip) fn claim_waits_for_catch_up(&self) -> bool {
        let a = self.au.borrow();
        if a.locked() {
            return false;
        }
        if a.binding().creator.is_some() && a.can_claim() {
            return false; // creator or verified delegate bypasses catch-up wait
        }
        self.joined && !self.caught_up()
    }

    pub(in crate::network::gossip) fn claim_creator_blocked(&self) -> bool {
        let a = self.au.borrow();
        !a.locked() && a.binding().creator.is_some() && !a.can_claim()
    }

    /// This session holds the board's full auth log: it hosts the board, or it caught up with a
    /// peer that does. Only then does it send `MeshMsg::AuthComplete`, so a joiner catches up
    /// through a chain of such peers back to a host, never through a peer that never reached one.
    pub(in crate::network::gossip) fn holds_full_auth_log(&self) -> bool {
        !self.joined || self.caught_up()
    }

    /// Just caught up: tell the neighbors, which got our neighbor catch-up before we held the full
    /// auth log, that we hold it now — our auth log again, then `MeshMsg::AuthComplete`.
    pub(super) fn announce_auth_complete(&self) {
        for (scope, message) in auth_catchup(&self.au.borrow(), self.my_id, true) {
            self.out.push(scope, None, &message);
        }
    }

    /// Our answer to a neighbor's `MeshMsg::AuthCompleteRequest`: our auth log, `AuthComplete`, then a
    /// Hello, as in our catch-up for a new neighbor. Nothing unless we would send `AuthComplete` (we
    /// hold the board's full auth log, and the genesis if the board is known to be claimed).
    fn answer_auth_complete_request(&self, blocked: &impl Fn(&str) -> bool) {
        let answer = riftpipe_core::sync::session::auth_complete_answer(
            self.au.borrow().session(),
            &self.sy.borrow(),
            self.my_id,
            true,
            self.holds_full_auth_log(),
            false,
            blocked,
        );
        for (scope, key, message) in answer {
            self.out.push(scope, key, &message);
        }
    }

    /// The founder our trust log names (`None`: no genesis applied yet).
    pub(in crate::network::gossip) fn founder(&self) -> Option<[u8; 32]> {
        self.au.borrow().trust().founder()
    }

    pub(in crate::network::gossip) fn catch_up_held(&self) -> bool {
        self.catch_up_held.get()
    }

    pub(in crate::network::gossip) fn forget_catch_up_hello(&self) {
        self.catch_up_hello.take();
    }

    pub(in crate::network::gossip) fn remember_catch_up_hello(self: &Rc<Self>, inventory: SyncMsg, comparison: Option<HelloCmp>) {
        if self.caught_up() || self.session.strong_count() == 0 {
            return;
        }
        let inventory = Rc::new(inventory);
        self.catch_up_hello.replace(Some(inventory.clone()));
        self.set_catch_up_held(comparison.is_none());
        if comparison.is_some_and(|cmp| self.sy.borrow().has_caught_up_to(cmp)) {
            self.confirm_after_pending_writes(inventory);
        }
    }

    pub(in crate::network::gossip) fn set_catch_up_held(&self, held: bool) {
        if self.catch_up_held.replace(held) != held {
            let event = if held { "riftpipe:mesh-catch-up-held" } else { "riftpipe:mesh-catch-up-released" };
            dispatch_mesh_event(event, &hex32(&self.topic));
        }
    }

    fn is_current_catch_up_hello(&self, inventory: &Rc<SyncMsg>) -> bool {
        self.session.strong_count() != 0
            && self.catch_up_hello.borrow().as_ref().is_some_and(|last| Rc::ptr_eq(last, inventory))
    }

    fn confirm_after_pending_writes(self: &Rc<Self>, inventory: Rc<SyncMsg>) {
        let generation = self.sy.borrow().generation();
        let lane = Rc::downgrade(self);
        opfs::after_pending_writes(self.topic, move || {
            wasm_bindgen_futures::spawn_local(async move {
                let Some(lane) = lane.upgrade() else { return };
                let result = lane.clone().confirm_catch_up(inventory.clone(), generation).await;
                if !lane.is_current_catch_up_hello(&inventory) {
                    return;
                }
                match result {
                    CatchUp::Held => lane.set_catch_up_held(true),
                    CatchUp::Recheck => lane.confirm_after_pending_writes(inventory),
                    CatchUp::Pending => lane.set_catch_up_held(false),
                    CatchUp::Confirmed => {
                        lane.set_catch_up_held(false);
                        lane.forget_catch_up_hello();
                        lane.announce_auth_complete();
                        dispatch_mesh_event("riftpipe:mesh-caught-up", &hex32(&lane.topic));
                    }
                }
            });
        });
    }

    pub(super) async fn confirm_catch_up(self: Rc<Self>, inventory: Rc<SyncMsg>, generation: u64) -> CatchUp {
        with_recovery_lock(self.topic, move |lock| async move {
            if !self.is_current_catch_up_hello(&inventory) || self.caught_up() {
                return Ok(CatchUp::Pending);
            }
            // Never confirm from a filtered Hello: while the inventory names a held path, retain it
            // only to compare it again under the publication gate once recovery releases that path.
            if hello_names_any(&inventory, &self.checked_publication_locked(&lock).await?) {
                return Ok(CatchUp::Held);
            }
            if !self.is_current_catch_up_hello(&inventory) {
                return Ok(CatchUp::Pending);
            }
            let sy = self.sy.borrow();
            if sy.generation() != generation {
                return Ok(CatchUp::Recheck);
            }
            if sy.compare_hello(&inventory).is_some_and(|cmp| sy.has_caught_up_to(cmp)) {
                self.caught_up.set(true);
                Ok(CatchUp::Confirmed)
            } else {
                Ok(CatchUp::Pending)
            }
        })
        .await
        .unwrap_or(CatchUp::Held)
    }

    /// One message, trust action or publication under the held lock. `action: None` skips the trust
    /// update: an earlier request in the same lock hold already refreshed trust, and no other tab
    /// can change it until the lock is released.
    async fn process_locked(
        &self,
        lock: &RecoveryLock,
        action: Option<TrustAction>,
        incoming: Option<MeshMsg>,
        direct: Option<[u8; 32]>,
        publish: Publish,
        out: &mut ProcessOutcome,
    ) -> Result<(bool, Vec<DirectHello>), JsValue> {
        let (ok, mut acc) = match action {
            Some(action) => {
                let t = perf::start();
                let binding = self.au.borrow().binding();
                let updated =
                    update_trust_locked(lock, binding, &self.au, &self.sy, action, &self.session)
                        .await?;
                perf::measure("mesh:trust", t);
                updated
            }
            None => (false, Accepted::default()),
        };
        if self.session.strong_count() == 0 {
            return Ok((false, Vec::new()));
        }
        if let Some(incoming) = incoming {
            acc.merge(self.au.borrow_mut().accept(incoming));
        }
        out.auth_changed |= acc.auth_changed;
        let t = perf::start();
        let applied = self.apply_locked(lock, acc, direct, &mut out.notify).await;
        perf::measure("mesh:apply", t);
        let comparisons = match applied {
            Ok(cmp) => cmp,
            Err(e) if ok => {
                warn(&e);
                Vec::new()
            }
            Err(e) => return Err(e),
        };
        if publish != Publish::None {
            let paths = self.checked_publication_locked(lock).await?;
            let blocked = |p: &str| paths.contains(p);
            match publish {
                Publish::Neighbor(id) => {
                    for (scope, key, message) in
                        neighbor_up_catchup(&self.au.borrow(), &self.sy.borrow(), id, blocked, self.holds_full_auth_log())
                    {
                        self.out.push(scope, key, &message);
                    }
                }
                Publish::Hello(scope) => self.sign(scope, self.sy.borrow().hello(), &blocked),
                Publish::AuthComplete => self.answer_auth_complete_request(&blocked),
                Publish::StateDigest => {
                    if !self.catch_up_held() && !self.au.borrow().view_only() && paths.is_empty() {
                        let digest = self.sy.borrow().sync_digest();
                        self.sign(Scope::Neighbors, SyncMsg::StateDigest { digest }, &blocked);
                    }
                }
                Publish::ResyncRequest => {
                    if self.au.borrow().view_only() {
                        self.sign(Scope::Swarm, self.sy.borrow().hello(), &blocked);
                    } else {
                        self.sign(Scope::Swarm, SyncMsg::ResyncRequest, &blocked);
                    }
                }
                Publish::FullResend => {
                    if !self.catch_up_held() && !self.au.borrow().view_only() && paths.is_empty() {
                        let bulk: Vec<SyncMsg> = self
                            .sy
                            .borrow()
                            .full_state()
                            .into_iter()
                            .filter_map(|m| m.without_blocked_paths(&blocked))
                            .collect();
                        if !bulk.is_empty() {
                            self.mesh.borrow_mut().enqueue_full_resend(Scope::Swarm, bulk);
                        }
                    }
                }
                Publish::None => unreachable!(),
            }
        }
        Ok((ok, comparisons))
    }

    /// After a lock hold that processed requests: claim, deliver, and tell sibling tabs.
    fn after_processed(&self, notify: Vec<Delivery>, changed: bool, auth_changed: bool) {
        mark_claimed_if_due(&self.au, self.topic);
        self.notify(notify);
        if auth_changed && self.session.strong_count() > 0 {
            notify_auth_change();
        }
        if changed {
            recovery::wake_siblings(self.topic);
        }
    }

    pub(in crate::network::gossip) async fn process(
        self: Rc<Self>,
        action: TrustAction,
        incoming: Option<MeshMsg>,
        direct: Option<[u8; 32]>,
        publish: Publish,
    ) -> Result<(bool, Vec<DirectHello>), JsValue> {
        let called = perf::start();
        let this = self.clone();
        let (processed, out, changed) = with_recovery_lock(self.topic, move |lock| async move {
            perf::measure("mesh:lock-wait", called);
            let mut out = ProcessOutcome::default();
            let prev = this.sy.borrow().generation();
            let processed = this
                .process_locked(&lock, Some(action), incoming, direct, publish, &mut out)
                .await?;
            let changed = this.sy.borrow().generation() != prev;
            Ok((processed, out, changed))
        })
        .await?;
        perf::measure("mesh:process", called);
        self.after_processed(out.notify, changed, out.auth_changed);
        Ok(processed)
    }

    /// The receive loop's requests in order, in one lock hold with one trust refresh, until the
    /// hold has lasted [`riftpipe_core::sync::recovery::LANE_HOLD_BUDGET_MS`] or an app read in this tab is waiting for the lock
    /// (at least one request runs). Each result is the Hello
    /// comparisons its message produced, or `Err` where it was dropped; the requests not reached
    /// come back unprocessed, in order.
    pub(in crate::network::gossip) async fn process_batch(
        self: Rc<Self>,
        requests: Vec<LaneRequest>,
    ) -> (Vec<Result<Vec<DirectHello>, ()>>, Vec<LaneRequest>) {
        let called = perf::start();
        let count = requests.len();
        let this = self.clone();
        let result = with_recovery_lock(self.topic, move |lock| async move {
            perf::measure("mesh:lock-wait", called);
            let held = js_sys::Date::now() as u64;
            let mut out = ProcessOutcome::default();
            let prev = this.sy.borrow().generation();
            let mut results = Vec::with_capacity(requests.len());
            let mut refreshed = false;
            let mut requests = requests.into_iter();
            for request in requests.by_ref() {
                let action = match request.action {
                    TrustAction::Refresh if refreshed => None,
                    action => Some(action),
                };
                let processed = this
                    .process_locked(
                        &lock,
                        action,
                        request.incoming,
                        request.direct,
                        request.publish,
                        &mut out,
                    )
                    .await;
                refreshed |= processed.is_ok();
                results.push(processed.map(|(_, comparisons)| comparisons).map_err(|e| warn(&e)));
                if lane_hold_exceeded(held, js_sys::Date::now() as u64)
                    || recovery::app_read_waiting(&this.topic)
                {
                    break;
                }
            }
            let changed = this.sy.borrow().generation() != prev;
            Ok((results, requests.collect::<Vec<_>>(), out, changed))
        })
        .await;
        perf::measure("mesh:process-batch", called);
        match result {
            Ok((results, rest, out, changed)) => {
                self.after_processed(out.notify, changed, out.auth_changed);
                (results, rest)
            }
            Err(e) => {
                warn(&e);
                ((0..count).map(|_| Err(())).collect(), Vec::new())
            }
        }
    }

    pub(in crate::network::gossip) async fn retry(self: Rc<Self>, reason: RetryReason) -> bool {
        let t = perf::start();
        let changed = self.clone().retry_untimed(reason).await;
        perf::measure("mesh:retry", t);
        perf::measure(reason.metric_name(), t);
        changed
    }

    async fn retry_untimed(self: Rc<Self>, reason: RetryReason) -> bool {
        if self.session.strong_count() == 0 {
            return false;
        }
        let list = self.work.borrow_mut().begin_retry(reason);
        // Directory discovery is a hint. Neither a partial listing nor a failed
        // read there decides whether a known record or file is missing. Only a sweep's first retry lists.
        let discovered = if list {
            opfs::recovery_text_paths(self.topic)
                .await
                .unwrap_or_else(|e| {
                    warn(&e);
                    BTreeSet::new()
                })
        } else {
            BTreeSet::new()
        };
        let this = self.clone();
        let called = perf::start();
        let result = with_recovery_lock(self.topic, move |lock| async move {
            perf::measure("mesh:retry-lock-wait", called);
            if this.session.strong_count() == 0 {
                return Ok((Vec::new(), false, true, true, false));
            }
            if retry_fails(&this.topic) {
                return Err(JsValue::from_str("retry failed (test)"));
            }
            let binding = this.au.borrow().binding();
            let (_, acc) = update_trust_locked(
                &lock,
                binding,
                &this.au,
                &this.sy,
                TrustAction::Refresh,
                &this.session,
            )
            .await?;
            let auth_changed = acc.auth_changed;
            if let Err(e) = opfs::clear_recovery_record_temps(&this.topic).await {
                warn(&e);
            }
            let prev = this.sy.borrow().generation();
            let mut notify = Vec::new();
            this.apply_locked(&lock, acc, None, &mut notify).await?;
            let blocked = this.blocked_locked(&lock).await?;
            // A pending tick retries only the blocked paths and the journal's intents (`blocked_locked`),
            // so a commit in this tab no longer rescans every clean path; a sweep (startup, wakes, the
            // idle sweep) checks them all, over as many retries as its batches take.
            if list {
                let mut left = discovered;
                left.extend(this.cached_text_paths());
                this.work.borrow_mut().seed_sweep(left);
            }
            let batch = this.work.borrow().next_batch(&blocked, RETRY_BATCH_SIZE);
            for path in &batch {
                if let Err(e) = this
                    .path_locked(&lock, path, TextInput::Retry, &mut notify)
                    .await
                {
                    warn(&e);
                }
                this.work.borrow_mut().note_attempted(path);
                // The cursor resumes from here next round; a waiting app read goes first.
                if recovery::app_read_waiting(&this.topic) {
                    break;
                }
            }
            this.work.borrow_mut().finish_sweep_if_empty();
            let remaining = this.blocked_locked(&lock).await?;
            let released = blocked.difference(&remaining).next().is_some();
            // Host catch-up waits only for held paths the host's inventory names.
            let held = match this.catch_up_hello.borrow().as_deref() {
                Some(inventory) => hello_names_any(inventory, &remaining),
                None => !remaining.is_empty(),
            };
            Ok((notify, released || this.sy.borrow().generation() != prev, held, !remaining.is_empty(), auth_changed))
        })
        .await;
        match result {
            Ok((notify, changed, held, any_held, auth_changed)) => {
                self.work.borrow_mut().note_retry_outcome(any_held);
                mark_claimed_if_due(&self.au, self.topic);
                self.notify(notify);
                if auth_changed && self.session.strong_count() > 0 {
                    notify_auth_change();
                }
                if !held && !self.caught_up() && (changed || self.catch_up_held()) {
                    let inventory = self.catch_up_hello.borrow().clone();
                    if let Some(inventory) = inventory {
                        self.confirm_after_pending_writes(inventory);
                    } else {
                        self.set_catch_up_held(false);
                    }
                }
                if changed {
                    recovery::wake_siblings(self.topic);
                }
                changed
            }
            Err(e) => {
                warn(&e);
                // Unknown: try again on the next tick rather than at the idle sweep.
                self.work.borrow_mut().note_retry_failed();
                false
            }
        }
    }
}
