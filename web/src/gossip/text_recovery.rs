//! The mesh's text lane: only checked, finished records enter the publishing Syncer.

use super::*;
use crate::{
    opfs,
    recovery::{self, SessionRebirths, TextOutcome},
};
use riftpipe_core::sync::{is_text_path, is_wal_path, Change, DurablePath, HelloCmp};
use std::collections::BTreeSet;

pub(super) enum DirectHello {
    Writer { comparison: Option<HelloCmp>, inventory: SyncMsg },
    Reader(HelloCmp),
}

pub(super) fn mutation_path(msg: &SyncMsg) -> Option<&str> {
    match msg {
        SyncMsg::TextDelta { path, .. }
        | SyncMsg::Delete { path, .. }
        | SyncMsg::Restore { path, .. }
            if is_text_path(path) =>
        {
            Some(path)
        }
        _ => None,
    }
}

#[derive(Default)]
struct Work {
    retry: BTreeSet<String>,
    awaiting_compensator: BTreeSet<String>,
    cursor: Option<String>,
}

enum Delivery {
    Text(Change),
    WakeCompensator,
    Ordinary {
        change: Option<Change>,
        record: Option<(String, Option<DurablePath>)>,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum PathOutcome {
    Saved(bool),
    AwaitingCompensator,
}

pub(super) struct MeshText {
    topic: [u8; 32],
    sy: Rc<SyncerCell>,
    au: Rc<RefCell<Auth>>,
    session: Weak<()>,
    late_lease: LateLeaseSlot,
    out: Out,
    on_merged: crate::tree_sync::OnChange,
    work: RefCell<Work>,
    rebirths: SessionRebirths,
    turns: Rc<MeshLockTurns>,
    host_hello: RefCell<Option<Rc<SyncMsg>>>,
    host_hello_revision: Cell<u64>,
    catch_up_held: Cell<bool>,
    caught_up: Cell<bool>,
}

#[derive(Debug, PartialEq, Eq)]
enum CatchUp {
    Held,
    Recheck,
    Pending,
    Confirmed,
}

#[cfg(test)]
mod retry_pause {
    use super::*;
    use futures_channel::oneshot;
    use std::collections::BTreeMap;

    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    pub(in crate::gossip) enum RetryPause {
        Discovery,
        BeforePath(String),
        InsidePath(String),
    }

    type RetryHook = (oneshot::Sender<()>, oneshot::Receiver<()>);
    thread_local! {
        static RETRY_PAUSES: RefCell<BTreeMap<([u8; 32], RetryPause), RetryHook>> =
            const { RefCell::new(BTreeMap::new()) };
    }

    pub(in crate::gossip) fn pause_retry_at(
        topic: [u8; 32],
        point: RetryPause,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered_tx, entered) = oneshot::channel();
        let (release, release_rx) = oneshot::channel();
        RETRY_PAUSES.with(|hooks| {
            assert!(hooks.borrow_mut().insert((topic, point), (entered_tx, release_rx)).is_none());
        });
        (entered, release)
    }

    pub(super) async fn wait_at(topic: [u8; 32], point: RetryPause) {
        let hook = RETRY_PAUSES.with(|hooks| hooks.borrow_mut().remove(&(topic, point)));
        if let Some((entered, release)) = hook {
            let _ = entered.send(());
            let _ = release.await;
        }
    }
}

#[cfg(test)]
pub(super) use retry_pause::{pause_retry_at, RetryPause};

#[derive(Default)]
struct RetrySlice {
    deliveries: Vec<Delivery>,
    changed: bool,
    // None means the hold status is unknown and the pass must stop.
    held: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RetrySliceKind { Begin, Candidate }

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RetryHoldRead { BeforeRefresh, Final }

#[cfg(test)]
thread_local! {
    static RETRY_HOLD_FAULTS: RefCell<BTreeSet<([u8; 32], RetrySliceKind, RetryHoldRead)>> =
        const { RefCell::new(BTreeSet::new()) };
}

#[cfg(test)]
fn fault_retry_hold(topic: [u8; 32], kind: RetrySliceKind, read: RetryHoldRead) {
    RETRY_HOLD_FAULTS.with(|faults| assert!(faults.borrow_mut().insert((topic, kind, read))));
}

fn warn(e: &JsValue) {
    web_sys::console::warn_1(
        &format!("riftpipe text recovery: {}", recovery::describe_error(e)).into(),
    );
}

impl MeshText {
    pub(super) fn new(
        topic: [u8; 32],
        sy: Rc<SyncerCell>,
        au: Rc<RefCell<Auth>>,
        session: Weak<()>,
        late_lease: LateLeaseSlot,
        out: Out,
        on_merged: crate::tree_sync::OnChange,
        rebirths: SessionRebirths,
        turns: Rc<MeshLockTurns>,
    ) -> Self {
        Self {
            topic,
            sy,
            au,
            session,
            late_lease,
            out,
            on_merged,
            work: RefCell::new(Work::default()),
            rebirths,
            turns,
            host_hello: RefCell::new(None),
            host_hello_revision: Cell::new(0),
            catch_up_held: Cell::new(false),
            caught_up: Cell::new(false),
        }
    }

    pub(super) fn board_alive(&self) -> bool {
        self.session.strong_count() != 0
    }

    pub(super) fn dispatcher_alive(&self) -> bool {
        self.board_alive() && self.out.dispatcher_live.get()
    }

    fn pin_late_lease(&self) -> Option<LateLeasePin> {
        self.late_lease.borrow().clone()
    }

    fn sign(&self, scope: Scope, msg: SyncMsg, blocked: &impl Fn(&str) -> bool) {
        if !self.dispatcher_alive() { return; }
        let Some(msg) = msg.without_blocked_paths(blocked) else {
            return;
        };
        let key = coalesce_key(&msg);
        if let Some(msg) = self.au.borrow().sign(msg) {
            self.out.push(scope, key, &msg);
        }
    }

    async fn path_locked(
        &self,
        lock: &RecoveryLock,
        path: &str,
        input: TextInput,
        notify: &mut Vec<Delivery>,
        owner: LaneOwner,
        pin: Option<&LateLeasePin>,
    ) -> Result<PathOutcome, JsValue> {
        owner.check(self)?;
        let device = self.au.borrow().my_id();
        let writer = self.sy.borrow().agent().to_owned();
        let local = matches!(input, TextInput::Save(_) | TextInput::Remove);
        let remove = matches!(input, TextInput::Remove);
        let removed = if remove {
            lock.read_visible_text(device, path).await?.is_some()
        } else {
            false
        };
        owner.check(self)?;
        let was_blocked = self.work.borrow().retry.contains(path);
        let outcome = lock
            .resume_text_locked(device, &writer, path, input, pin.is_some(), &self.rebirths)
            .await;
        if !owner.alive(self) {
            return Ok(PathOutcome::Saved(!remove || removed));
        }
        let (
            record,
            resync_for_record,
            mut replies,
            resync,
            saved,
            reflect_sibling,
            scan_after_commit,
        ) = match outcome {
            TextOutcome::Committed {
                record,
                notify: land,
                resync,
                observe_again,
            } => {
                let metadata_only = land.is_none();
                if !local && !observe_again {
                    notify.extend(land.map(Delivery::Text));
                }
                (
                    Some(record),
                    None,
                    Vec::new(),
                    resync || was_blocked,
                    !remove || removed,
                    false,
                    metadata_only || observe_again,
                )
            }
            TextOutcome::NoChange {
                record,
                resync_for_record,
                replies,
                saved,
                pending,
            } => {
                if pending {
                    self.work.borrow_mut().retry.insert(path.to_owned());
                    return Ok(PathOutcome::Saved(saved));
                }
                (
                    record,
                    resync_for_record,
                    replies,
                    was_blocked,
                    saved,
                    !local,
                    false,
                )
            }
            TextOutcome::AwaitingCompensator => {
                let mut work = self.work.borrow_mut();
                work.retry.insert(path.to_owned());
                // Wake once while a path is held so waiting tabs don't wake one another repeatedly.
                if work.awaiting_compensator.insert(path.to_owned()) {
                    notify.push(Delivery::WakeCompensator);
                }
                return Ok(PathOutcome::AwaitingCompensator);
            }
            TextOutcome::Blocked(e) => {
                self.work.borrow_mut().retry.insert(path.to_owned());
                return Err(storage_error(&e));
            }
        };
        let changed_record = if let Some(record) = record {
            let mut sy = self.sy.borrow_mut();
            let changed = sy.durable(path).as_ref() != Some(&record);
            if let Err(e) = sy.import_committed_text(&record) {
                self.work.borrow_mut().retry.insert(path.to_owned());
                return Err(storage_error(e));
            }
            changed
        } else if self.sy.borrow().durable(path).is_some() {
            self.work.borrow_mut().retry.insert(path.to_owned());
            return Err(storage_error(
                "a previously committed text record is missing",
            ));
        } else {
            false
        };
        if let Some(progress) = resync_for_record {
            // Importing a changed record clears all old per-path retry state.
            // These counters came from decoding against the exact checked record.
            self.sy.borrow_mut().copy_text_resync(path, &progress);
        }
        {
            let mut work = self.work.borrow_mut();
            work.retry.remove(path);
            work.awaiting_compensator.remove(path);
        }
        if scan_after_commit {
            // Only after importing the commit can we interpret a later save
            // against the correct visible base.
            let rescanned = Box::pin(self.path_locked(lock, path, TextInput::Scan, notify, owner, pin)).await?;
            if !owner.alive(self) { return Ok(PathOutcome::Saved(saved)); }
            if rescanned == PathOutcome::AwaitingCompensator {
                return Ok(rescanned);
            }
        }
        if changed_record && reflect_sibling {
            if let Some(change) = self.sy.borrow().current_path_write(path).change {
                notify.push(Delivery::Text(change));
            }
        }
        if changed_record || was_blocked {
            replies.extend(self.sy.borrow().current_path_reply(path));
        }
        if resync {
            replies.push(SyncMsg::Resync {
                path: path.to_owned(),
            });
        }
        // All these responses are for the checked path only. No other text path
        // can enter the outbound queue from this executor.
        for msg in replies {
            self.sign(Scope::Swarm, msg, &|p| p != path);
        }
        Ok(PathOutcome::Saved(saved))
    }

    fn notify(&self, owner: LaneOwner, deliveries: Vec<Delivery>) {
        for delivery in deliveries {
            if !owner.alive(self) {
                break;
            }
            match delivery {
                Delivery::Text(change) => (self.on_merged)(change),
                Delivery::WakeCompensator => recovery::wake_siblings(self.topic),
                Delivery::Ordinary { change, record } => {
                    if let Some(change) = change {
                        (self.on_merged)(change);
                    }
                    if !owner.alive(self) { break; }
                    match record {
                        Some((_, Some(rec))) => opfs::queue_record(self.topic, &rec),
                        Some((path, None)) => opfs::queue_record_removal(self.topic, path),
                        None => {}
                    }
                }
            }
        }
    }

    async fn produce_locked(
        &self,
        lock: &RecoveryLock,
        path: &str,
        input: TextInput,
        released: Accepted,
        notify: &mut Vec<Delivery>,
        pin: Option<&LateLeasePin>,
    ) -> Result<PathOutcome, JsValue> {
        // Refresh released these messages, but the app snapshot still describes
        // the checkout before any of them are applied.
        let owner = LaneOwner::Board;
        let saved = self.path_locked(lock, path, input, notify, owner, pin).await;
        if let Err(e) = self.apply_locked(lock, released, None, notify, owner, pin).await {
            warn(&e);
        }
        saved
    }

    pub(super) async fn produce(
        self: Rc<Self>,
        path: String,
        input: TextInput,
    ) -> Result<bool, JsValue> {
        let owner = LaneOwner::Board;
        let result = with_recovery_lock(self.topic, {
            let this = self.clone();
            move |lock| async move {
                owner.check(&this)?;
                let pin = this.pin_late_lease();
                let (_, acc) = update_trust_locked(
                    &lock,
                    this.topic,
                    &this.au,
                    &this.sy,
                    TrustAction::Refresh,
                    || owner.alive(&this),
                )
                .await?;
                owner.check(&this)?;
                let mut notify = Vec::new();
                let result = this
                    .produce_locked(&lock, &path, input, acc, &mut notify, pin.as_ref())
                    .await;
                Ok((result, notify))
            }
        })
        .await;
        let saved = match result {
            Ok((saved, notify)) => {
                self.notify(owner, notify);
                saved
            }
            Err(e) => Err(e),
        };
        match saved {
            Ok(PathOutcome::Saved(saved)) => {
                if owner.alive(&self) { recovery::wake_siblings(self.topic); }
                Ok(saved)
            }
            Ok(PathOutcome::AwaitingCompensator) => Err(storage_error(recovery::AWAITING_COMPENSATOR)),
            Err(e) => {
                warn(&e);
                Err(storage_error("Unable to save text safely. Check browser storage and retry."))
            }
        }
    }

    fn receive(&self, msg: SyncMsg, blocked: &impl Fn(&str) -> bool, notify: &mut Vec<Delivery>) {
        let applied = self
            .sy
            .borrow_mut()
            .receive_with_blocked_paths(msg, blocked);
        let record = applied.save.and_then(|path| {
            (!is_wal_path(&path) && !is_text_path(&path)).then(|| {
                let rec = self.sy.borrow().durable(&path);
                (path, rec)
            })
        });
        if applied.change.is_some() || record.is_some() {
            notify.push(Delivery::Ordinary {
                change: applied.change,
                record,
            });
        }
        for msg in applied.replies {
            self.sign(Scope::Swarm, msg, blocked);
        }
    }

    async fn blocked_locked(&self, lock: &RecoveryLock) -> Result<BTreeSet<String>, JsValue> {
        let device = self.au.borrow().my_id();
        let state = lock.load_or_new(device).await?;
        let mut blocked = self.work.borrow().retry.clone();
        blocked.extend(state.text_intents().keys().cloned());
        Ok(blocked)
    }

    async fn retry_holds_locked(
        &self, lock: &RecoveryLock, _kind: RetrySliceKind, _read: RetryHoldRead,
    ) -> Result<BTreeSet<String>, JsValue> {
        #[cfg(test)]
        if RETRY_HOLD_FAULTS.with(|faults| faults.borrow_mut().remove(&(self.topic, _kind, _read))) {
            return Err(storage_error("injected maintenance hold read failure"));
        }
        self.blocked_locked(lock).await
    }

    fn cached_text_paths(&self) -> impl Iterator<Item = String> {
        let sy = self.sy.borrow();
        let SyncMsg::Hello { versions, .. } = sy.hello() else {
            unreachable!("Hello inventory")
        };
        versions
            .into_iter()
            .map(|(path, _)| path)
            .chain(sy.tombstoned_paths())
            .filter(|path| is_text_path(path))
    }

    async fn checked_publication_locked(
        &self,
        lock: &RecoveryLock,
        owner: LaneOwner,
    ) -> Result<BTreeSet<String>, JsValue> {
        let mut blocked = self.blocked_locked(lock).await?;
        owner.check(self)?;
        for path in self.cached_text_paths() {
            self.check_cached_path(&path, &mut blocked, owner).await?;
        }
        Ok(blocked)
    }

    async fn check_cached_path(&self, path: &str, blocked: &mut BTreeSet<String>, owner: LaneOwner) -> Result<(), JsValue> {
        if blocked.contains(path) {
            return Ok(());
        }
        let Some(cached) = self.sy.borrow().durable(path) else {
            return Ok(());
        };
        let canonical = opfs::read_record_checked(&self.topic, path).await;
        owner.check(self)?;
        if !matches!(canonical, Lookup::Found(record) if record == cached) {
            self.work.borrow_mut().retry.insert(path.to_owned());
            blocked.insert(path.to_owned());
        }
        Ok(())
    }

    async fn checked_reply_locked(
        &self,
        lock: &RecoveryLock,
        msg: &SyncMsg,
        owner: LaneOwner,
    ) -> Result<BTreeSet<String>, JsValue> {
        match msg {
            SyncMsg::Hello { .. } => self.checked_publication_locked(lock, owner).await,
            SyncMsg::Resync { path } if is_text_path(path) => {
                let mut blocked = self.blocked_locked(lock).await?;
                owner.check(self)?;
                self.check_cached_path(path, &mut blocked, owner).await?;
                Ok(blocked)
            }
            _ => self.blocked_locked(lock).await,
        }
    }

    async fn apply_locked(
        &self,
        lock: &RecoveryLock,
        acc: Accepted,
        direct: Option<[u8; 32]>,
        notify: &mut Vec<Delivery>,
        owner: LaneOwner,
        pin: Option<&LateLeasePin>,
    ) -> Result<Vec<DirectHello>, JsValue> {
        if !owner.alive(self) {
            return Ok(Vec::new());
        }
        self.out.swarm_all(acc.send);
        let mut comparisons = Vec::new();
        let defer = self.au.borrow().view_only();
        self.sy.borrow_mut().set_defer_conflicts(defer);
        for msg in acc.apply {
            if !owner.alive(self) { break; }
            // A wrong channel or noncanonical alias may not mutate a text
            // path through the ordinary file/record queue.
            if !msg.is_read_request()
                && msg.path().is_some_and(opfs::addresses_text)
                && mutation_path(&msg).is_none()
            {
                continue;
            }
            if matches!(&msg, SyncMsg::TextDelta { path, .. } if !is_text_path(path)) {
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
                        owner,
                        pin,
                    )
                    .await
                {
                    warn(&e);
                }
            } else {
                let paths = self.checked_reply_locked(lock, &msg, owner).await?;
                owner.check(self)?;
                if let (Some(_), SyncMsg::Hello { versions, lww_versions }) = (direct, &msg) {
                    let comparison = paths.is_empty().then(|| self.sy.borrow().compare_hello(&msg)).flatten();
                    let inventory = SyncMsg::Hello { versions: versions.clone(), lww_versions: lww_versions.clone() };
                    comparisons.push(DirectHello::Writer { comparison, inventory });
                }
                let blocked = |p: &str| paths.contains(p);
                let Some(msg) = msg.without_blocked_paths(blocked) else {
                    continue;
                };
                self.receive(msg, &blocked, notify);
            }
        }
        for msg in acc.read_only {
            owner.check(self)?;
            let paths = self.checked_reply_locked(lock, &msg, owner).await?;
            owner.check(self)?;
            let blocked = |p: &str| paths.contains(p);
            let Some(msg) = msg.without_blocked_paths(blocked) else {
                continue;
            };
            comparisons.extend(
                self.sy
                    .borrow()
                    .compare_hello(&msg)
                    .filter(|_| direct.is_some() && paths.is_empty())
                    .and_then(|c| c.from_reader(defer))
                    .map(DirectHello::Reader),
            );
            let replies = self.sy.borrow_mut().receive_untrusted_read(msg).replies;
            for reply in replies {
                self.sign(Scope::Swarm, reply, &blocked);
            }
        }
        if acc.send_full_state && owner.alive(self) {
            let paths = self.checked_publication_locked(lock, owner).await?;
            owner.check(self)?;
            let blocked = |p: &str| paths.contains(p);
            for msg in self.sy.borrow().full_state() {
                self.sign(Scope::Swarm, msg, &blocked);
            }
        }
        Ok(comparisons)
    }

    pub(super) fn caught_up(&self) -> bool {
        self.caught_up.get()
    }

    #[cfg(test)]
    pub(super) fn has_host_inventory(&self) -> bool {
        self.host_hello.borrow().is_some() || self.caught_up()
    }

    pub(super) fn catch_up_held(&self) -> bool {
        self.catch_up_held.get()
    }

    pub(super) fn forget_host_hello(&self) {
        self.host_hello.take();
    }

    pub(super) fn remember_host_hello(self: &Rc<Self>, inventory: SyncMsg, comparison: Option<HelloCmp>) {
        if self.caught_up() || !self.dispatcher_alive() {
            return;
        }
        let inventory = Rc::new(inventory);
        self.host_hello.replace(Some(inventory.clone()));
        self.host_hello_revision.set(self.host_hello_revision.get().wrapping_add(1));
        self.set_catch_up_held(comparison.is_none());
        if self.is_current_host_hello(&inventory) && comparison.is_some_and(|cmp| self.sy.borrow().has_caught_up_to(cmp)) {
            self.confirm_after_pending_writes(inventory);
        }
    }

    pub(super) fn set_catch_up_held(&self, held: bool) {
        if self.catch_up_held.replace(held) != held {
            let event = if held { "riftpipe:mesh-catch-up-held" } else { "riftpipe:mesh-catch-up-released" };
            dispatch_mesh_event(event, &hex32(&self.topic));
        }
    }

    fn is_current_host_hello(&self, inventory: &Rc<SyncMsg>) -> bool {
        self.dispatcher_alive()
            && self.host_hello.borrow().as_ref().is_some_and(|last| Rc::ptr_eq(last, inventory))
    }

    fn confirm_after_pending_writes(self: &Rc<Self>, inventory: Rc<SyncMsg>) {
        if !self.is_current_host_hello(&inventory) { return; }
        let generation = self.sy.borrow().generation();
        let lane = Rc::downgrade(self);
        opfs::after_pending_writes(self.topic, move || {
            wasm_bindgen_futures::spawn_local(async move {
                let Some(lane) = lane.upgrade() else { return };
                let result = lane.clone().confirm_host_catch_up(inventory.clone(), generation).await;
                if !lane.is_current_host_hello(&inventory) {
                    return;
                }
                match result {
                    CatchUp::Held => lane.set_catch_up_held(true),
                    CatchUp::Recheck => lane.confirm_after_pending_writes(inventory),
                    CatchUp::Pending => lane.set_catch_up_held(false),
                    CatchUp::Confirmed => {
                        lane.set_catch_up_held(false);
                        if !lane.is_current_host_hello(&inventory) { return; }
                        lane.forget_host_hello();
                        dispatch_mesh_event("riftpipe:mesh-caught-up", &hex32(&lane.topic));
                    }
                }
            });
        });
    }

    async fn confirm_host_catch_up(self: Rc<Self>, inventory: Rc<SyncMsg>, generation: u64) -> CatchUp {
        with_recovery_lock(self.topic, move |lock| async move {
            if !self.is_current_host_hello(&inventory) || self.caught_up() {
                return Ok(CatchUp::Pending);
            }
            // Never confirm from a filtered Hello. Retain the last admitted host inventory
            // only to compare it again under the publication gate once recovery releases it.
            if !self.checked_publication_locked(&lock, LaneOwner::Dispatcher).await?.is_empty() {
                return Ok(CatchUp::Held);
            }
            if !self.is_current_host_hello(&inventory) {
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

    pub(super) async fn process(
        self: Rc<Self>,
        owner: LaneOwner,
        action: TrustAction,
        incoming: Option<MeshMsg>,
        direct: Option<[u8; 32]>,
        publish: Publish,
    ) -> Result<(bool, Vec<DirectHello>), JsValue> {
        let this = self.clone();
        let (ok, comparisons, notify, changed) =
            with_recovery_lock(self.topic, move |lock| async move {
                owner.check(&this)?;
                let pin = this.pin_late_lease();
                let (ok, mut acc) = update_trust_locked(
                    &lock,
                    this.topic,
                    &this.au,
                    &this.sy,
                    action,
                    || owner.alive(&this),
                )
                .await?;
                if !owner.alive(&this) {
                    return Ok((false, Vec::new(), Vec::new(), false));
                }
                if let Some(incoming) = incoming {
                    acc.merge(this.au.borrow_mut().accept(incoming));
                }
                let mut notify = Vec::new();
                let prev = this.sy.borrow().generation();
                let comparisons = match this.apply_locked(&lock, acc, direct, &mut notify, owner, pin.as_ref()).await {
                    Ok(cmp) => cmp,
                    Err(e) if ok => {
                        warn(&e);
                        Vec::new()
                    }
                    Err(e) => return Err(e),
                };
                if owner.alive(&this) && matches!(publish, Publish::Hello(_) | Publish::Neighbor(_)) {
                    let paths = this.checked_publication_locked(&lock, owner).await?;
                    owner.check(&this)?;
                    let blocked = |p: &str| paths.contains(p);
                    match publish {
                        Publish::Neighbor(id) => {
                            for (scope, key, message) in neighbor_up_catchup(
                                &this.au.borrow(),
                                &this.sy.borrow(),
                                id,
                                blocked,
                            ) {
                                this.out.push(scope, key, &message);
                            }
                        }
                        Publish::Hello(scope) => {
                            this.sign(scope, this.sy.borrow().hello(), &blocked)
                        }
                        _ => unreachable!(),
                    }
                }
                let changed = this.sy.borrow().generation() != prev;
                Ok((ok, comparisons, notify, changed))
            })
            .await?;
        if !owner.alive(&self) { return Ok((false, Vec::new())); }
        mark_claimed_if_due(&self.au, self.topic);
        self.notify(owner, notify);
        if !owner.alive(&self) { return Ok((false, Vec::new())); }
        if changed {
            recovery::wake_siblings(self.topic);
        }
        Ok((ok, comparisons))
    }

    async fn retry_refresh_locked(
        &self,
        lock: &RecoveryLock,
        kind: RetrySliceKind,
    ) -> Result<(u64, BTreeSet<String>, Accepted), JsValue> {
        let owner = LaneOwner::Dispatcher;
        let generation = self.sy.borrow().generation();
        // Trust installation can produce one-shot effects, including epoch
        // replay. Fail before installing it if recovery holds cannot be read.
        let blocked = self.retry_holds_locked(lock, kind, RetryHoldRead::BeforeRefresh).await?;
        owner.check(self)?;
        let (_, accepted) = update_trust_locked(
            lock, self.topic, &self.au, &self.sy, TrustAction::Refresh, || owner.alive(self),
        ).await?;
        Ok((generation, blocked, accepted))
    }

    fn finish_retry_slice(
        &self,
        deliveries: Vec<Delivery>,
        generation: u64,
        blocked: BTreeSet<String>,
        remaining: Option<&BTreeSet<String>>,
    ) -> RetrySlice {
        let released = remaining.is_some_and(|paths| blocked.difference(paths).next().is_some());
        RetrySlice {
            deliveries,
            changed: released || self.sy.borrow().generation() != generation,
            held: remaining.map(|paths| !paths.is_empty()),
        }
    }

    async fn retry_begin_locked(
        &self, lock: &RecoveryLock, discovered: BTreeSet<String>,
    ) -> Result<(Vec<String>, RetrySlice), JsValue> {
        let owner = LaneOwner::Dispatcher;
        owner.check(self)?;
        let pin = self.pin_late_lease();
        let kind = RetrySliceKind::Begin;
        let (generation, blocked, accepted) = self.retry_refresh_locked(lock, kind).await?;
        let mut deliveries = Vec::new();
        if let Err(e) = self.apply_locked(lock, accepted, None, &mut deliveries, owner, pin.as_ref()).await {
            warn(&e);
            return Ok((Vec::new(), self.finish_retry_slice(deliveries, generation, blocked, None)));
        }
        if !owner.alive(self) { return Ok((Vec::new(), RetrySlice::default())); }
        if let Err(e) = opfs::clear_recovery_record_temps(&self.topic).await { warn(&e); }
        if !owner.alive(self) { return Ok((Vec::new(), RetrySlice::default())); }
        let remaining = match self.retry_holds_locked(lock, kind, RetryHoldRead::Final).await {
            Ok(paths) => paths,
            Err(e) => {
                warn(&e);
                return Ok((Vec::new(), self.finish_retry_slice(deliveries, generation, blocked, None)));
            }
        };
        if !owner.alive(self) { return Ok((Vec::new(), RetrySlice::default())); }
        let slice = self.finish_retry_slice(deliveries, generation, blocked, Some(&remaining));
        let mut paths = remaining;
        paths.extend(discovered);
        paths.extend(self.cached_text_paths());
        const BATCH: usize = 8;
        let cursor = self.work.borrow().cursor.clone();
        let after = |p: &&String| cursor.as_ref().is_none_or(|c| *p > c);
        let candidates = paths.iter().filter(after).chain(paths.iter().filter(|p| !after(p)))
            .take(BATCH).cloned().collect();
        Ok((candidates, slice))
    }

    async fn retry_path_locked(&self, lock: &RecoveryLock, path: String) -> Result<RetrySlice, JsValue> {
        let owner = LaneOwner::Dispatcher;
        owner.check(self)?;
        let pin = self.pin_late_lease();
        self.work.borrow_mut().cursor = Some(path.clone());
        let kind = RetrySliceKind::Candidate;
        let (generation, blocked, accepted) = self.retry_refresh_locked(lock, kind).await?;
        let mut deliveries = Vec::new();
        if let Err(e) = self.apply_locked(lock, accepted, None, &mut deliveries, owner, pin.as_ref()).await {
            warn(&e);
            return Ok(self.finish_retry_slice(deliveries, generation, blocked, None));
        }
        if !owner.alive(self) { return Ok(RetrySlice::default()); }
        #[cfg(test)]
        retry_pause::wait_at(self.topic, RetryPause::InsidePath(path.clone())).await;
        if !owner.alive(self) { return Ok(RetrySlice::default()); }
        if let Err(e) = self.path_locked(lock, &path, TextInput::Retry, &mut deliveries, owner, pin.as_ref()).await {
            warn(&e);
        }
        if !owner.alive(self) { return Ok(RetrySlice::default()); }
        let remaining = match self.retry_holds_locked(lock, kind, RetryHoldRead::Final).await {
            Ok(paths) => Some(paths),
            Err(e) => { warn(&e); None }
        };
        Ok(self.finish_retry_slice(deliveries, generation, blocked, remaining.as_ref()))
    }

    fn deliver_retry_slice(&self, slice: RetrySlice, changed: &mut bool) -> Option<bool> {
        if !self.dispatcher_alive() { return None; }
        *changed |= slice.changed;
        mark_claimed_if_due(&self.au, self.topic);
        self.notify(LaneOwner::Dispatcher, slice.deliveries);
        slice.held
    }

    async fn recheck_released_catch_up(self: &Rc<Self>) {
        let inventory = self.host_hello.borrow().clone();
        if let Some(inventory) = inventory {
            self.confirm_after_pending_writes(inventory);
            return;
        }
        // Clearing the hint is not confirmation. Check the holds again because
        // another foreground apply can run between the last slice and here.
        let revision = self.host_hello_revision.get();
        let _turn = self.turns.maintenance_turn().await;
        if !self.dispatcher_alive() { return; }
        let lane = self.clone();
        let clear = with_recovery_lock(self.topic, move |lock| async move {
            LaneOwner::Dispatcher.check(&lane)?;
            Ok(lane.blocked_locked(&lock).await?.is_empty())
        }).await;
        match clear {
            Ok(true) if self.dispatcher_alive() && self.host_hello_revision.get() == revision => {
                self.set_catch_up_held(false);
            }
            Err(e) if self.dispatcher_alive() => warn(&e),
            _ => {}
        }
    }

    pub(super) async fn retry(self: Rc<Self>) -> bool {
        if !self.dispatcher_alive() { return false; }
        // Directory discovery is a hint. Neither a partial listing nor a failed
        // read there decides whether a known record or file is missing.
        #[cfg(test)]
        retry_pause::wait_at(self.topic, RetryPause::Discovery).await;
        if !self.dispatcher_alive() { return false; }
        let discovered = opfs::recovery_text_paths(self.topic).await.unwrap_or_else(|e| {
            warn(&e);
            BTreeSet::new()
        });
        if !self.dispatcher_alive() { return false; }
        let begin_turn = self.turns.maintenance_turn().await;
        if !self.dispatcher_alive() { return false; }
        let lane = self.clone();
        let (candidates, begin) = match with_recovery_lock(self.topic, move |lock| async move {
            lane.retry_begin_locked(&lock, discovered).await
        }).await {
            Ok(result) => result,
            Err(e) => { if self.dispatcher_alive() { warn(&e); } return false; }
        };
        drop(begin_turn);
        let mut changed = false;
        let mut held = self.deliver_retry_slice(begin, &mut changed);
        for path in candidates {
            if held.is_none() || !self.dispatcher_alive() { break; }
            TimeoutFuture::new(0).await;
            #[cfg(test)]
            retry_pause::wait_at(self.topic, RetryPause::BeforePath(path.clone())).await;
            if !self.dispatcher_alive() { break; }
            let _turn = self.turns.maintenance_turn().await;
            if !self.dispatcher_alive() { break; }
            let lane = self.clone();
            held = match with_recovery_lock(self.topic, move |lock| async move {
                lane.retry_path_locked(&lock, path).await
            }).await {
                Ok(slice) => self.deliver_retry_slice(slice, &mut changed),
                Err(e) => { if self.dispatcher_alive() { warn(&e); } None }
            };
        }
        if !self.dispatcher_alive() { return false; }
        if held == Some(false) && !self.caught_up() && (changed || self.catch_up_held()) {
            self.recheck_released_catch_up().await;
        }
        if changed && self.dispatcher_alive() {
            recovery::wake_siblings(self.topic);
        }
        changed && self.dispatcher_alive()
    }
}

#[derive(Clone, Copy)]
pub(super) enum LaneOwner {
    Dispatcher,
    Board,
}

impl LaneOwner {
    fn alive(self, lane: &MeshText) -> bool {
        match self {
            Self::Dispatcher => lane.dispatcher_alive(),
            Self::Board => lane.board_alive(),
        }
    }

    fn check(self, lane: &MeshText) -> Result<(), JsValue> {
        if self.alive(lane) { Ok(()) } else { Err(storage_error("board session closed")) }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Publish {
    None,
    Hello(Scope),
    Neighbor([u8; 32]),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opfs::{inject_recovery_io, RecoveryIo};
    use crate::recovery::{stop_after, TextBarrier};
    use riftpipe_core::{
        crypto::generate_secret,
        sync::{DurableKind, MeshAssembler, Syncer},
        text::EgWalkerText,
    };
    use wasm_bindgen::JsCast;
    use wasm_bindgen_test::wasm_bindgen_test;

    const CARD: &str = "card.md";
    const OLD: &str = "hello world\n";

    struct Tab {
        lane: Rc<MeshText>,
        _session: Rc<()>,
        lease: Option<LateLease>,
        changes: Rc<RefCell<Vec<Change>>>,
    }

    impl Tab {
        fn new(topic: [u8; 32], key: DeviceKey, cache: Syncer) -> Self {
            let session = Rc::new(());
            let changes = Rc::new(RefCell::new(Vec::new()));
            let captured = changes.clone();
            let (wake, _) = futures_channel::mpsc::unbounded();
            let lane = Rc::new(MeshText::new(
                topic,
                Rc::new(RefCell::new(cache)),
                Rc::new(RefCell::new(Auth::new(key, topic))),
                Rc::downgrade(&session),
                Rc::new(RefCell::new(None)),
                Out {
                    q: Rc::new(RefCell::new(OutQueue::new())),
                    wake,
                    dispatcher_live: Rc::new(Cell::new(true)),
                    admitted: Rc::new(Cell::new(0)),
                },
                Rc::new(move |change| captured.borrow_mut().push(change)),
                SessionRebirths::default(),
                Rc::new(MeshLockTurns::default()),
            ));
            Self {
                lane,
                _session: session,
                lease: None,
                changes,
            }
        }

        fn start_lease(
            &mut self,
        ) -> impl std::future::Future<Output = Option<LateLockGrant>> + 'static {
            let (lease, grant) =
                LateLease::start(self.lane.topic, self.lane.late_lease.clone());
            assert!(self.lease.replace(lease).is_none());
            grant
        }

        async fn hold_lease(&mut self) {
            assert_eq!(self.start_lease().await, Some(LateLockGrant::Free));
        }

        async fn event(&self, msg: Option<SyncMsg>, publish: Publish) {
            self.lane
                .clone()
                .process(
                    LaneOwner::Dispatcher,
                    TrustAction::Refresh,
                    msg.map(MeshMsg::Sync),
                    Some([19; 32]),
                    publish,
                )
                .await
                .unwrap();
        }

        fn drain(&self) -> Vec<SyncMsg> {
            self.drain_mesh().into_iter().filter_map(|msg| match msg {
                MeshMsg::Sync(msg) => Some(msg),
                _ => None,
            }).collect()
        }

        fn drain_mesh(&self) -> Vec<MeshMsg> {
            let mut assembler = MeshAssembler::new();
            let mut out = Vec::new();
            while let Some((_, frames)) = self.lane.out.q.borrow_mut().pop() {
                for frame in frames {
                    if let Some(message) = assembler.feed(&frame) {
                        out.push(message);
                    }
                }
            }
            out
        }
    }

    #[wasm_bindgen_test]
    async fn recovery_web_wake_noop_does_not_reset_anti_entropy() {
        let tab = Tab::new(generate_secret(), DeviceKey::generate(), Syncer::new("empty checkout"));
        let mut ae = AntiEntropy::new(0, 42);
        let changed = tab.lane.clone().retry().await;
        assert!(!changed);
        note_recovery_progress(&Cell::new(changed), &mut ae, 0);
        assert_eq!(ae.stats().losses, 0, "a completed no-op recovery is not a gossip loss");
        assert_eq!(ae.stats().resets, 0, "a completed no-op recovery must not reset anti-entropy");
    }

    #[wasm_bindgen_test]
    async fn recovery_web_receipt_while_path_lock_held() {
        use futures_util::future::{select, Either};
        let secret = generate_secret();
        let topic = riftpipe_core::crypto::topic_from_secret(&secret);
        opfs::write_text_path_checked(&topic, "repair.md", "offline checkout").await.unwrap();
        let (entered, release) = pause_retry_at(topic, RetryPause::InsidePath("repair.md".into()));
        let changes = Rc::new(RefCell::new(Vec::new()));
        let node = Node::bind(SecretKey::generate()).await.unwrap();
        let (sync, inbox) = injected_sync(&node, secret, DeviceKey::generate(), Syncer::new("local"), changes.clone()).await;
        let from = SecretKey::generate().public();
        let mut peer = Syncer::new("peer");
        let first = peer.local_text("first.md", "first write").unwrap();
        let second = peer.local_text("second.md", "second write").unwrap();
        entered.await.unwrap();
        let start = js_sys::Date::now();
        super::super::tests::inject_message(&inbox, &secret, from, MeshMsg::Sync(first));
        let receipt = super::super::tests::inject_watched_message(&inbox, &secret, from, MeshMsg::Sync(second));
        let received = select(receipt, TimeoutFuture::new(500)).await;
        let elapsed = js_sys::Date::now() - start;
        let unapplied = changes.borrow().is_empty() && sync.text.sy.borrow().durable("first.md").is_none();
        drop(release);
        assert!(matches!(received, Either::Left((Ok(()), _))) && elapsed < 500.0,
            "second frame was not received within 500 ms while the path grant was held; elapsed {elapsed} ms");
        assert!(unapplied, "transport receipt must not bypass the operation lock");
        let peer_changes = || changes.borrow().iter().filter_map(|change| match change {
            Change::Write { path, .. } if path == "first.md" || path == "second.md" => Some(path.clone()),
            _ => None,
        }).collect::<Vec<_>>();
        wait_until(|| peer_changes().len() >= 2).await;
        assert_eq!(peer_changes(), ["first.md", "second.md"]);
        for (path, text) in [("first.md", "first write"), ("second.md", "second write")] {
            assert_eq!(opfs::read_text_path_checked(&topic, path).await, Lookup::Found(text.into()));
            assert_eq!(opfs::read_record_checked(&topic, path).await, Lookup::Found(peer.durable(path).unwrap()));
        }
    }

    #[wasm_bindgen_test]
    async fn recovery_web_ingress_revoke_precedes_buffered_write() {
        use super::super::tests::{inject_mesh_events, inject_message, inject_watched_message};
        let secret = generate_secret();
        let topic = riftpipe_core::crypto::topic_from_secret(&secret);
        let admin = DeviceKey::generate();
        let admin_id = admin.id();
        let member = DeviceKey::generate();
        let member_id = member.id();
        let entries = vec![admin.genesis(), admin.set_access(AccessMode::LinkViewer, 1, [3; 16]), admin.grant(member_id, Role::Member, [4; 16])];
        let mut member_auth = Auth::new(member, topic);
        for entry in &entries { member_auth.add_trust(entry.clone()); }
        let mut peer = Syncer::new(device_gossip_agent(&member_auth.identity));
        let delta = peer.local_text("removed.md", "old member content").unwrap();
        let signed = member_auth.sign(delta).unwrap();
        assert!(matches!(signed, MeshMsg::SignedSync(_)));
        with_recovery_lock(topic, move |lock| async move {
            lock.update(admin_id, move |state| state.set_accepted_trust(entries).map_err(storage_error)).await
        }).await.unwrap();
        let auth = Auth::load_authoritative(admin, topic, true).await.unwrap();
        assert!(auth.trust.is_authorized(&member_id));
        // Prove the same real message is admitted before the removal.
        let mut before = ordered_auth(topic, auth.identity.seed(), &auth.entries).unwrap();
        let copy = postcard::from_bytes(&postcard::to_allocvec(&signed).unwrap()).unwrap();
        assert!(matches!(before.accept(copy).apply.as_slice(), [SyncMsg::TextDelta { path, .. }] if path == "removed.md"));
        let revoke = auth.identity.revoke(member_id, [5; 16]);
        opfs::write_text_path_checked(&topic, "repair.md", "offline checkout").await.unwrap();
        let (entered, release) = pause_retry_at(topic, RetryPause::InsidePath("repair.md".into()));
        let node = Node::bind(SecretKey::generate()).await.unwrap();
        let mesh = node.join(secret, None, &[]).await.unwrap();
        let inbox = inject_mesh_events(topic);
        let sync = GossipTreeSync::new(mesh, Syncer::new(device_gossip_agent(&auth.identity)), Rc::new(|_| {}), auth);
        let from = SecretKey::generate().public();
        let id = *from.as_bytes();
        entered.await.unwrap();
        inject_message(&inbox, &secret, from, MeshMsg::Trust(revoke.clone()));
        inject_message(&inbox, &secret, from, signed);
        let receipt = inject_watched_message(&inbox, &secret, from, MeshMsg::Presence { id, neighbors: vec![] });
        let received = futures_util::future::select(receipt, TimeoutFuture::new(500)).await;
        let undispatched = !sync.routing.borrow().contains_key(&id);
        drop(release);
        assert!(matches!(received, futures_util::future::Either::Left((Ok(()), _))), "trust and data must queue in FIFO before the grant is released");
        assert!(undispatched);
        wait_until(|| sync.routing.borrow().contains_key(&id)).await;
        with_recovery_lock(topic, move |lock| async move {
            let state = lock.load_or_new(admin_id).await?;
            assert!(state.accepted_trust().unwrap().iter().any(|entry| trust_entry_id(entry) == trust_entry_id(&revoke)));
            Ok(())
        }).await.unwrap();
        assert!(!sync.auth.borrow().trust.is_authorized(&member_id));
        assert_eq!(opfs::read_text_path_checked(&topic, "removed.md").await, Lookup::Missing);
        assert_eq!(opfs::read_record_checked(&topic, "removed.md").await, Lookup::Missing);
        assert!(sync.text.sy.borrow().durable("removed.md").is_none());
    }

    #[wasm_bindgen_test]
    async fn recovery_web_ingress_same_path_after_retry_preserves_durable_ops() {
        use super::super::tests::{inject_message, inject_watched_message};
        fn history(record: &DurablePath) -> EgWalkerText {
            let ops = match &record.kind {
                DurableKind::Text { ops } | DurableKind::TextReborn { ops, .. } => ops,
                _ => panic!("expected a durable text record"),
            };
            let mut text = EgWalkerText::new("history inspector");
            assert!(text.merge(ops));
            text
        }

        let secret = generate_secret();
        let (topic, seed, cache, intent) = ready_intent(secret).await;
        let device_key = DeviceKey::from_seed(&seed);
        let device = device_key.id();
        let common = cache.durable(CARD).unwrap();
        let candidate = intent.phase().projection().unwrap().candidate();
        const TEAMMATE: &str = "another teammate";
        let mut teammate = Syncer::new(TEAMMATE);
        teammate.import_committed_text(&common).unwrap();
        let delta = teammate.local_text(CARD, &format!("{OLD}independent teammate edit\n")).unwrap();
        let teammate_end = history(&teammate.durable(CARD).unwrap()).next_seq(TEAMMATE);
        assert!(teammate_end > 0);
        let mut expected = Syncer::new("expected");
        expected.import_committed_text(candidate).unwrap();
        let copy = postcard::from_bytes(&postcard::to_allocvec(&delta).unwrap()).unwrap();
        expected.receive(copy);
        let expected = expected.durable(CARD).unwrap();
        assert_ne!(&expected, candidate);

        let node = Node::bind(SecretKey::generate()).await.unwrap();
        let (entered, release) = pause_retry_at(topic, RetryPause::InsidePath(CARD.into()));
        let changes = Rc::new(RefCell::new(Vec::new()));
        let (sync, inbox) = injected_sync(&node, secret, device_key, cache, changes).await;
        let from = SecretKey::generate().public();
        let id = *from.as_bytes();
        entered.await.unwrap();
        let receipt = inject_watched_message(&inbox, &secret, from, MeshMsg::Sync(delta));
        let received = futures_util::future::select(receipt, TimeoutFuture::new(500)).await;
        drop(release);
        assert!(matches!(received, futures_util::future::Either::Left((Ok(()), _))));
        inject_message(&inbox, &secret, from, MeshMsg::Presence { id, neighbors: vec![] });
        wait_until(|| sync.routing.borrow().contains_key(&id)).await;
        let Lookup::Found(record) = opfs::read_record_checked(&topic, CARD).await else { panic!("missing committed text") };
        assert_eq!(record, expected);
        let doc = history(&record);
        assert_eq!(doc.version_vector(), history(&expected).version_vector());
        assert!(doc.contains_op_spans(intent.undo()));
        assert!(intent.cut_updates().values().all(|cut| doc.contains_op_spans(&cut.sources)));
        assert!(doc.contains_op_spans(&[riftpipe_core::recovery::OpSpan { agent: TEAMMATE.into(), start: 0, end: teammate_end }]));
        assert_eq!(opfs::read_text_path_checked(&topic, CARD).await, Lookup::Found(doc.content()));
        with_recovery_lock(topic, move |lock| async move {
            assert!(!lock.load_or_new(device).await?.text_intents().contains_key(CARD));
            Ok(())
        }).await.unwrap();
        assert_eq!(sync.text.sy.borrow().durable(CARD), Some(record));
    }

    #[wasm_bindgen_test]
    async fn recovery_web_retry_yields_lock_between_paths() {
        use futures_util::future::{select, Either};
        let topic = generate_secret();
        let tab = Tab::new(topic, DeviceKey::generate(), Syncer::new("checkout"));
        for (path, contents) in [("a.md", "first"), ("z.md", "second")] {
            opfs::write_text_path_checked(&topic, path, contents).await.unwrap();
        }
        let (entered, release) = pause_retry_at(topic, RetryPause::BeforePath("z.md".into()));
        let (done, result) = oneshot::channel();
        let retry = tab.lane.clone();
        wasm_bindgen_futures::spawn_local(async move { let _ = done.send(retry.retry().await); });
        entered.await.unwrap();
        let mut peer = Syncer::new("peer");
        let delta = peer.local_text("board.md", "foreground").unwrap();
        let start = js_sys::Date::now();
        let foreground = async {
            tab.event(Some(delta), Publish::None).await;
            opfs::read_record_checked(&topic, "board.md").await
        };
        let applied = select(Box::pin(foreground), TimeoutFuture::new(500)).await;
        let elapsed = js_sys::Date::now() - start;
        drop(release);
        assert!(matches!(applied, Either::Left((Lookup::Found(r), _)) if Some(r.clone()) == peer.durable("board.md")) && elapsed < 500.0,
            "foreground apply waited behind the parked second path for {elapsed} ms");
        assert!(tab.changes.borrow().iter().any(|ch| matches!(ch, Change::Write { path, .. } if path == "board.md")));
        assert!(result.await.unwrap());
        for path in ["a.md", "z.md"] {
            assert!(matches!(opfs::read_record_checked(&topic, path).await, Lookup::Found(_)));
        }
        assert_eq!(tab.lane.work.borrow().cursor.as_deref(), Some("z.md"));
        assert!(!tab.lane.clone().retry().await);
    }

    #[wasm_bindgen_test]
    async fn recovery_web_pending_fifo_gets_one_lock_turn_between_retry_slices() {
        use super::super::tests::{inject_message, inject_watched_message};

        let secret = generate_secret();
        let topic = riftpipe_core::crypto::topic_from_secret(&secret);
        for path in ["a.md", "z.md"] {
            opfs::write_text_path_checked(&topic, path, "repair me").await.unwrap();
        }
        let node = Node::bind(SecretKey::generate()).await.unwrap();
        let (before_slice, queue_slice) = pause_retry_at(topic, RetryPause::BeforePath("z.md".into()));
        let (in_slice, finish_slice) = pause_retry_at(topic, RetryPause::InsidePath("z.md".into()));
        let (in_foreground, finish_foreground) = recovery::pause_text_at(topic, "first.md", TextBarrier::Visible);
        let changes = Rc::new(RefCell::new(Vec::new()));
        let (_sync, inbox) = injected_sync(&node, secret, DeviceKey::generate(), Syncer::new("checkout"), changes.clone()).await;
        let from = SecretKey::generate().public();
        let mut peer = Syncer::new("peer");
        before_slice.await.unwrap();
        inject_message(&inbox, &secret, from, MeshMsg::Sync(peer.local_text("first.md", "first").unwrap()));
        in_foreground.await.unwrap();
        for path in ["board.md", "last.md"] {
            let delta = peer.local_text(path, path).unwrap();
            inject_watched_message(&inbox, &secret, from, MeshMsg::Sync(delta)).await.unwrap();
        }
        drop(queue_slice);
        // Let maintenance try to queue its next lock while first.md still owns it.
        TimeoutFuture::new(0).await;
        drop(finish_foreground);
        in_slice.await.unwrap();
        let merged = |path: &str| changes.borrow().iter().any(|ch| matches!(ch, Change::Write { path: p, .. } if p == path));
        assert!(merged("first.md"));
        assert!(merged("board.md"), "the queued FIFO write must take the next lock turn");
        assert!(!merged("last.md"), "maintenance must get a turn before a continuously busy FIFO drains");
        drop(finish_slice);
        wait_until(|| merged("last.md")).await;
    }

    #[wasm_bindgen_test]
    async fn recovery_web_idle_periodic_retry_backs_off_but_explicit_wake_does_not() {
        use futures_util::future::{select, Either};

        let topic = generate_secret();
        let tab = Tab::new(topic, DeviceKey::generate(), Syncer::new("idle"));
        let (wake, wakes) = recovery_wake_signal();
        let (stop_tx, stop_rx) = oneshot::channel();
        let changed = Rc::new(Cell::new(false));
        let (first, finish_first) = pause_retry_at(topic, RetryPause::Discovery);
        spawn_recovery(stop_rx.map(|_| ()).boxed_local().shared(), tab.lane.clone(), wakes, changed.clone());
        wake();
        first.await.unwrap();
        let (periodic, finish_periodic) = pause_retry_at(topic, RetryPause::Discovery);
        drop(finish_first);
        let Either::Right(((), periodic)) = select(periodic, TimeoutFuture::new(1_600)).await else {
            panic!("the unchanged pass should back off beyond the original 1 s interval");
        };
        assert!(matches!(select(periodic, TimeoutFuture::new(2_000)).await, Either::Left((Ok(()), _))), "the idle timer must still retry");
        let (explicit, finish_explicit) = pause_retry_at(topic, RetryPause::Discovery);
        drop(finish_periodic);
        wake();
        assert!(matches!(select(explicit, TimeoutFuture::new(1_000)).await, Either::Left((Ok(()), _))), "an explicit wake must interrupt idle backoff");
        assert!(!changed.get());
        drop(finish_explicit);
        stop_tx.send(()).unwrap();
    }

    #[wasm_bindgen_test]
    async fn recovery_web_retry_hold_read_does_not_lose_auth_effects() {
        let topic = generate_secret();
        let admin = DeviceKey::generate();
        let member = DeviceKey::generate();
        let member_id = member.id();
        let genesis = admin.genesis();
        let restricted = admin.set_access(AccessMode::Restricted, 1, [1; 16]);
        let grant = admin.grant(member_id, Role::Member, [2; 16]);
        let tab = Tab::new(topic, member, Syncer::new("restricted member"));
        {
            let mut auth = tab.lane.au.borrow_mut();
            auth.add_trust(genesis.clone());
            auth.add_trust(restricted.clone());
            assert!(!auth.authorized());
            assert!(!auth.epochs.holds_latest());
        }
        with_recovery_lock(topic, move |lock| async move {
            lock.update(member_id, move |state| {
                state.set_accepted_trust(vec![genesis, restricted, grant]).map_err(storage_error)
            }).await
        }).await.unwrap();
        fault_retry_hold(topic, RetrySliceKind::Begin, RetryHoldRead::BeforeRefresh);
        assert!(!tab.lane.clone().retry().await);
        let prematurely_authorized = tab.lane.au.borrow().authorized();
        assert!(tab.drain_mesh().is_empty());
        tab.lane.clone().retry().await;
        let out = tab.drain_mesh();
        assert!(matches!(out.as_slice(), [MeshMsg::Request(request)] if request.device_id == member_id && request.name.is_empty() && request.verify()),
            "failed hold read swallowed the one-shot grant read request");
        assert!(!prematurely_authorized, "hold failure must stop retry before trust install");
        assert!(tab.lane.au.borrow().authorized());
        assert!(!tab.lane.au.borrow().epochs.holds_latest());
        assert!(!tab.lane.clone().retry().await);
        assert!(tab.drain_mesh().is_empty());

        let topic = generate_secret();
        let mut tab = Tab::new(topic, DeviceKey::generate(), Syncer::new("seed checkout"));
        let locks_at_delivery = Rc::new(RefCell::new(None));
        let observed = locks_at_delivery.clone();
        let lane = Rc::get_mut(&mut tab.lane).unwrap();
        let notify = lane.on_merged.clone();
        lane.on_merged = Rc::new(move |change| {
            let query = js_sys::Function::new_no_args("return navigator.locks.query()");
            observed.replace(Some(js_sys::Promise::resolve(&query.call0(&JsValue::UNDEFINED).unwrap())));
            notify(change);
        });
        opfs::write_text_path_checked(&topic, "a.md", "first").await.unwrap();
        opfs::write_text_path_checked(&topic, "z.md", "later").await.unwrap();
        tab.lane.set_catch_up_held(true);
        fault_retry_hold(topic, RetrySliceKind::Candidate, RetryHoldRead::Final);
        assert!(tab.lane.clone().retry().await, "a final hold fault must retain committed progress");
        assert!(tab.lane.catch_up_held(), "unknown remaining holds must not be reported released");
        assert_eq!(tab.lane.work.borrow().cursor.as_deref(), Some("a.md"));
        assert!(matches!(opfs::read_record_checked(&topic, "a.md").await, Lookup::Found(_)));
        assert_eq!(opfs::read_record_checked(&topic, "z.md").await, Lookup::Missing);
        assert_eq!(&*tab.changes.borrow(), &[Change::Write { path: "a.md".into(), bytes: b"first".to_vec() }]);
        let snapshot = wasm_bindgen_futures::JsFuture::from(locks_at_delivery.take().unwrap()).await.unwrap();
        let held = js_sys::Array::from(&js_sys::Reflect::get(&snapshot, &"held".into()).unwrap());
        let name = format!("{}-{}", riftpipe_core::recovery::RECOVERY_MAGIC, hex32(&topic));
        assert!(held.iter().all(|lock| js_sys::Reflect::get(&lock, &"name".into())
            .unwrap().as_string().as_deref() != Some(name.as_str())), "delivery still owned the board operation lock");
    }

    fn delta(s: &Syncer) -> SyncMsg {
        s.current_path_reply(CARD)
            .into_iter()
            .find(|m| matches!(m, SyncMsg::TextDelta { .. }))
            .unwrap()
    }

    async fn fixture(equal: bool, first_card: bool) -> ([u8; 32], [u8; 32], Syncer, SyncMsg) {
        fixture_on(generate_secret(), equal, first_card).await
    }

    async fn fixture_on(
        topic: [u8; 32],
        equal: bool,
        first_card: bool,
    ) -> ([u8; 32], [u8; 32], Syncer, SyncMsg) {
        let key = DeviceKey::generate();
        let seed = key.seed();
        let device = key.id();
        let removed = DeviceKey::generate().id();
        let mut revoker = Syncer::new(device_gossip_agent(&key));
        let mut author = Syncer::new(riftpipe_core::provenance::device_agent(&removed, 1));
        let mut relay = Syncer::new("teammate");
        if first_card {
            relay.local_text(CARD, OLD).unwrap();
        } else {
            revoker.local_text(CARD, OLD).unwrap();
            relay.receive(delta(&revoker));
        }
        author.receive(delta(&relay));
        author.local_text(CARD, "world\n").unwrap();
        if equal {
            author.local_text(CARD, OLD).unwrap();
        } else if !first_card {
            relay.local_text(CARD, "hello world\nteammate\n").unwrap();
        }
        relay.receive(delta(&author));
        let revoke = RevokeIntent::new(
            key.revoke(removed, [1; 16]),
            revoker.snapshot_revoked(removed),
        );
        let old = revoker.durable(CARD);
        with_recovery_lock(topic, move |lock| async move {
            if let Some(old) = old {
                opfs::write_record_checked(&topic, &old).await?;
                opfs::write_text_path_checked(&topic, CARD, OLD).await?;
            }
            lock.update(device, move |s| {
                let id = revoke.id;
                s.prepare_revoke(revoke, &TrustLog::new())
                    .map_err(storage_error)?;
                s.finish_revoke(id).map_err(storage_error)
            })
            .await
        })
        .await
        .unwrap();
        (topic, seed, revoker, delta(&relay))
    }

    async fn ready_intent(secret: [u8; 32]) -> ([u8; 32], [u8; 32], Syncer, riftpipe_core::recovery::TextIntent) {
        let topic = riftpipe_core::crypto::topic_from_secret(&secret);
        let (topic, seed, cache, incoming) = fixture_on(topic, false, false).await;
        let mut checkout = Syncer::new(cache.agent());
        checkout.import_committed_text(&cache.durable(CARD).unwrap()).unwrap();
        let mut tab = Tab::new(topic, DeviceKey::from_seed(&seed), checkout);
        tab.hold_lease().await;
        stop_after(topic, CARD, TextBarrier::Ready);
        tab.event(Some(incoming), Publish::None).await;
        let device = DeviceKey::from_seed(&seed).id();
        let intent = with_recovery_lock(topic, move |lock| async move {
            Ok(lock.load_or_new(device).await?.text_intents()[CARD].clone())
        }).await.unwrap();
        assert!(matches!(intent.phase(), riftpipe_core::recovery::ProjectionPhase::Ready { .. }));
        assert!(!intent.undo().is_empty());
        assert!(intent.cut_updates().values().any(|cut| !cut.sources.is_empty()));
        (topic, seed, cache, intent)
    }

    async fn injected_sync(
        node: &Node, secret: [u8; 32], key: DeviceKey, cache: Syncer, changes: Rc<RefCell<Vec<Change>>>,
    ) -> (GossipTreeSync, futures_channel::mpsc::UnboundedSender<Event>) {
        let topic = riftpipe_core::crypto::topic_from_secret(&secret);
        let mesh = node.join(secret, None, &[]).await.unwrap();
        let inbox = super::super::tests::inject_mesh_events(topic);
        let sync = GossipTreeSync::new(mesh, cache, Rc::new(move |change| changes.borrow_mut().push(change)), Auth::new(key, topic));
        (sync, inbox)
    }

    async fn wait_until(mut condition: impl FnMut() -> bool) {
        let work = async {
            while !condition() {
                TimeoutFuture::new(0).await;
            }
        };
        assert!(matches!(futures_util::future::select(Box::pin(work), TimeoutFuture::new(5_000)).await,
            futures_util::future::Either::Left(_)), "condition not reached");
    }

    async fn inject_new_board_write(secret: [u8; 32], inbox: &mpsc::UnboundedSender<Event>, changes: &RefCell<Vec<Change>>) {
        let topic = riftpipe_core::crypto::topic_from_secret(&secret);
        let mut peer = Syncer::new("new topic peer");
        peer.local_text("new.md", "new board").unwrap();
        for message in peer.current_path_reply("new.md") {
            super::super::tests::inject_message(inbox, &secret, SecretKey::generate().public(), MeshMsg::Sync(message));
        }
        wait_until(|| !changes.borrow().is_empty()).await;
        assert_eq!(&*changes.borrow(), &[Change::Write { path: "new.md".into(), bytes: b"new board".to_vec() }]);
        assert_eq!(opfs::read_text_path_checked(&topic, "new.md").await, Lookup::Found("new board".into()));
        assert_eq!(opfs::read_record_checked(&topic, CARD).await, Lookup::Missing);
    }

    struct RecoveryEffects {
        wakes: Rc<Cell<usize>>,
        catch_up: Rc<Cell<usize>>,
        _sibling: recovery::WakeListener,
        _events: Vec<WindowListener>,
    }

    impl RecoveryEffects {
        fn watch(topic: [u8; 32]) -> Self {
            let wakes = Rc::new(Cell::new(0));
            let seen = wakes.clone();
            let sibling = recovery::WakeListener::for_sibling_tab(topic, move || seen.set(seen.get() + 1)).unwrap();
            let catch_up = Rc::new(Cell::new(0));
            let events = ["riftpipe:mesh-catch-up-held", "riftpipe:mesh-catch-up-released", "riftpipe:mesh-caught-up"]
                .into_iter().map(|event| {
                    let seen = catch_up.clone();
                    let topic = hex32(&topic);
                    WindowListener::add(event, move |ev| {
                        if ev.dyn_into::<web_sys::CustomEvent>().unwrap().detail().as_string().as_deref() == Some(topic.as_str()) {
                            seen.set(seen.get() + 1);
                        }
                    }).unwrap()
                }).collect();
            Self { wakes, catch_up, _sibling: sibling, _events: events }
        }

        fn assert_quiet(&self) {
            assert_eq!(self.wakes.get(), 0, "old topic woke sibling tabs");
            assert_eq!(self.catch_up.get(), 0, "old topic emitted catch-up status");
        }
    }

    #[wasm_bindgen_test]
    async fn recovery_web_off_loop_switch_discards_pending_retry() {
        let node = Node::bind(SecretKey::generate()).await.unwrap();
        let old_secret = generate_secret();
        let topic = riftpipe_core::crypto::topic_from_secret(&old_secret);
        opfs::write_text_path_checked(&topic, CARD, OLD).await.unwrap();
        let (entered, release) = pause_retry_at(topic, RetryPause::Discovery);
        let old_changes = Rc::new(RefCell::new(Vec::new()));
        let (old, _inbox) = injected_sync(&node, old_secret, DeviceKey::generate(), Syncer::new("old"), old_changes.clone()).await;
        let old_lane = old.text.clone();
        set_active(old);
        entered.await.unwrap();
        clear_active();
        let effects = RecoveryEffects::watch(topic);
        let new_secret = generate_secret();
        let new_changes = Rc::new(RefCell::new(Vec::new()));
        let (new, inbox) = injected_sync(&node, new_secret, DeviceKey::generate(), Syncer::new("new"), new_changes.clone()).await;
        set_active(new);
        drop(release);
        inject_new_board_write(new_secret, &inbox, &new_changes).await;
        clear_active();
        assert_eq!(old_lane.out.admitted.get(), 0);
        assert!(old_changes.borrow().is_empty());
        assert_eq!(opfs::read_record_checked(&topic, CARD).await, Lookup::Missing);
        effects.assert_quiet();
    }

    #[wasm_bindgen_test]
    async fn recovery_web_dispatcher_eof_fences_granted_retry() {
        let secret = generate_secret();
        let (topic, seed, cache, intent) = ready_intent(secret).await;
        let key = DeviceKey::from_seed(&seed);
        let device = key.id();
        let expected = intent.phase().projection().unwrap().candidate().clone();
        let before = cache.durable(CARD);
        let node = Node::bind(SecretKey::generate()).await.unwrap();
        let (visible, release) = recovery::pause_text_at(topic, CARD, TextBarrier::Visible);
        let changes = Rc::new(RefCell::new(Vec::new()));
        let (sync, inbox) = injected_sync(&node, secret, key, cache, changes.clone()).await;
        sync.text.set_catch_up_held(true);
        visible.await.unwrap();
        let effects = RecoveryEffects::watch(topic);
        let admitted = sync.out.admitted.get();
        drop(inbox);
        wait_until(|| !sync.dispatcher_live.get()).await;
        assert!(sync.text.board_alive());
        drop(release);
        with_recovery_lock(topic, move |lock| async move {
            assert!(!lock.load_or_new(device).await?.text_intents().contains_key(CARD));
            Ok(())
        }).await.unwrap();
        assert_eq!(opfs::read_record_checked(&topic, CARD).await, Lookup::Found(expected));
        assert_eq!(sync.text.sy.borrow().durable(CARD), before);
        assert_eq!(sync.out.admitted.get(), admitted);
        assert!(changes.borrow().is_empty());
        assert!(sync.text.catch_up_held());
        assert!(!sync.recovery_changed.get());
        effects.assert_quiet();
        assert!(sync.text.clone().produce("local.md".into(), TextInput::Save("offline".into())).await.unwrap());
        assert_eq!(opfs::read_text_path_checked(&topic, "local.md").await, Lookup::Found("offline".into()));
        assert_eq!(sync.out.admitted.get(), admitted);
    }

    #[wasm_bindgen_test]
    async fn recovery_web_switch_during_visible_retry_hands_over_exact_intent() {
        use futures_util::future::{select, Either};
        use recovery::pause_text_at;
        let node = Node::bind(SecretKey::generate()).await.unwrap();
        for interrupt in [false, true] {
            let secret = generate_secret();
            let (topic, seed, cache, intent) = ready_intent(secret).await;
            let key = DeviceKey::from_seed(&seed);
            let device = key.id();
            let expected = intent.phase().projection().unwrap().candidate().clone();
            let (discovering, discover) = pause_retry_at(topic, RetryPause::Discovery);
            let (visible, finish) = pause_text_at(topic, CARD, TextBarrier::Visible);
            let name = format!("riftpipe-late-{}", hex32(&topic));
            let (a_granted, a_holds) = oneshot::channel();
            LATE_LOCK_GRANTED.with(|h| assert!(h.replace(Some((name.clone(), a_granted))).is_none()));
            let old_changes = Rc::new(RefCell::new(Vec::new()));
            let (old, _inbox) = injected_sync(&node, secret, DeviceKey::from_seed(&seed), cache, old_changes.clone()).await;
            let old_lane = old.text.clone();
            set_active(old);
            discovering.await.unwrap();
            a_holds.await.unwrap();
            drop(discover);
            visible.await.unwrap();

            let mut waiter = Tab::new(topic, key, Syncer::new("waiting"));
            let (requested, queued) = oneshot::channel();
            let (granted, acquired) = oneshot::channel();
            LATE_LOCK_REQUESTED.with(|h| assert!(h.replace(Some((name.clone(), requested))).is_none()));
            LATE_LOCK_GRANTED.with(|h| assert!(h.replace(Some((name, granted))).is_none()));
            let grant = waiter.start_lease();
            let (done, result) = oneshot::channel();
            wasm_bindgen_futures::spawn_local(async move { let _ = done.send(grant.await); });
            queued.await.unwrap();
            let admitted = old_lane.out.admitted.get();
            clear_active();
            let effects = RecoveryEffects::watch(topic);
            let new_secret = generate_secret();
            let new_changes = Rc::new(RefCell::new(Vec::new()));
            let (new, inbox) = injected_sync(&node, new_secret, DeviceKey::generate(), Syncer::new("new board"), new_changes.clone()).await;
            set_active(new);
            let Either::Right(((), acquired)) = select(acquired, TimeoutFuture::new(100)).await else {
                drop(finish);
                clear_active();
                panic!("B acquired the lifetime lease while A's Visible callback was still parked");
            };
            if interrupt { stop_after(topic, CARD, TextBarrier::Visible); }
            drop(finish);
            acquired.await.unwrap();
            assert_eq!(result.await.unwrap(), Some(LateLockGrant::AfterWait));
            assert!(old_changes.borrow().is_empty());
            assert_ne!(old_lane.sy.borrow().durable(CARD).as_ref(), Some(&expected));
            assert_eq!(old_lane.out.admitted.get(), admitted);
            inject_new_board_write(new_secret, &inbox, &new_changes).await;
            effects.assert_quiet();
            drop(effects);

            let pending = with_recovery_lock(topic, move |lock| async move {
                Ok(lock.load_or_new(device).await?.text_intents().get(CARD).cloned())
            }).await.unwrap();
            if interrupt {
                let pending = pending.expect("B must resume the same Visible intent");
                assert_eq!(pending.id(), intent.id());
                assert!(matches!(pending.phase(), riftpipe_core::recovery::ProjectionPhase::Visible(_)));
                assert_eq!(pending.phase().projection().unwrap().candidate(), &expected);
            } else {
                assert!(pending.is_none(), "the already-started operation must finish");
            }
            assert!(waiter.lane.clone().retry().await);
            assert!(waiter.drain().iter().any(contains_card));
            assert_eq!(opfs::read_record_checked(&topic, CARD).await, Lookup::Found(expected.clone()));
            let ops = match &expected.kind {
                DurableKind::Text { ops } | DurableKind::TextReborn { ops, .. } => ops,
                _ => panic!("expected a text candidate"),
            };
            let mut doc = EgWalkerText::new("check handoff");
            assert!(doc.merge(ops));
            assert!(doc.contains_op_spans(intent.undo()));
            assert!(intent.cut_updates().values().all(|cut| doc.contains_op_spans(&cut.sources)));
            assert_eq!(opfs::read_text_path_checked(&topic, CARD).await, Lookup::Found(doc.content()));
            with_recovery_lock(topic, move |lock| async move {
                assert!(!lock.load_or_new(device).await?.text_intents().contains_key(CARD));
                Ok(())
            }).await.unwrap();
            assert!(!waiter.lane.clone().retry().await);
            assert_eq!(waiter.lane.sy.borrow().durable(CARD), Some(expected));
            clear_active();
        }
    }

    fn contains_card(message: &SyncMsg) -> bool {
        message.path() == Some(CARD)
            || matches!(message, SyncMsg::Hello { versions, lww_versions }
            if versions.iter().any(|(path, _)| path == CARD) || lww_versions.iter().any(|(path, _)| path == CARD))
    }

    #[wasm_bindgen_test]
    async fn recovery_web_rebirth_order_survives_detached_drafts_in_one_tab() {
        let topic = generate_secret();
        let key = DeviceKey::generate();
        let writer = device_gossip_agent(&key);
        let tab = Tab::new(topic, key, Syncer::new(writer.as_str()));
        let mut missed_both = Syncer::new("missed both deletes");
        let mut missed_second = Syncer::new("missed the second delete");
        let contents = |peer: &Syncer| {
            let Some(Change::Write { bytes, .. }) = peer.current_path_write(CARD).change else {
                panic!("peer has no card");
            };
            String::from_utf8(bytes).unwrap()
        };
        let save = |text: &str| {
            tab.lane
                .clone()
                .produce(CARD.into(), TextInput::Save(text.to_owned()))
        };
        assert!(save("original").await.unwrap());
        for message in tab.drain() {
            missed_both.receive(message);
        }
        assert_eq!(contents(&missed_both), "original");

        for (generation, text) in [(1, "first recreation"), (2, "second recreation")] {
            assert!(tab
                .lane
                .clone()
                .produce(CARD.into(), TextInput::Remove)
                .await
                .unwrap());
            assert!(tab
                .drain()
                .iter()
                .any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == CARD)));
            assert!(save(text).await.unwrap());
            let published = tab.drain();
            let root_prefix = format!("{writer}~z{generation:016x}-");
            assert!(
                published.iter().any(|m| matches!(m, SyncMsg::TextDelta {
                path, origin: Some((author, _)), ..
            } if path == CARD && author.starts_with(&root_prefix))),
                "the session generation must precede the random intent suffix"
            );
            for message in published {
                if generation == 2 {
                    let wire = postcard::to_allocvec(&message).unwrap();
                    missed_both.receive(postcard::from_bytes(&wire).unwrap());
                }
                missed_second.receive(message);
            }
            assert_eq!(contents(&missed_second), text);
        }
        assert_eq!(contents(&missed_both), "second recreation");
        assert_eq!(
            opfs::read_text_path_checked(&topic, CARD).await,
            Lookup::Found("second recreation".into())
        );
    }

    #[wasm_bindgen_test]
    async fn recovery_web_restore_keeps_empty_checkout_and_history() {
        let topic = generate_secret();
        let key = DeviceKey::generate();
        let device = key.id();
        let mut receiver = Syncer::new(device_gossip_agent(&key));
        receiver.local_text(CARD, OLD).unwrap();
        let mut peer = Syncer::new("peer");
        peer.receive(delta(&receiver));
        peer.receive(receiver.local_delete(CARD).unwrap());
        peer.local_text(CARD, "recreated\n").unwrap();
        let restore = peer
            .current_path_reply(CARD)
            .into_iter()
            .find(|m| matches!(m, SyncMsg::Restore { .. }))
            .unwrap();
        let tomb = receiver.durable(CARD).unwrap();
        with_recovery_lock(topic, move |lock| async move {
            assert!(lock.read_visible_text(device, CARD).await?.is_none());
            opfs::write_record_checked(&topic, &tomb).await
        })
        .await
        .unwrap();
        let tab = Tab::new(topic, key, receiver);
        stop_after(topic, CARD, TextBarrier::Record);
        tab.event(Some(restore), Publish::None).await;
        assert!(tab.lane.sy.borrow().is_tombstoned(CARD));
        with_recovery_lock(topic, move |lock| async move {
            assert!(lock
                .load_or_new(device)
                .await?
                .text_intents()
                .contains_key(CARD));
            opfs::write_text_path_checked(&topic, CARD, "").await
        })
        .await
        .unwrap();
        tab.lane.clone().retry().await;
        assert!(!tab.lane.sy.borrow().is_tombstoned(CARD));
        assert!(
            tab.changes.borrow().is_empty(),
            "Restore did not install or remove a file"
        );
        let metadata = tab.lane.sy.borrow().durable(CARD).unwrap();
        assert!(
            matches!(&metadata.kind, DurableKind::TextReborn { ops, superseded, .. }
            if ops.is_empty() && !superseded.is_empty())
        );
        assert_eq!(
            opfs::read_text_path_checked(&topic, CARD).await,
            Lookup::Found(String::new())
        );

        assert!(tab
            .lane
            .clone()
            .produce(CARD.into(), TextInput::Remove)
            .await
            .unwrap());
        assert_eq!(
            opfs::read_text_path_checked(&topic, CARD).await,
            Lookup::Missing
        );
        assert!(tab
            .lane
            .clone()
            .produce(CARD.into(), TextInput::Save(String::new()))
            .await
            .unwrap());
        assert_eq!(
            opfs::read_text_path_checked(&topic, CARD).await,
            Lookup::Found(String::new())
        );
        assert_eq!(
            opfs::read_record_checked(&topic, CARD).await,
            Lookup::Found(metadata)
        );
        assert!(tab
            .drain()
            .into_iter()
            .all(|m| !matches!(m, SyncMsg::TextDelta { .. } | SyncMsg::Delete { .. })));
    }

    #[wasm_bindgen_test]
    async fn recovery_web_restore_can_clear_a_tomb_beside_an_empty_file() {
        let topic = generate_secret();
        let key = DeviceKey::generate();
        let mut receiver = Syncer::new(device_gossip_agent(&key));
        receiver.local_text(CARD, OLD).unwrap();
        let SyncMsg::Delete { ids, .. } = receiver.local_delete(CARD).unwrap() else {
            panic!("expected a text tomb");
        };
        let tomb = receiver.durable(CARD).unwrap();
        with_recovery_lock(topic, move |_| async move {
            opfs::write_record_checked(&topic, &tomb).await?;
            opfs::write_text_path_checked(&topic, CARD, "").await
        })
        .await
        .unwrap();
        let tab = Tab::new(topic, key, receiver);
        tab.event(
            Some(SyncMsg::Restore {
                path: CARD.into(),
                ids,
            }),
            Publish::None,
        )
        .await;
        assert!(
            !tab.lane.sy.borrow().is_tombstoned(CARD),
            "a checked empty checkout must not block a valid metadata-only Restore"
        );
        assert!(
            tab.changes.borrow().is_empty(),
            "Restore must not project the file"
        );
        assert!(matches!(opfs::read_record_checked(&topic, CARD).await,
            Lookup::Found(record) if matches!(&record.kind, DurableKind::TextReborn { ops, .. } if ops.is_empty())));
        assert_eq!(
            opfs::read_text_path_checked(&topic, CARD).await,
            Lookup::Found(String::new())
        );
    }

    #[wasm_bindgen_test]
    async fn recovery_web_takeover_missing_vs_error() {
        for fault in [false, true] {
            let (topic, seed, cache, incoming) = fixture(false, true).await;
            let mut original = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
            original.hold_lease().await;
            stop_after(topic, CARD, TextBarrier::Planned);
            original.event(Some(incoming), Publish::None).await;
            assert!(original.drain().is_empty() && original.changes.borrow().is_empty());
            assert_eq!(
                opfs::read_record_checked(&topic, CARD).await,
                Lookup::Missing
            );
            let device = DeviceKey::from_seed(&seed).id();
            let expected = with_recovery_lock(topic, move |lock| async move {
                let state = lock.load_or_new(device).await?;
                let intent = &state.text_intents()[CARD];
                assert!(!intent.undo().is_empty());
                Ok(intent.initial().clone())
            })
            .await
            .unwrap();
            drop(original);
            let waiter = Tab::new(topic, DeviceKey::from_seed(&seed), Syncer::new("waiting"));
            if fault {
                inject_recovery_io(topic, CARD, RecoveryIo::ReadRecord);
                waiter.lane.clone().retry().await;
                assert_eq!(
                    opfs::read_record_checked(&topic, CARD).await,
                    Lookup::Missing
                );
                assert_eq!(
                    opfs::read_text_path_checked(&topic, CARD).await,
                    Lookup::Missing
                );
                assert!(!waiter.drain().iter().any(contains_card));
            }
            waiter.lane.clone().retry().await;
            assert_eq!(
                opfs::read_record_checked(&topic, CARD).await,
                Lookup::Found(expected.clone())
            );
            assert_eq!(waiter.lane.sy.borrow().durable(CARD), Some(expected));
            assert!(waiter.drain().iter().any(contains_card));
        }
    }

    #[wasm_bindgen_test]
    async fn recovery_web_takes_over_when_lifetime_lock_holder_closes() {
        use js_sys::{Array, Function, Promise};
        use wasm_bindgen::{JsCast, JsValue};
        use wasm_bindgen_futures::JsFuture;
        let (topic, seed, cache, incoming) = fixture(false, true).await;
        let device = DeviceKey::from_seed(&seed).id();
        let name = format!("riftpipe-late-{}", hex32(&topic));
        let make_holder = Function::new_with_args(
            "name",
            r#"
            const frame = document.createElement('iframe');
            document.body.append(frame);
            const acquire = frame.contentWindow.eval(`name => new Promise(held => {
                navigator.locks.request(name, () => {
                    held();
                    return new Promise(() => {});
                }).catch(() => {});
            })`);
            return [frame, acquire(name)];
        "#,
        );
        let holder: Array = make_holder
            .call1(&JsValue::NULL, &name.clone().into())
            .unwrap()
            .dyn_into()
            .unwrap();
        JsFuture::from(Promise::resolve(&holder.get(1)))
            .await
            .unwrap();
        let frame = holder.get(0);

        let writer = cache.agent().to_owned();
        stop_after(topic, CARD, TextBarrier::Planned);
        let expected = with_recovery_lock(topic, move |lock| async move {
            assert!(matches!(
                lock.resume_text_locked(
                    device,
                    &writer,
                    CARD,
                    TextInput::Admitted {
                        message: incoming,
                        defer_conflicts: false,
                        resync_cache: None,
                    },
                    true,
                    &SessionRebirths::default(),
                )
                .await,
                TextOutcome::Blocked(_)
            ));
            let pending = lock.load_or_new(device).await?;
            assert!(!pending.text_intents()[CARD].undo().is_empty());
            Ok(pending.text_intents()[CARD].initial().clone())
        })
        .await
        .unwrap();
        assert_eq!(
            opfs::read_record_checked(&topic, CARD).await,
            Lookup::Missing
        );

        let (requested, queued) = futures_channel::oneshot::channel();
        LATE_LOCK_REQUESTED.with(|listener| listener.replace(Some((name, requested))));
        let close = async {
            queued.await.unwrap();
            // No release callback: tearing down the browsing context releases its lifetime lock.
            Function::new_with_args("frame", "frame.remove()")
                .call1(&JsValue::NULL, &frame)
                .unwrap();
        };
        let mut waiter = Tab::new(topic, DeviceKey::from_seed(&seed), Syncer::new("waiting"));
        let (grant, ()) = futures_util::join!(waiter.start_lease(), close);
        assert_eq!(grant, Some(LateLockGrant::AfterWait));
        waiter.lane.clone().retry().await;
        assert_eq!(
            opfs::read_record_checked(&topic, CARD).await,
            Lookup::Found(expected)
        );
        assert!(waiter.drain().iter().any(contains_card));
    }

    #[wasm_bindgen_test]
    async fn recovery_web_read_masks_an_uninstalled_empty_create() {
        let (topic, seed, cache, incoming) = fixture(false, true).await;
        let old = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
        stop_after(topic, CARD, TextBarrier::Ready);
        old.event(Some(incoming), Publish::None).await;
        let id = DeviceKey::from_seed(&seed).id();
        with_recovery_lock(topic, move |lock| async move {
            // Simulate createWritable's file handle surviving without close().
            opfs::write_text_path_checked(&topic, CARD, "").await?;
            assert_eq!(lock.read_visible_text(id, CARD).await?, None);
            Ok(())
        })
        .await
        .unwrap();
        old.lane.clone().retry().await;
        with_recovery_lock(topic, move |lock| async move {
            assert!(lock
                .read_visible_text(id, CARD)
                .await?
                .is_some_and(|text| !text.is_empty()));
            Ok(())
        })
        .await
        .unwrap();
    }

    #[wasm_bindgen_test]
    async fn recovery_web_file_failure_keeps_teammate_text() {
        let (topic, seed, cache, incoming) = fixture(false, false).await;
        let mut original = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
        original.hold_lease().await;
        inject_recovery_io(topic, CARD, RecoveryIo::WriteText);
        original.event(Some(incoming), Publish::None).await;
        assert_eq!(
            opfs::read_text_path_checked(&topic, CARD).await,
            Lookup::Found(OLD.into())
        );
        assert!(!original.drain().iter().any(contains_card));
        assert!(original.changes.borrow().is_empty());
        let other = Tab::new(topic, DeviceKey::from_seed(&seed), Syncer::new("sibling"));
        assert!(other
            .lane
            .clone()
            .produce(
                CARD.into(),
                TextInput::Save("hello world\nmy work\n".into())
            )
            .await
            .unwrap());
        assert!(!other.drain().iter().any(contains_card));
        drop(original);
        other.lane.clone().retry().await;
        let Lookup::Found(text) = opfs::read_text_path_checked(&topic, CARD).await else {
            panic!("installed file")
        };
        assert!(text.contains("teammate") && text.contains("my work"));
        assert_eq!(text.matches("hello").count(), 1);
        assert!(other.drain().iter().any(contains_card));
    }

    #[wasm_bindgen_test]
    async fn recovery_web_save_precedes_released_content() {
        let (topic, seed, cache, incoming) = fixture(false, false).await;
        let mut tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
        tab.hold_lease().await;
        stop_after(topic, CARD, TextBarrier::Ready);
        let replay = postcard::from_bytes(&postcard::to_allocvec(&incoming).unwrap()).unwrap();
        tab.event(Some(replay), Publish::None).await;
        assert_eq!(
            opfs::read_text_path_checked(&topic, CARD).await,
            Lookup::Found(OLD.into())
        );
        let lane = tab.lane.clone();
        with_recovery_lock(topic, move |lock| async move {
            let released = Accepted {
                apply: vec![incoming],
                ..Accepted::default()
            };
            assert_eq!(
                lane.produce_locked(
                    &lock,
                    CARD,
                    TextInput::Save(format!("{OLD}my work\n")),
                    released,
                    &mut Vec::new(),
                    lane.pin_late_lease().as_ref(),
                )
                .await?,
                PathOutcome::Saved(true),
            );
            Ok(())
        })
        .await
        .unwrap();
        tab.lane.clone().retry().await;
        let Lookup::Found(text) = opfs::read_text_path_checked(&topic, CARD).await else {
            panic!("installed file")
        };
        assert!(
            text.contains("teammate") && text.contains("my work"),
            "a save must keep the text released after the checkout the user saw: {text}"
        );
    }

    #[wasm_bindgen_test]
    async fn recovery_web_redo_reconciles_new_revoke_cut() {
        let (topic, seed, cache, incoming) = fixture(false, false).await;
        let device = DeviceKey::from_seed(&seed).id();
        let cut = with_recovery_lock(topic, move |lock| async move {
            lock.update(device, move |s| {
                let (&target, active) = s.cuts().first_key_value().unwrap();
                let cut = active.cut.clone();
                assert!(s.drop_cut(&target, active.revoke_id));
                Ok(cut)
            })
            .await
        })
        .await
        .unwrap();
        let mut tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
        tab.hold_lease().await;
        stop_after(topic, CARD, TextBarrier::Ready);
        tab.event(Some(incoming), Publish::None).await;
        assert!(!tab.drain().iter().any(contains_card));
        with_recovery_lock(topic, move |lock| async move {
            lock.update(device, move |s| {
                let revoke =
                    RevokeIntent::new(DeviceKey::from_seed(&seed).revoke(cut.device, [3; 16]), cut);
                let id = revoke.id;
                s.prepare_revoke(revoke, &TrustLog::new())
                    .map_err(storage_error)?;
                s.finish_revoke(id).map_err(storage_error)
            })
            .await
        })
        .await
        .unwrap();
        let other = Tab::new(topic, DeviceKey::from_seed(&seed), Syncer::new("sibling"));
        let (result, deliveries, pending, repeated, repeated_deliveries) = with_recovery_lock(topic, {
            let lane = other.lane.clone();
            move |lock| async move {
                let mut deliveries = Vec::new();
                let result = lane.path_locked(&lock, CARD, TextInput::Retry, &mut deliveries, LaneOwner::Dispatcher, None).await;
                let pending = lock.load_or_new(device).await?.text_intents().contains_key(CARD);
                let mut repeated_deliveries = Vec::new();
                let repeated = lane.path_locked(&lock, CARD, TextInput::Retry, &mut repeated_deliveries, LaneOwner::Dispatcher, None).await;
                Ok((result, deliveries, pending, repeated, repeated_deliveries))
            }
        }).await.unwrap();
        assert!(matches!(deliveries.as_slice(), [Delivery::WakeCompensator]),
            "blocked redo must schedule a sibling wake");
        assert_eq!(result.unwrap(), PathOutcome::AwaitingCompensator);
        assert!(pending, "waiting must preserve the original journal intent");
        assert_eq!(repeated.unwrap(), PathOutcome::AwaitingCompensator);
        assert!(repeated_deliveries.is_empty(), "waiting tabs must not wake each other in a loop");
        let (send, wake) = futures_channel::oneshot::channel();
        let mut send = Some(send);
        let _listener = recovery::WakeListener::for_sibling_tab(topic, move || {
            if let Some(send) = send.take() { let _ = send.send(()); }
        }).unwrap();
        other.lane.notify(LaneOwner::Dispatcher, deliveries);
        wake.await.unwrap();
        assert!(!other.drain().iter().any(contains_card));
        tab.lane.clone().retry().await;
        let mut sent_text = false;
        for msg in tab.drain() {
            if let SyncMsg::TextDelta { ops, .. } = msg {
                let mut doc = EgWalkerText::new("reader");
                assert!(doc.merge(&ops));
                assert!(
                    doc.content().contains("hello"),
                    "redo published text beyond the newly active revoke cutoff"
                );
                sent_text = true;
            }
        }
        assert!(sent_text, "corrected text must eventually publish");
    }

    #[wasm_bindgen_test]
    async fn recovery_web_visible_remove_finishes_before_deleting() {
        let (topic, seed, cache, incoming) = fixture(false, false).await;
        let mut tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
        tab.hold_lease().await;
        stop_after(topic, CARD, TextBarrier::Visible);
        tab.event(Some(incoming), Publish::None).await;
        let installed = opfs::read_text_path_checked(&topic, CARD).await;
        assert!(matches!(installed, Lookup::Found(_)));
        let lane = tab.lane.clone();
        let result = with_recovery_lock(topic, move |lock| async move {
            crate::recovery::abort_next_write(topic);
            Ok(lane.path_locked(&lock, CARD, TextInput::Remove, &mut Vec::new(), LaneOwner::Board, lane.pin_late_lease().as_ref()).await)
        }).await.unwrap();
        assert!(result.is_err());
        assert_eq!(opfs::read_text_path_checked(&topic, CARD).await, installed,
            "a failed Visible finish must not delete the installed file");
        assert!(!tab.drain().iter().any(contains_card));
        inject_recovery_io(topic, CARD, RecoveryIo::RemoveText);
        assert!(tab.lane.clone().produce(CARD.into(), TextInput::Remove).await.is_err());
        assert_eq!(opfs::read_text_path_checked(&topic, CARD).await, installed);
        assert!(matches!(opfs::read_record_checked(&topic, CARD).await,
            Lookup::Found(DurablePath { kind: DurableKind::Deleted { .. }, .. })),
            "the removal must write a tombstone before trying to delete the checkout");
        tab.lane.clone().retry().await;
        assert_eq!(opfs::read_text_path_checked(&topic, CARD).await, Lookup::Missing);
        assert!(tab.lane.sy.borrow().is_tombstoned(CARD));
    }

    #[wasm_bindgen_test]
    async fn recovery_web_visible_finish_rescans_saved_text_before_publish() {
        let (topic, seed, cache, incoming) = fixture(false, false).await;
        let mut tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
        tab.hold_lease().await;
        stop_after(topic, CARD, TextBarrier::Visible);
        tab.event(Some(incoming), Publish::None).await;
        let Lookup::Found(installed) = opfs::read_text_path_checked(&topic, CARD).await else {
            panic!("installed checkout");
        };
        let saved = format!("{installed}my work\n");
        assert!(tab.lane.clone().produce(CARD.into(), TextInput::Save(saved.clone())).await.unwrap());
        assert!(!tab.drain().iter().any(contains_card));
        tab.lane.clone().retry().await;
        let mut sent = false;
        for msg in tab.drain() {
            if let SyncMsg::TextDelta { ops, .. } = msg {
                let mut doc = EgWalkerText::new("reader");
                assert!(doc.merge(&ops));
                assert_eq!(doc.content(), saved, "the first published record must include the Visible save");
                sent = true;
            }
        }
        assert!(sent, "recovery must publish without waiting for another tick");
    }

    #[wasm_bindgen_test]
    async fn recovery_web_pending_remove_blocks_incomplete_recreate() {
        let (topic, seed, cache, incoming) = fixture(false, false).await;
        let tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
        stop_after(topic, CARD, TextBarrier::Staged);
        tab.event(Some(incoming), Publish::None).await;
        assert!(tab
            .lane
            .clone()
            .produce(CARD.into(), TextInput::Remove)
            .await
            .unwrap());
        inject_recovery_io(topic, CARD, RecoveryIo::WriteText);
        assert!(tab
            .lane
            .clone()
            .produce(CARD.into(), TextInput::Save(OLD.into()))
            .await
            .is_err());
        assert_eq!(
            opfs::read_text_path_checked(&topic, CARD).await,
            Lookup::Missing,
            "a failed recreate must not turn acknowledged absence into an empty checkout"
        );
        // The failed save never opened a writable stream.
        assert!(opfs::write_text_path_checked(&topic, CARD, OLD)
            .await
            .is_err());
    }

    #[wasm_bindgen_test]
    async fn recovery_web_catchup_checks_current_record() {
        let (topic, seed, cache, _) = fixture(false, false).await;
        let next = "fresh sibling state\n";
        let key = DeviceKey::from_seed(&seed);
        let mut changed = Syncer::new(cache.agent());
        changed
            .import_committed_text(&cache.durable(CARD).unwrap())
            .unwrap();
        changed.local_text(CARD, next);
        let fresh = changed.durable(CARD).unwrap();
        let tab = Tab::new(topic, key, cache);
        with_recovery_lock(topic, move |_| async move {
            opfs::write_record_checked(&topic, &fresh).await?;
            opfs::write_text_path_checked(&topic, CARD, next).await
        })
        .await
        .unwrap();
        tab.event(
            Some(SyncMsg::Resync { path: CARD.into() }),
            Publish::Hello(Scope::Swarm),
        )
        .await;
        assert!(
            !tab.drain().iter().any(contains_card),
            "catch-up must not sign stale cached text after a sibling commit"
        );
        tab.lane.clone().retry().await;
        assert!(
            tab.drain().iter().any(contains_card),
            "fresh checked state must become publishable"
        );
    }

    #[wasm_bindgen_test]
    async fn recovery_web_detached_resync_budget_parks_path() {
        let topic = generate_secret();
        let tab = Tab::new(topic, DeviceKey::generate(), Syncer::new("receiver"));
        let mut source = EgWalkerText::new("source");
        source.edit_to("first\n");
        let before = source.version();
        source.edit_to("first\nsecond\n");
        let gap = SyncMsg::TextDelta {
            path: CARD.into(),
            ops: source.encode_delta(&before),
            vv: source.version_vector(),
            origin: source.origin(),
        };
        let gap = postcard::to_allocvec(&gap).unwrap();
        let mut requests = 0;
        for _ in 0..12 {
            tab.event(Some(postcard::from_bytes(&gap).unwrap()), Publish::None)
                .await;
            requests += tab
                .drain()
                .into_iter()
                .filter(|msg| matches!(msg, SyncMsg::Resync { path } if path == CARD))
                .count();
        }
        assert_eq!(
            requests, 3,
            "detached retries must not renew a path's resync budget"
        );
        assert_eq!(tab.lane.sy.borrow().parked_paths(), vec![CARD]);
        assert!(tab.lane.sy.borrow().durable(CARD).is_none());
    }

    #[wasm_bindgen_test]
    async fn recovery_web_review_board_switch_releases_compensator() {
        let secret = generate_secret();
        let topic = riftpipe_core::crypto::topic_from_secret(&secret);
        let (_, seed, cache, incoming) = fixture_on(topic, false, false).await;
        let key = DeviceKey::from_seed(&seed);
        let device = key.id();
        let target = with_recovery_lock(topic, move |lock| async move {
            lock.update(device, move |state| {
                let (&target, cut) = state.cuts().first_key_value().unwrap();
                assert!(state.drop_cut(&target, cut.revoke_id));
                Ok(target)
            })
            .await
        })
        .await
        .unwrap();
        let node = Node::bind(SecretKey::generate()).await.unwrap();
        let mesh = node.join(secret, None, &[]).await.unwrap();
        let (granted, held) = futures_channel::oneshot::channel();
        let name = format!("riftpipe-late-{}", hex32(&topic));
        LATE_LOCK_GRANTED.with(|hook| hook.replace(Some((name.clone(), granted))));
        let a = GossipTreeSync::new(mesh, cache, Rc::new(|_| {}), Auth::new(key, topic));
        let lane = a.text.clone();
        set_active(a);
        held.await.unwrap();

        let mut b = Tab::new(topic, DeviceKey::from_seed(&seed), Syncer::new("waiting"));
        let (requested, queued) = futures_channel::oneshot::channel();
        LATE_LOCK_REQUESTED.with(|hook| hook.replace(Some((name, requested))));
        let (ready, prepared) = futures_channel::oneshot::channel();
        let (switched, finish) = futures_channel::oneshot::channel();
        let prepare = with_recovery_lock(topic, move |lock| async move {
            stop_after(topic, CARD, TextBarrier::Ready);
            let stopped = lane
                .path_locked(
                    &lock,
                    CARD,
                    TextInput::Admitted {
                        message: incoming,
                        defer_conflicts: false,
                        resync_cache: Some(lane.sy.clone()),
                    },
                    &mut Vec::new(),
                    LaneOwner::Dispatcher,
                    lane.pin_late_lease().as_ref(),
                )
                .await
                .is_err();
            let pending = lock
                .load_or_new(device)
                .await?
                .text_intents()
                .contains_key(CARD);
            let _ = ready.send(stopped && pending);
            // Keep A's periodic retry out until the test has switched boards.
            // This waits on test teardown, not on B's compensator acquisition.
            let _ = finish.await;
            Ok(())
        });
        let switch = async {
            queued.await.unwrap();
            let pending = prepared.await;
            clear_active(); // Switch boards without closing the page.
            opfs::set_active_board(generate_secret());
            let _ = switched.send(());
            pending
        };
        let (grant, pending, prepared) = futures_util::join!(b.start_lease(), switch, prepare);
        prepared.unwrap();
        assert_eq!(
            pending,
            Ok(true),
            "A must leave a journaled transaction behind"
        );
        assert_eq!(
            grant,
            Some(LateLockGrant::AfterWait),
            "a live waiter must be able to compensate the departed board"
        );
        for action in [
            TrustAction::Claim,
            TrustAction::Grant(target),
            TrustAction::Revoke(target),
        ] {
            assert!(
                b.lane
                    .clone()
                    .process(LaneOwner::Board, action, None, None, Publish::None)
                    .await
                    .unwrap()
                    .0
            );
        }
        b.lane.clone().retry().await;
        let Lookup::Found(text) = opfs::read_text_path_checked(&topic, CARD).await else {
            panic!("redo never installed")
        };
        assert!(
            text.contains("hello") && text.contains("teammate"),
            "B's redo must compensate the new cut: {text}"
        );
        with_recovery_lock(topic, move |lock| async move {
            let state = lock.load_or_new(device).await?;
            assert!(state.cuts().contains_key(&target));
            assert!(!state.text_intents().contains_key(CARD));
            Ok(())
        })
        .await
        .unwrap();
    }

    #[wasm_bindgen_test]
    async fn recovery_web_review_resync_budget_follows_checked_record() {
        let (topic, seed, cache, _) = fixture(false, false).await;
        let old = cache.durable(CARD).unwrap();
        let DurableKind::Text { ops } = &old.kind else {
            panic!("live text fixture")
        };
        let mut source = EgWalkerText::new("sibling");
        assert!(source.merge(ops));
        source.edit_to("checked sibling\n");
        let mut sibling = Syncer::new("sibling");
        sibling.receive(SyncMsg::TextDelta {
            path: CARD.into(),
            ops: source.encode_full(),
            vv: source.version_vector(),
            origin: source.origin(),
        });
        let newer = sibling.durable(CARD).unwrap();
        with_recovery_lock(topic, move |_| async move {
            opfs::write_record_checked(&topic, &newer).await?;
            opfs::write_text_path_checked(&topic, CARD, "checked sibling\n").await
        })
        .await
        .unwrap();
        source.edit_to("unseen dependency\n");
        let before = source.version();
        source.edit_to("dependent delta\n");
        let gap = postcard::to_allocvec(&SyncMsg::TextDelta {
            path: CARD.into(),
            ops: source.encode_delta(&before),
            vv: source.version_vector(),
            origin: source.origin(),
        })
        .unwrap();
        let tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
        for expected in [1, 0] {
            tab.event(Some(postcard::from_bytes(&gap).unwrap()), Publish::None)
                .await;
            assert_eq!(
                tab.drain()
                    .iter()
                    .filter(|msg| matches!(msg, SyncMsg::Resync { path } if path == CARD))
                    .count(),
                expected,
                "refreshing the checked record must not renew the first Resync"
            );
        }
    }

    #[wasm_bindgen_test]
    async fn recovery_web_review_resync_checks_only_its_path() {
        const OTHER: &str = "other.md";
        let (topic, seed, mut cache, _) = fixture(false, false).await;
        cache.local_text(OTHER, "unrelated\n").unwrap();
        let unrelated = cache.durable(OTHER).unwrap();
        with_recovery_lock(topic, move |_| async move {
            opfs::write_record_checked(&topic, &unrelated).await
        })
        .await
        .unwrap();
        let tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
        inject_recovery_io(topic, OTHER, RecoveryIo::ReadRecord);
        tab.event(Some(SyncMsg::Resync { path: CARD.into() }), Publish::None)
            .await;
        assert!(tab.drain().iter().any(contains_card));
        assert!(
            matches!(
                opfs::read_record_checked(&topic, OTHER).await,
                Lookup::Unreadable(_)
            ),
            "one-path Resync must not read an unrelated canonical record"
        );
        inject_recovery_io(topic, OTHER, RecoveryIo::ReadRecord);
        tab.event(None, Publish::Hello(Scope::Swarm)).await;
        assert!(
            matches!(
                opfs::read_record_checked(&topic, OTHER).await,
                Lookup::Found(_)
            ),
            "full Hello must still check unrelated canonical records"
        );
    }

    #[wasm_bindgen_test]
    async fn recovery_web_host_catch_up_refuses_a_path_held_after_comparison() {
        async fn writer_hello(lane: Rc<MeshText>) -> Vec<DirectHello> {
            with_recovery_lock(lane.topic, move |lock| async move {
                let hello = lane.sy.borrow().hello();
                let writer = Accepted { apply: vec![hello], ..Default::default() };
                lane.apply_locked(&lock, writer, Some([22; 32]), &mut Vec::new(), LaneOwner::Dispatcher, None).await
            }).await.unwrap()
        }

        let (topic, seed, cache, incoming) = fixture(true, false).await;
        let mut tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
        tab.hold_lease().await;
        let mut hellos = writer_hello(tab.lane.clone()).await;
        let Some(DirectHello::Writer { comparison: Some(_), inventory }) = hellos.pop() else {
            panic!("a committed checkout can confirm the direct host digest");
        };
        let inventory = Rc::new(inventory);
        let generation = tab.lane.sy.borrow().generation();
        tab.lane.host_hello.replace(Some(inventory.clone()));

        inject_recovery_io(topic, CARD, RecoveryIo::WriteRecord);
        tab.event(Some(incoming), Publish::None).await;
        assert_eq!(tab.lane.sy.borrow().generation(), generation, "the held draft is not published");
        assert_eq!(tab.lane.clone().confirm_host_catch_up(inventory, generation).await, CatchUp::Held,
            "the old comparison cannot confirm while the path is held");

        let mut hellos = writer_hello(tab.lane.clone()).await;
        let Some(DirectHello::Writer { comparison: None, inventory }) = hellos.pop() else {
            panic!("a held path must prevent host comparison");
        };
        assert!(inventory.path().is_none() && contains_card(&inventory), "retain the unfiltered host inventory");
        tab.lane.remember_host_hello(inventory, None);
        assert!(tab.lane.catch_up_held() && !tab.lane.caught_up());

        let (send, caught_up) = futures_channel::oneshot::channel();
        let mut send = Some(send);
        let topic_hex = hex32(&topic);
        let _listener = WindowListener::add("riftpipe:mesh-caught-up", move |e| {
            let detail = e.dyn_into::<web_sys::CustomEvent>().unwrap().detail();
            if detail.as_string().as_deref() == Some(topic_hex.as_str()) {
                if let Some(send) = send.take() { let _ = send.send(()); }
            }
        }).unwrap();
        tab.lane.clone().retry().await;
        caught_up.await.unwrap();
        assert!(tab.lane.caught_up() && !tab.lane.catch_up_held(),
            "a released path must not wait for another host Hello");
    }
    #[wasm_bindgen_test]
    async fn recovery_web_equal_bytes_wait_for_ops() {
        let (topic, seed, cache, incoming) = fixture(true, false).await;
        let old = cache.durable(CARD).unwrap();
        let mut tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
        tab.hold_lease().await;
        inject_recovery_io(topic, CARD, RecoveryIo::WriteRecord);
        tab.event(Some(incoming), Publish::None).await;
        tab.event(None, Publish::Neighbor([1; 32])).await;
        tab.event(None, Publish::Hello(Scope::Swarm)).await;
        tab.event(Some(SyncMsg::Resync { path: CARD.into() }), Publish::None)
            .await;
        tab.event(
            Some(SyncMsg::Hello {
                versions: Vec::new(),
                lww_versions: Vec::new(),
            }),
            Publish::None,
        )
        .await;
        with_recovery_lock(topic, {
            let lane = tab.lane.clone();
            move |lock| async move {
                let reader = Accepted {
                    read_only: vec![
                        SyncMsg::Resync { path: CARD.into() },
                        SyncMsg::Hello {
                            versions: Vec::new(),
                            lww_versions: Vec::new(),
                        },
                    ],
                    ..Default::default()
                };
                lane.apply_locked(&lock, reader, Some([22; 32]), &mut Vec::new(), LaneOwner::Dispatcher, None)
                    .await?;
                Ok(())
            }
        })
        .await
        .unwrap();
        assert!(!tab.drain().iter().any(contains_card));
        assert_eq!(
            opfs::read_record_checked(&topic, CARD).await,
            Lookup::Found(old)
        );
        let device = DeviceKey::from_seed(&seed).id();
        let spans = with_recovery_lock(topic, move |lock| async move {
            let state = lock.load_or_new(device).await?;
            Ok(state.text_intents()[CARD]
                .cut_updates()
                .values()
                .flat_map(|u| u.sources.clone())
                .collect::<Vec<_>>())
        })
        .await
        .unwrap();
        assert!(!spans.is_empty());
        tab.lane.clone().retry().await;
        let Lookup::Found(record) = opfs::read_record_checked(&topic, CARD).await else {
            panic!("installed record")
        };
        let DurableKind::Text { ops } = &record.kind else {
            panic!("expected live text")
        };
        let mut proof = EgWalkerText::new("proof");
        assert!(proof.merge(ops) && proof.contains_op_spans(&spans));
        assert_eq!(
            proof.content(),
            OLD,
            "equivalent bytes still required the exact source ops"
        );
        assert_eq!(record, tab.lane.sy.borrow().durable(CARD).unwrap());
        assert!(tab.drain().iter().any(contains_card));
    }
}
