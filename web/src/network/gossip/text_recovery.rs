//! The mesh's text lane: only checked, finished records enter the publishing Syncer.

use super::*;
use crate::{
    perf,
    storage::opfs,
    sync::recovery::{self, SessionRebirths, TextOutcome},
};
use riftpipe_core::sync::{is_text_path, is_wal_path, Change, DurablePath, HelloCmp};
use std::{cell::Cell, collections::BTreeSet};

pub(super) enum DirectHello {
    /// `comparison` is against `inventory` less the paths we hold blocked, for anti-entropy:
    /// one held path must not hide that a neighbour is ahead on the rest. `inventory_blocked`:
    /// the inventory names a path we hold blocked, so it can't confirm host catch-up.
    Writer { comparison: Option<HelloCmp>, inventory: SyncMsg, inventory_blocked: bool },
    Reader(HelloCmp),
}

/// Whether a Hello's inventory names any of `paths`.
fn hello_names_any(hello: &SyncMsg, paths: &BTreeSet<String>) -> bool {
    let SyncMsg::Hello { versions, lww_versions } = hello else { return false };
    versions.iter().map(|(path, _)| path).chain(lww_versions.iter().map(|(path, _)| path)).any(|path| paths.contains(path))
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
    /// The sweep still under way, `None` between sweeps.
    sweep: Option<Sweep>,
}

/// What a sweep ([`RetryReason::sweeps`]) has left. A retry checks a batch of paths, so the pending ticks carry a
/// sweep on until it has checked every text path, and run it again if it failed before listing them.
enum Sweep {
    Unlisted,
    Left(BTreeSet<String>),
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

/// Why the text lane's recovery runs [`MeshText::retry`]. Every reason but `Pending` sweeps the board's text paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RetryReason {
    /// The session's first retry.
    Startup,
    /// A sibling tab's recovery wake ([`recovery::WakeListener`]).
    SiblingWake,
    /// A sibling tab changed this board's trust or epoch store (a `storage` event).
    SiblingTrust,
    /// This tab took the compensator lease.
    Lease,
    /// The idle sweep (`RECOVERY_IDLE_SWEEP_MS` in gossip.rs).
    IdleSweep,
    /// The once-a-second tick while something is pending ([`MeshText::retry_pending`]): it retries only the blocked
    /// paths, the journal's intents and the rest of an unfinished sweep.
    Pending,
}

impl RetryReason {
    pub(super) fn sweeps(self) -> bool {
        self != RetryReason::Pending
    }

    /// The `mesh:retry:<reason>` span name.
    fn measure(self) -> &'static str {
        match self {
            RetryReason::Startup => "mesh:retry:startup",
            RetryReason::SiblingWake => "mesh:retry:sibling-wake",
            RetryReason::SiblingTrust => "mesh:retry:sibling-trust",
            RetryReason::Lease => "mesh:retry:lease",
            RetryReason::IdleSweep => "mesh:retry:idle-sweep",
            RetryReason::Pending => "mesh:retry:pending",
        }
    }
}

/// The `mesh:path:<input>` span name: the input [`MeshText::path_locked`] ran for.
fn path_measure(input: &TextInput) -> &'static str {
    match input {
        TextInput::Admitted { .. } => "mesh:path:admitted",
        TextInput::Save(_) => "mesh:path:save",
        TextInput::Remove => "mesh:path:remove",
        TextInput::Scan => "mesh:path:scan",
        TextInput::Retry => "mesh:path:retry",
    }
}

pub(super) struct MeshText {
    topic: [u8; 32],
    sy: Rc<SyncerCell>,
    au: Rc<RefCell<Auth>>,
    session: Weak<()>,
    holds_compensator: Rc<std::cell::Cell<bool>>,
    out: Out,
    on_merged: crate::sync::tree_sync::OnChange,
    work: RefCell<Work>,
    rebirths: SessionRebirths,
    /// This session joined by a link: it bootstrapped off the link's host. Until it has caught up
    /// with the host or another peer holding the board's full auth log, it may not claim.
    joined: bool,
    /// This session's endpoint id, which its `MeshMsg::AuthComplete` names.
    my_id: [u8; 32],
    /// The latest Hello from a peer we catch up to: the link's host, or a peer that sent
    /// `MeshMsg::AuthComplete` (see `CatchUpSource`).
    catch_up_hello: RefCell<Option<Rc<SyncMsg>>>,
    catch_up_held: Cell<bool>,
    caught_up: Cell<bool>,
    /// The last [`MeshText::retry`] left a path held (a durable intent counts).
    held_after_retry: Cell<bool>,
}

#[derive(Debug, PartialEq, Eq)]
enum CatchUp {
    Held,
    Recheck,
    Pending,
    Confirmed,
}

fn warn(e: &JsValue) {
    web_sys::console::warn_1(
        &format!("riftpipe text recovery: {}", recovery::describe_error(e)).into(),
    );
}

impl MeshText {
    // One arg per `MeshText` field being initialized; a params struct would just
    // duplicate the struct it builds.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        topic: [u8; 32],
        sy: Rc<SyncerCell>,
        au: Rc<RefCell<Auth>>,
        session: Weak<()>,
        holds_compensator: Rc<std::cell::Cell<bool>>,
        out: Out,
        on_merged: crate::sync::tree_sync::OnChange,
        rebirths: SessionRebirths,
        joined: bool,
        my_id: [u8; 32],
    ) -> Self {
        Self {
            topic,
            sy,
            au,
            session,
            holds_compensator,
            out,
            on_merged,
            work: RefCell::new(Work::default()),
            rebirths,
            joined,
            my_id,
            catch_up_hello: RefCell::new(None),
            catch_up_held: Cell::new(false),
            caught_up: Cell::new(false),
            held_after_retry: Cell::new(false),
        }
    }

    pub(super) fn topic(&self) -> [u8; 32] {
        self.topic
    }

    pub(super) fn session_alive(&self) -> bool {
        self.session.strong_count() != 0
    }

    /// Whether [`MeshText::retry`] has work beyond the idle sweep: a path held or awaiting a
    /// compensator, an unfinished sweep, or a host catch-up held by one.
    pub(super) fn retry_pending(&self) -> bool {
        let work = self.work.borrow();
        !work.retry.is_empty()
            || !work.awaiting_compensator.is_empty()
            || work.sweep.is_some()
            || self.held_after_retry.get()
            || self.catch_up_held()
    }

    fn lease(&self) -> bool {
        self.holds_compensator.get()
    }

    fn sign(&self, scope: Scope, msg: SyncMsg, blocked: &impl Fn(&str) -> bool) {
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
    ) -> Result<PathOutcome, JsValue> {
        let t = perf::start();
        let kind = path_measure(&input);
        let outcome = self.path_locked_untimed(lock, path, input, notify).await;
        perf::measure("mesh:path", t);
        perf::measure(kind, t);
        outcome
    }

    async fn path_locked_untimed(
        &self,
        lock: &RecoveryLock,
        path: &str,
        input: TextInput,
        notify: &mut Vec<Delivery>,
    ) -> Result<PathOutcome, JsValue> {
        let device = self.au.borrow().my_id();
        let writer = self.sy.borrow().agent().to_owned();
        let local = matches!(input, TextInput::Save(_) | TextInput::Remove);
        let remove = matches!(input, TextInput::Remove);
        let removed = if remove {
            lock.read_visible_text(device, path).await?.is_some()
        } else {
            false
        };
        let was_blocked = self.work.borrow().retry.contains(path);
        let outcome = lock
            .resume_text_locked(device, &writer, path, input, self.lease(), &self.rebirths)
            .await;
        if self.session.strong_count() == 0 {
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
            let rescanned = Box::pin(self.path_locked(lock, path, TextInput::Scan, notify)).await?;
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

    fn notify(&self, deliveries: Vec<Delivery>) {
        for delivery in deliveries {
            if self.session.strong_count() == 0 {
                break;
            }
            match delivery {
                Delivery::Text(change) => (self.on_merged)(change),
                Delivery::WakeCompensator => recovery::wake_siblings(self.topic),
                Delivery::Ordinary { change, record } => {
                    if let Some(change) = change {
                        (self.on_merged)(change);
                    }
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
    ) -> Result<PathOutcome, JsValue> {
        // Refresh released these messages, but the app snapshot still describes
        // the checkout before any of them are applied.
        let saved = self.path_locked(lock, path, input, notify).await;
        if let Err(e) = self.apply_locked(lock, released, None, notify).await {
            warn(&e);
        }
        saved
    }

    pub(super) async fn produce(
        self: Rc<Self>,
        path: String,
        input: TextInput,
    ) -> Result<bool, JsValue> {
        let result = with_recovery_lock(self.topic, {
            let this = self.clone();
            move |lock| async move {
                if this.session.strong_count() == 0 {
                    return Err(storage_error("board session closed"));
                }
                let binding = this.au.borrow().binding;
                let (_, acc) = update_trust_locked(
                    &lock,
                    binding,
                    &this.au,
                    &this.sy,
                    TrustAction::Refresh,
                    &this.session,
                )
                .await?;
                let mut notify = Vec::new();
                let result = this
                    .produce_locked(&lock, &path, input, acc, &mut notify)
                    .await;
                Ok((result, notify))
            }
        })
        .await;
        let saved = match result {
            Ok((saved, notify)) => {
                self.notify(notify);
                saved
            }
            Err(e) => Err(e),
        };
        match saved {
            Ok(PathOutcome::Saved(saved)) => {
                recovery::wake_siblings(self.topic);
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

    async fn current_record_token(&self, lock: &RecoveryLock) -> Result<Option<String>, JsValue> {
        if recovery::older_build_present(&self.topic).await {
            opfs::forget_known_records(&self.topic);
            Ok(None)
        } else {
            lock.record_token().await
        }
    }

    async fn checked_publication_locked(
        &self,
        lock: &RecoveryLock,
    ) -> Result<BTreeSet<String>, JsValue> {
        let t = perf::start();
        let mut blocked = self.blocked_locked(lock).await?;
        let token = self.current_record_token(lock).await?;
        for path in self.cached_text_paths() {
            self.check_cached_path(&path, token.as_deref(), &mut blocked).await;
        }
        perf::measure("mesh:publication", t);
        Ok(blocked)
    }

    /// Hold `path` back from publication unless its cached record is the canonical one. `token` is
    /// the board's record token read in this hold (see [`opfs::read_record_known`]).
    async fn check_cached_path(&self, path: &str, token: Option<&str>, blocked: &mut BTreeSet<String>) {
        if blocked.contains(path) {
            return;
        }
        let Some(cached) = self.sy.borrow().durable(path) else {
            return;
        };
        let t = perf::start();
        let canonical = opfs::read_record_known(&self.topic, path, token).await;
        perf::measure("mesh:check-path", t);
        if !matches!(canonical, Lookup::Found(record) if record == cached) {
            self.work.borrow_mut().retry.insert(path.to_owned());
            blocked.insert(path.to_owned());
        }
    }

    async fn checked_reply_locked(
        &self,
        lock: &RecoveryLock,
        msg: &SyncMsg,
    ) -> Result<BTreeSet<String>, JsValue> {
        match msg {
            SyncMsg::Hello { .. } => self.checked_publication_locked(lock).await,
            SyncMsg::Resync { path } if is_text_path(path) => {
                let mut blocked = self.blocked_locked(lock).await?;
                let token = self.current_record_token(lock).await?;
                self.check_cached_path(path, token.as_deref(), &mut blocked).await;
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
                    _ => None,
                };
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
            let blocked = |p: &str| paths.contains(p);
            let Some(msg) = msg.without_blocked_paths(blocked) else {
                continue;
            };
            comparisons.extend(
                self.sy
                    .borrow()
                    .compare_hello_excluding(&msg, blocked)
                    .filter(|_| direct.is_some())
                    .and_then(|c| c.from_reader(defer))
                    .map(DirectHello::Reader),
            );
            let replies = self.sy.borrow_mut().receive_untrusted_read(msg).replies;
            for reply in replies {
                self.sign(Scope::Swarm, reply, &blocked);
            }
        }
        if acc.send_full_state {
            let paths = self.checked_publication_locked(lock).await?;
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

    /// A claim must wait: this session joined by a link, the board isn't known to be claimed,
    /// and we haven't caught up yet with the link's host or another peer that holds the board's
    /// full auth log (its auth log comes ahead of its Hello; see `CatchUpSource`). A claim made
    /// now would fork this device off a board another device may have claimed.
    pub(super) fn claim_waits_for_catch_up(&self) -> bool {
        let a = self.au.borrow();
        if a.locked() {
            return false;
        }
        if a.binding.creator.is_some() && a.can_claim() {
            return false; // creator or verified delegate bypasses catch-up wait
        }
        self.joined && !self.caught_up()
    }

    pub(super) fn claim_creator_blocked(&self) -> bool {
        let a = self.au.borrow();
        !a.locked() && a.binding.creator.is_some() && !a.can_claim()
    }

    /// This session holds the board's full auth log: it hosts the board, or it caught up with a
    /// peer that does. Only then does it send `MeshMsg::AuthComplete`, so a joiner catches up
    /// through a chain of such peers back to a host, never through a peer that never reached one.
    pub(super) fn holds_full_auth_log(&self) -> bool {
        !self.joined || self.caught_up()
    }

    /// Just caught up: tell the neighbors, which got our neighbor catch-up before we held the full
    /// auth log, that we hold it now — our auth log again, then `MeshMsg::AuthComplete`.
    fn announce_auth_complete(&self) {
        for (scope, message) in auth_catchup(&self.au.borrow(), self.my_id, true) {
            self.out.push(scope, None, &message);
        }
    }

    /// Our answer to a neighbor's `MeshMsg::AuthCompleteRequest`: our auth log, `AuthComplete`, then a
    /// Hello, as in our catch-up for a new neighbor. Nothing unless we would send `AuthComplete` (we
    /// hold the board's full auth log, and the genesis if the board is known to be claimed).
    fn answer_auth_complete_request(&self, blocked: &impl Fn(&str) -> bool) {
        let answer = auth_catchup(&self.au.borrow(), self.my_id, self.holds_full_auth_log());
        if !answer.iter().any(|(_, m)| matches!(m, MeshMsg::AuthComplete { .. })) {
            return;
        }
        for (scope, message) in answer {
            self.out.push(scope, None, &message);
        }
        self.sign(Scope::Swarm, self.sy.borrow().hello(), blocked);
    }

    /// The founder our trust log names (`None`: no genesis applied yet).
    pub(super) fn founder(&self) -> Option<[u8; 32]> {
        self.au.borrow().trust.founder()
    }

    pub(super) fn catch_up_held(&self) -> bool {
        self.catch_up_held.get()
    }

    pub(super) fn forget_catch_up_hello(&self) {
        self.catch_up_hello.take();
    }

    pub(super) fn remember_catch_up_hello(self: &Rc<Self>, inventory: SyncMsg, comparison: Option<HelloCmp>) {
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

    pub(super) fn set_catch_up_held(&self, held: bool) {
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

    async fn confirm_catch_up(self: Rc<Self>, inventory: Rc<SyncMsg>, generation: u64) -> CatchUp {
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
        notify: &mut Vec<Delivery>,
    ) -> Result<(bool, Vec<DirectHello>), JsValue> {
        let (ok, mut acc) = match action {
            Some(action) => {
                let t = perf::start();
                let binding = self.au.borrow().binding;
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
        let t = perf::start();
        let applied = self.apply_locked(lock, acc, direct, notify).await;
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
                Publish::None => unreachable!(),
            }
        }
        Ok((ok, comparisons))
    }

    /// After a lock hold that processed requests: claim, deliver, and tell sibling tabs.
    fn after_processed(&self, notify: Vec<Delivery>, changed: bool) {
        mark_claimed_if_due(&self.au, self.topic);
        self.notify(notify);
        if changed {
            recovery::wake_siblings(self.topic);
        }
    }

    pub(super) async fn process(
        self: Rc<Self>,
        action: TrustAction,
        incoming: Option<MeshMsg>,
        direct: Option<[u8; 32]>,
        publish: Publish,
    ) -> Result<(bool, Vec<DirectHello>), JsValue> {
        let called = perf::start();
        let this = self.clone();
        let (processed, notify, changed) = with_recovery_lock(self.topic, move |lock| async move {
            perf::measure("mesh:lock-wait", called);
            let mut notify = Vec::new();
            let prev = this.sy.borrow().generation();
            let processed = this
                .process_locked(&lock, Some(action), incoming, direct, publish, &mut notify)
                .await?;
            let changed = this.sy.borrow().generation() != prev;
            Ok((processed, notify, changed))
        })
        .await?;
        perf::measure("mesh:process", called);
        self.after_processed(notify, changed);
        Ok(processed)
    }

    /// The receive loop's requests in order, in one lock hold with one trust refresh, until the
    /// hold has lasted [`LANE_HOLD_BUDGET_MS`] or an app read in this tab is waiting for the lock
    /// (at least one request runs). Each result is the Hello
    /// comparisons its message produced, or `Err` where it was dropped; the requests not reached
    /// come back unprocessed, in order.
    pub(super) async fn process_batch(
        self: Rc<Self>,
        requests: Vec<LaneRequest>,
    ) -> (Vec<Result<Vec<DirectHello>, ()>>, Vec<LaneRequest>) {
        let called = perf::start();
        let count = requests.len();
        let this = self.clone();
        let result = with_recovery_lock(self.topic, move |lock| async move {
            perf::measure("mesh:lock-wait", called);
            let held = js_sys::Date::now();
            let mut notify = Vec::new();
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
                    .process_locked(&lock, action, request.incoming, request.direct, request.publish, &mut notify)
                    .await;
                refreshed |= processed.is_ok();
                results.push(processed.map(|(_, comparisons)| comparisons).map_err(|e| warn(&e)));
                if js_sys::Date::now() - held >= LANE_HOLD_BUDGET_MS
                    || recovery::app_read_waiting(&this.topic)
                {
                    break;
                }
            }
            let changed = this.sy.borrow().generation() != prev;
            Ok((results, requests.collect::<Vec<_>>(), notify, changed))
        })
        .await;
        perf::measure("mesh:process-batch", called);
        match result {
            Ok((results, rest, notify, changed)) => {
                self.after_processed(notify, changed);
                (results, rest)
            }
            Err(e) => {
                warn(&e);
                ((0..count).map(|_| Err(())).collect(), Vec::new())
            }
        }
    }

    pub(super) async fn retry(self: Rc<Self>, reason: RetryReason) -> bool {
        let t = perf::start();
        let changed = self.clone().retry_untimed(reason).await;
        perf::measure("mesh:retry", t);
        perf::measure(reason.measure(), t);
        changed
    }

    async fn retry_untimed(self: Rc<Self>, reason: RetryReason) -> bool {
        if self.session.strong_count() == 0 {
            return false;
        }
        if reason.sweeps() {
            self.work.borrow_mut().sweep = Some(Sweep::Unlisted);
        }
        let list = matches!(self.work.borrow().sweep, Some(Sweep::Unlisted));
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
                return Ok((Vec::new(), false, true, true));
            }
            if retry_fails(&this.topic) {
                return Err(JsValue::from_str("retry failed (test)"));
            }
            let binding = this.au.borrow().binding;
            let (_, acc) = update_trust_locked(
                &lock,
                binding,
                &this.au,
                &this.sy,
                TrustAction::Refresh,
                &this.session,
            )
            .await?;
            if let Err(e) = opfs::clear_recovery_record_temps(&this.topic).await {
                warn(&e);
            }
            let prev = this.sy.borrow().generation();
            let mut notify = Vec::new();
            this.apply_locked(&lock, acc, None, &mut notify).await?;
            let mut paths = this.blocked_locked(&lock).await?;
            let blocked = paths.clone();
            // A pending tick retries only the blocked paths and the journal's intents (`blocked_locked`),
            // so a commit in this tab no longer rescans every clean path; a sweep (startup, wakes, the
            // idle sweep) checks them all, over as many retries as its batches take.
            if list {
                let mut left = discovered;
                left.extend(this.cached_text_paths());
                this.work.borrow_mut().sweep = Some(Sweep::Left(left));
            }
            if let Some(Sweep::Left(left)) = &this.work.borrow().sweep {
                paths.extend(left.iter().cloned());
            }
            const BATCH: usize = 8;
            let cursor = this.work.borrow().cursor.clone();
            let after = |p: &&String| cursor.as_ref().is_none_or(|c| *p > c);
            for path in paths
                .iter()
                .filter(after)
                .chain(paths.iter().filter(|p| !after(p)))
                .take(BATCH)
            {
                if let Err(e) = this
                    .path_locked(&lock, path, TextInput::Retry, &mut notify)
                    .await
                {
                    warn(&e);
                }
                let mut work = this.work.borrow_mut();
                work.cursor = Some(path.clone());
                if let Some(Sweep::Left(left)) = &mut work.sweep {
                    left.remove(path);
                }
                drop(work);
                // The cursor resumes from here next round; a waiting app read goes first.
                if recovery::app_read_waiting(&this.topic) {
                    break;
                }
            }
            {
                let mut work = this.work.borrow_mut();
                if matches!(&work.sweep, Some(Sweep::Left(left)) if left.is_empty()) {
                    work.sweep = None;
                }
            }
            let remaining = this.blocked_locked(&lock).await?;
            let released = blocked.difference(&remaining).next().is_some();
            // Host catch-up waits only for held paths the host's inventory names.
            let held = match this.catch_up_hello.borrow().as_deref() {
                Some(inventory) => hello_names_any(inventory, &remaining),
                None => !remaining.is_empty(),
            };
            Ok((notify, released || this.sy.borrow().generation() != prev, held, !remaining.is_empty()))
        })
        .await;
        match result {
            Ok((notify, changed, held, any_held)) => {
                self.held_after_retry.set(any_held);
                mark_claimed_if_due(&self.au, self.topic);
                self.notify(notify);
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
                self.held_after_retry.set(true);
                false
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    static FAIL_NEXT_RETRY: Cell<Option<[u8; 32]>> = const { Cell::new(None) };
}

/// Makes the next [`MeshText::retry`] on `topic` fail once it holds the recovery lock.
#[cfg(test)]
fn fail_next_retry(topic: [u8; 32]) {
    FAIL_NEXT_RETRY.with(|fail| assert!(fail.replace(Some(topic)).is_none()));
}

fn retry_fails(_topic: &[u8; 32]) -> bool {
    #[cfg(test)]
    return FAIL_NEXT_RETRY.with(|fail| fail.get() == Some(*_topic) && fail.take().is_some());
    #[cfg(not(test))]
    false
}

/// How long [`MeshText::process_batch`] keeps the recovery lock before it hands the rest back, so
/// the app's reads (which take the same lock) wait for at most about this long behind the lane.
const LANE_HOLD_BUDGET_MS: f64 = 250.0;

/// A receive-loop request for [`MeshText::process_batch`]: as the arguments of [`MeshText::process`].
pub(super) struct LaneRequest {
    pub(super) action: TrustAction,
    pub(super) incoming: Option<MeshMsg>,
    pub(super) direct: Option<[u8; 32]>,
    pub(super) publish: Publish,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Publish {
    None,
    Hello(Scope),
    Neighbor([u8; 32]),
    /// Our answer to a neighbor's `MeshMsg::AuthCompleteRequest`
    /// ([`MeshText::answer_auth_complete_request`]).
    AuthComplete,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::opfs::{inject_recovery_io, RecoveryIo};
    use crate::sync::recovery::{stop_after, TextBarrier};
    use futures_util::StreamExt;
    use riftpipe_core::{
        security::crypto::generate_secret,
        security::epoch::AccessMode,
        sync::{DurableKind, MeshAssembler, Syncer},
        file_types::text::EgWalkerText,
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
            Self::with_link(topic, key, cache, false)
        }

        /// A tab whose session `joined` the board by a link (see `MeshText::joined`).
        fn with_link(topic: [u8; 32], key: DeviceKey, cache: Syncer, joined: bool) -> Self {
            let session = Rc::new(());
            let changes = Rc::new(RefCell::new(Vec::new()));
            let captured = changes.clone();
            let (wake, _) = futures_channel::mpsc::unbounded();
            let lane = Rc::new(MeshText::new(
                topic,
                Rc::new(RefCell::new(cache)),
                Rc::new(RefCell::new(Auth::new(key, BoardBinding::legacy(topic)))),
                Rc::downgrade(&session),
                Rc::new(std::cell::Cell::new(false)),
                Out {
                    q: Rc::new(RefCell::new(OutQueue::new())),
                    wake,
                },
                Rc::new(move |change| captured.borrow_mut().push(change)),
                SessionRebirths::default(),
                joined,
                [9; 32],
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
                LateLease::start(self.lane.topic, self.lane.holds_compensator.clone());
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
                    TrustAction::Refresh,
                    msg.map(MeshMsg::Sync),
                    Some([19; 32]),
                    publish,
                )
                .await
                .unwrap();
        }

        fn drain(&self) -> Vec<SyncMsg> {
            let mut assembler = MeshAssembler::new();
            let mut out = Vec::new();
            while let Some((_, frames)) = self.lane.out.q.borrow_mut().pop() {
                for frame in frames {
                    if let Some(MeshMsg::Sync(message)) = assembler.feed(&frame) {
                        out.push(message);
                    }
                }
            }
            out
        }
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
        let mut author = Syncer::new(riftpipe_core::security::provenance::device_agent(&removed, 1));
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
        tab.lane.clone().retry(RetryReason::IdleSweep).await;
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

    /// A batch lands its messages in order under one lock hold, and a direct Hello in it still
    /// yields its comparison.
    #[wasm_bindgen_test]
    async fn recovery_web_batch_lands_messages_in_order() {
        let topic = generate_secret();
        let key = DeviceKey::generate();
        let writer = device_gossip_agent(&key);
        let tab = Tab::new(topic, key, Syncer::new(writer.as_str()));
        let mut teammate = Syncer::new("teammate");
        teammate.local_text(CARD, "one\n").unwrap();
        let first = delta(&teammate);
        teammate.local_text(CARD, "one\ntwo\n").unwrap();
        let second = delta(&teammate);
        let request = |message: SyncMsg| LaneRequest {
            action: TrustAction::Refresh,
            incoming: Some(MeshMsg::Sync(message)),
            direct: Some([19; 32]),
            publish: Publish::None,
        };
        let mut requests = vec![request(first), request(second), request(teammate.hello())];
        let mut results = Vec::new();
        while !requests.is_empty() {
            let (processed, rest) = tab.lane.clone().process_batch(requests).await;
            assert!(!processed.is_empty(), "a hold processes at least one request");
            results.extend(processed);
            requests = rest;
        }
        assert_eq!(results.len(), 3);
        assert!(results[..2].iter().all(|r| matches!(r, Ok(hellos) if hellos.is_empty())));
        assert!(matches!(
            results[2].as_deref(),
            Ok([DirectHello::Writer { comparison: Some(_), inventory_blocked: false, .. }])
        ));
        assert_eq!(
            opfs::read_text_path_checked(&topic, CARD).await,
            Lookup::Found("one\ntwo\n".to_owned())
        );
    }

    /// An older build writes records without setting the record token, then wakes its siblings.
    /// Until the wake, a known record still answers (the deploy window); after it, OPFS does.
    #[wasm_bindgen_test]
    async fn recovery_web_wake_forgets_records_an_older_build_wrote() {
        let topic = generate_secret();
        let key = DeviceKey::generate();
        let mut cache = Syncer::new(device_gossip_agent(&key));
        cache.local_text(CARD, "mine\n").unwrap();
        let mine = cache.durable(CARD).unwrap();
        let mut sibling = Syncer::new("sibling");
        sibling.local_text(CARD, "theirs\n").unwrap();
        let theirs = sibling.durable(CARD).unwrap();
        with_recovery_lock(topic, move |_| async move {
            opfs::write_record_checked(&topic, &mine).await?;
            opfs::write_text_path_checked(&topic, CARD, "mine\n").await
        })
        .await
        .unwrap();
        let tab = Tab::new(topic, key, cache);
        tab.event(None, Publish::Hello(Scope::Swarm)).await;
        assert!(tab.drain().iter().any(contains_card), "the canonical record publishes");
        with_recovery_lock(topic, move |_| async move {
            opfs::write_record_as_older_build(&topic, &theirs).await
        })
        .await
        .unwrap();
        tab.event(None, Publish::Hello(Scope::Swarm)).await;
        assert!(tab.drain().iter().any(contains_card), "no token change and no wake yet: the known record answers");
        let (send, wake) = futures_channel::oneshot::channel();
        let mut send = Some(send);
        let _listener = recovery::WakeListener::in_sibling_tab(topic, move || {
            if let Some(send) = send.take() {
                let _ = send.send(());
            }
        })
        .unwrap();
        recovery::wake_siblings(topic);
        wake.await.unwrap();
        tab.event(None, Publish::Hello(Scope::Swarm)).await;
        assert!(
            !tab.drain().iter().any(contains_card),
            "after the wake the check reads OPFS and holds the superseded record back"
        );
    }

    /// A tab's own text write must not wake its own recovery (tk_397eaa8f): `wake_siblings` is for the
    /// other tabs, and a self-wake runs a full retry after every commit. `spawn_recovery` sends on
    /// `released` after every wake, and with nothing pending it runs no retry before the idle sweep.
    #[wasm_bindgen_test]
    async fn recovery_web_own_write_does_not_wake_own_recovery() {
        let topic = generate_secret();
        let key = DeviceKey::generate();
        let writer = device_gossip_agent(&key);
        let tab = Tab::new(topic, key, Syncer::new(writer.as_str()));
        let (wake_tx, wake_rx) = futures_channel::mpsc::channel(1);
        let _listener = recovery::WakeListener::new(topic, {
            let mut wake = wake_tx.clone();
            move || {
                let _ = wake.try_send(RetryReason::SiblingWake);
            }
        })
        .unwrap();
        let (released_tx, mut released_rx) = futures_channel::mpsc::unbounded();
        crate::network::gossip::spawn_recovery(tab.lane.clone(), wake_rx, released_tx);
        assert!(tab
            .lane
            .clone()
            .produce(CARD.into(), TextInput::Save("mine\n".into()))
            .await
            .unwrap());
        let woke = futures_util::future::select(
            released_rx.next(),
            gloo_timers::future::TimeoutFuture::new(2_000),
        )
        .await;
        assert!(
            matches!(woke, futures_util::future::Either::Right(_)),
            "the tab's own write woke its own recovery and ran a retry"
        );
    }

    /// A sibling tab's commit still reaches this tab (tk_397eaa8f): its wake runs a full retry here, which reads the
    /// sibling's record from OPFS and takes it in. `a` stands in for the other tab, so `b`'s wake (this page's tab id)
    /// is a sibling's to it.
    #[wasm_bindgen_test]
    async fn recovery_web_sibling_write_wakes_a_full_retry() {
        let topic = generate_secret();
        let seed = generate_secret();
        let a = Tab::new(topic, DeviceKey::from_seed(&seed), Syncer::new("tab-a"));
        let (wake_tx, wake_rx) = futures_channel::mpsc::channel(1);
        let _listener = recovery::WakeListener::in_sibling_tab(topic, {
            let mut wake = wake_tx.clone();
            move || {
                let _ = wake.try_send(RetryReason::SiblingWake);
            }
        })
        .unwrap();
        let (released_tx, mut released_rx) = futures_channel::mpsc::unbounded();
        crate::network::gossip::spawn_recovery(a.lane.clone(), wake_rx, released_tx);
        let b = Tab::new(topic, DeviceKey::from_seed(&seed), Syncer::new("tab-b"));
        assert!(b
            .lane
            .clone()
            .produce(CARD.into(), TextInput::Save("theirs\n".into()))
            .await
            .unwrap());
        let woke = futures_util::future::select(
            released_rx.next(),
            gloo_timers::future::TimeoutFuture::new(5_000),
        )
        .await;
        assert!(
            matches!(woke, futures_util::future::Either::Left(_)),
            "the sibling's write must wake this tab's recovery"
        );
        assert!(b.lane.sy.borrow().durable(CARD).is_some());
        assert_eq!(
            a.lane.sy.borrow().durable(CARD),
            b.lane.sy.borrow().durable(CARD),
            "the woken retry takes in the sibling's committed record"
        );
        assert!(a.drain().iter().any(contains_card), "and publishes it");
    }

    /// An intent a crashed tab left in the journal still resumes on a pending tick: it skips clean paths, never the
    /// journal's intents.
    #[wasm_bindgen_test]
    async fn recovery_web_pending_retry_resumes_an_intent_a_crashed_tab_left() {
        let (topic, seed, cache, incoming) = fixture(false, true).await;
        let crashed = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
        stop_after(topic, CARD, TextBarrier::Ready);
        crashed.event(Some(incoming), Publish::None).await;
        drop(crashed);
        let id = DeviceKey::from_seed(&seed).id();
        let intent = move || async move {
            with_recovery_lock(topic, move |lock| async move {
                Ok(lock.load_or_new(id).await?.text_intents().contains_key(CARD))
            })
            .await
            .unwrap()
        };
        assert!(intent().await, "the crash leaves the intent in the journal");
        let mut tab = Tab::new(topic, DeviceKey::from_seed(&seed), Syncer::new("restarted"));
        tab.hold_lease().await;
        tab.lane.clone().retry(RetryReason::Pending).await;
        assert!(!intent().await, "the pending tick resumed and finished the intent");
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

    /// With nothing blocked, a pending tick checks no clean path; a sweep does, and so picks up a checkout edited
    /// outside `produce`.
    #[wasm_bindgen_test]
    async fn recovery_web_pending_retry_skips_clean_paths_until_a_sweep() {
        let topic = generate_secret();
        let key = DeviceKey::generate();
        let writer = device_gossip_agent(&key);
        let tab = Tab::new(topic, key, Syncer::new(writer.as_str()));
        assert!(tab
            .lane
            .clone()
            .produce(CARD.into(), TextInput::Save("mine\n".into()))
            .await
            .unwrap());
        tab.drain();
        with_recovery_lock(topic, move |_| async move {
            opfs::write_text_path_checked(&topic, CARD, "mine\nedited outside\n").await
        })
        .await
        .unwrap();
        tab.lane.clone().retry(RetryReason::Pending).await;
        assert!(
            !tab.drain().iter().any(contains_card),
            "nothing blocked: the pending tick leaves clean paths alone"
        );
        tab.lane.clone().retry(RetryReason::IdleSweep).await;
        assert!(
            tab.drain().iter().any(contains_card),
            "the idle sweep checks the checkout and publishes the edit"
        );
    }

    /// A sweep that fails is not lost to the pending ticks, which skip clean paths: it stays pending, and the next
    /// tick runs it again (tk_397eaa8f review).
    #[wasm_bindgen_test]
    async fn recovery_web_failed_sweep_runs_again_on_the_next_tick() {
        let topic = generate_secret();
        let key = DeviceKey::generate();
        let writer = device_gossip_agent(&key);
        let tab = Tab::new(topic, key, Syncer::new(writer.as_str()));
        assert!(tab
            .lane
            .clone()
            .produce(CARD.into(), TextInput::Save("mine\n".into()))
            .await
            .unwrap());
        tab.drain();
        with_recovery_lock(topic, move |_| async move {
            opfs::write_text_path_checked(&topic, CARD, "mine\nedited outside\n").await
        })
        .await
        .unwrap();
        fail_next_retry(topic);
        tab.lane.clone().retry(RetryReason::IdleSweep).await;
        assert!(!tab.drain().iter().any(contains_card), "the failed sweep published nothing");
        assert!(tab.lane.retry_pending(), "the failed sweep keeps the ticks running");
        tab.lane.clone().retry(RetryReason::Pending).await;
        assert!(
            tab.drain().iter().any(contains_card),
            "the next tick runs the sweep again and publishes the edit"
        );
        assert!(!tab.lane.retry_pending(), "the sweep finished");
    }

    /// A path that fails leaves the sweep all the same: the sweep finishes, and the path's own retry (if it holds one)
    /// is what keeps ticking, so a path that always fails can't keep a sweep open (tk_397eaa8f review).
    #[wasm_bindgen_test]
    async fn recovery_web_failed_path_leaves_the_sweep() {
        let topic = generate_secret();
        let key = DeviceKey::generate();
        let writer = device_gossip_agent(&key);
        let tab = Tab::new(topic, key, Syncer::new(writer.as_str()));
        assert!(tab
            .lane
            .clone()
            .produce(CARD.into(), TextInput::Save("mine\n".into()))
            .await
            .unwrap());
        tab.drain();
        with_recovery_lock(topic, move |_| async move {
            opfs::write_text_path_checked(&topic, CARD, "mine\nedited outside\n").await
        })
        .await
        .unwrap();
        inject_recovery_io(topic, CARD, RecoveryIo::ReadText);
        tab.lane.clone().retry(RetryReason::IdleSweep).await;
        assert!(!tab.drain().iter().any(contains_card), "the path's read failed");
        assert!(tab.lane.work.borrow().sweep.is_none(), "the failed path still leaves the sweep");
    }

    /// A sweep retries a batch of paths per retry; the pending ticks carry it on until it has retried every path, so a
    /// file a sibling tab added past the first batch waits seconds, not an idle sweep per batch (tk_397eaa8f review).
    #[wasm_bindgen_test]
    async fn recovery_web_sweep_carries_on_past_one_batch() {
        let topic = generate_secret();
        let key = DeviceKey::generate();
        let writer = device_gossip_agent(&key);
        let tab = Tab::new(topic, key, Syncer::new(writer.as_str()));
        let paths: Vec<String> = (0..12).map(|n| format!("sweep-{n:02}.md")).collect();
        let written = paths.clone();
        with_recovery_lock(topic, move |_| async move {
            for path in &written {
                opfs::write_text_path_checked(&topic, path, "from a sibling\n").await?;
            }
            Ok(())
        })
        .await
        .unwrap();
        let taken = |tab: &Tab| paths.iter().filter(|p| tab.lane.sy.borrow().durable(p).is_some()).count();
        tab.lane.clone().retry(RetryReason::IdleSweep).await;
        assert!(taken(&tab) < paths.len(), "one retry sweeps a batch, not all {} paths", paths.len());
        assert!(tab.lane.retry_pending(), "an unfinished sweep keeps the ticks running");
        tab.lane.clone().retry(RetryReason::Pending).await;
        assert_eq!(taken(&tab), paths.len(), "the next tick carries the sweep on to the rest");
        assert!(!tab.lane.retry_pending(), "the sweep finished");
    }

    #[wasm_bindgen_test]
    async fn recovery_web_batch_yields_to_a_waiting_app_read() {
        let topic = generate_secret();
        let key = DeviceKey::generate();
        let writer = device_gossip_agent(&key);
        let tab = Tab::new(topic, key, Syncer::new(writer.as_str()));
        let mut teammate = Syncer::new("teammate");
        let mut requests = Vec::new();
        for n in 1..=4 {
            teammate.local_text(CARD, &"line\n".repeat(n)).unwrap();
            requests.push(LaneRequest {
                action: TrustAction::Refresh,
                incoming: Some(MeshMsg::Sync(delta(&teammate))),
                direct: Some([19; 32]),
                publish: Publish::None,
            });
        }
        // `join` polls the lane first, so it requests the lock first; the read queues behind it.
        let lane = tab.lane.clone();
        let lane = async move {
            let (processed, rest) = lane.process_batch(requests).await;
            (processed.len(), rest.len())
        };
        let read = recovery::read_fenced_text(topic, CARD.to_owned());
        let ((processed, rest), text) = futures_util::future::join(lane, read).await;
        assert_eq!((processed, rest), (1, 3), "the batch hands the lock over after one request");
        assert_eq!(text.as_deref(), Some("line\n"), "the read sees only what the lane landed");
        assert!(!recovery::app_read_waiting(&topic));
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
                waiter.lane.clone().retry(RetryReason::IdleSweep).await;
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
            waiter.lane.clone().retry(RetryReason::IdleSweep).await;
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
        waiter.lane.clone().retry(RetryReason::IdleSweep).await;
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
        old.lane.clone().retry(RetryReason::IdleSweep).await;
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
        other.lane.clone().retry(RetryReason::IdleSweep).await;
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
                    &mut Vec::new()
                )
                .await?,
                PathOutcome::Saved(true),
            );
            Ok(())
        })
        .await
        .unwrap();
        tab.lane.clone().retry(RetryReason::IdleSweep).await;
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
                let result = lane.path_locked(&lock, CARD, TextInput::Retry, &mut deliveries).await;
                let pending = lock.load_or_new(device).await?.text_intents().contains_key(CARD);
                let mut repeated_deliveries = Vec::new();
                let repeated = lane.path_locked(&lock, CARD, TextInput::Retry, &mut repeated_deliveries).await;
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
        let _listener = recovery::WakeListener::in_sibling_tab(topic, move || {
            if let Some(send) = send.take() { let _ = send.send(()); }
        }).unwrap();
        other.lane.notify(deliveries);
        wake.await.unwrap();
        assert!(!other.drain().iter().any(contains_card));
        tab.lane.clone().retry(RetryReason::IdleSweep).await;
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
            crate::sync::recovery::abort_next_write(topic);
            Ok(lane.path_locked(&lock, CARD, TextInput::Remove, &mut Vec::new()).await)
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
        tab.lane.clone().retry(RetryReason::IdleSweep).await;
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
        tab.lane.clone().retry(RetryReason::IdleSweep).await;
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
        tab.lane.clone().retry(RetryReason::IdleSweep).await;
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
        let topic = riftpipe_core::security::crypto::topic_from_secret(&secret);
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
        let mesh = node.join(riftpipe_core::security::crypto::BoardSecret::Legacy(secret), None, &[]).await.unwrap();
        let (granted, held) = futures_channel::oneshot::channel();
        let name = format!("riftpipe-late-{}", hex32(&topic));
        LATE_LOCK_GRANTED.with(|hook| hook.replace(Some((name.clone(), granted))));
        let a = GossipTreeSync::new(mesh, cache, Rc::new(|_| {}), Auth::new(key, BoardBinding::legacy(topic)));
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
                    .process(action, None, None, Publish::None)
                    .await
                    .unwrap()
                    .0
            );
        }
        b.lane.clone().retry(RetryReason::IdleSweep).await;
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
                lane.apply_locked(&lock, writer, Some([22; 32]), &mut Vec::new()).await
            }).await.unwrap()
        }

        let (topic, seed, cache, incoming) = fixture(true, false).await;
        let mut tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
        tab.hold_lease().await;
        let mut hellos = writer_hello(tab.lane.clone()).await;
        let Some(DirectHello::Writer { comparison: Some(_), inventory, inventory_blocked: false }) = hellos.pop() else {
            panic!("a committed checkout can confirm the direct host digest");
        };
        let inventory = Rc::new(inventory);
        let generation = tab.lane.sy.borrow().generation();
        tab.lane.catch_up_hello.replace(Some(inventory.clone()));

        inject_recovery_io(topic, CARD, RecoveryIo::WriteRecord);
        tab.event(Some(incoming), Publish::None).await;
        assert_eq!(tab.lane.sy.borrow().generation(), generation, "the held draft is not published");
        assert_eq!(tab.lane.clone().confirm_catch_up(inventory, generation).await, CatchUp::Held,
            "the old comparison cannot confirm while the path is held");

        let mut hellos = writer_hello(tab.lane.clone()).await;
        let Some(DirectHello::Writer { inventory, inventory_blocked: true, .. }) = hellos.pop() else {
            panic!("a held path the host inventory names must hold host catch-up");
        };
        assert!(inventory.path().is_none() && contains_card(&inventory), "retain the unfiltered host inventory");
        tab.lane.remember_catch_up_hello(inventory, None);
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
        tab.lane.clone().retry(RetryReason::IdleSweep).await;
        caught_up.await.unwrap();
        assert!(tab.lane.caught_up() && !tab.lane.catch_up_held(),
            "a released path must not wait for another host Hello");
    }

    #[wasm_bindgen_test]
    async fn recovery_web_unrelated_blocked_path_keeps_anti_entropy() {
        const OTHER: &str = "other.md";
        let (topic, seed, cache, incoming) = fixture(true, false).await;
        let mut tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
        tab.hold_lease().await;
        inject_recovery_io(topic, CARD, RecoveryIo::WriteRecord);
        tab.event(Some(incoming), Publish::None).await;
        let lane = tab.lane.clone();
        assert!(with_recovery_lock(topic, move |lock| async move {
            Ok(lane.blocked_locked(&lock).await?.contains(CARD))
        }).await.unwrap(), "the card must be held for this test");

        let mut neighbour = Syncer::new("neighbour");
        neighbour.local_text(OTHER, "theirs\n").unwrap();
        assert!(!contains_card(&neighbour.hello()));
        let lane = tab.lane.clone();
        let hellos = with_recovery_lock(topic, move |lock| async move {
            let acc = Accepted { apply: vec![neighbour.hello()], read_only: vec![neighbour.hello()], ..Default::default() };
            lane.apply_locked(&lock, acc, Some([22; 32]), &mut Vec::new()).await
        }).await.unwrap();
        let [DirectHello::Writer { comparison: Some(writer), inventory_blocked: false, .. }, DirectHello::Reader(_)] =
            hellos.as_slice()
        else {
            panic!("a held card must not suppress comparing a Hello that doesn't name it");
        };
        assert!(writer.they_ahead, "anti-entropy must learn the neighbour is ahead on {OTHER}");

        let inventory = Rc::new(SyncMsg::Hello { versions: Vec::new(), lww_versions: Vec::new() });
        let generation = tab.lane.sy.borrow().generation();
        tab.lane.catch_up_hello.replace(Some(inventory.clone()));
        assert_eq!(tab.lane.clone().confirm_catch_up(inventory, generation).await, CatchUp::Confirmed,
            "a held path the host inventory doesn't name must not hold host catch-up");
    }
    /// A neighbour in sync on everything, held card included: the held card is left out of the
    /// comparison on both sides, so it is consistent rather than "we're ahead".
    #[wasm_bindgen_test]
    async fn recovery_web_held_path_named_by_a_neighbour_is_not_ahead() {
        let (topic, seed, cache, incoming) = fixture(true, false).await;
        let mut tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
        tab.hold_lease().await;
        inject_recovery_io(topic, CARD, RecoveryIo::WriteRecord);
        tab.event(Some(incoming), Publish::None).await;
        let lane = tab.lane.clone();
        assert!(with_recovery_lock(topic, move |lock| async move {
            Ok(lane.blocked_locked(&lock).await?.contains(CARD))
        }).await.unwrap(), "the card must be held for this test");

        let neighbour = tab.lane.sy.borrow().hello();
        assert!(contains_card(&neighbour), "the neighbour's Hello names the held card");
        let lane = tab.lane.clone();
        let hellos = with_recovery_lock(topic, move |lock| async move {
            let acc = Accepted { apply: vec![neighbour], ..Default::default() };
            lane.apply_locked(&lock, acc, Some([22; 32]), &mut Vec::new()).await
        }).await.unwrap();
        let [DirectHello::Writer { comparison: Some(writer), .. }] = hellos.as_slice() else {
            panic!("a direct writer Hello is compared");
        };
        assert!(writer.consistent(), "a held path must not read as us being ahead: {writer:?}");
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
                lane.apply_locked(&lock, reader, Some([22; 32]), &mut Vec::new())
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
        tab.lane.clone().retry(RetryReason::IdleSweep).await;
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

    /// `lockBoard()` on a board this session joined by a link refuses until the session has
    /// caught up with the link's host (tk_b5b0eccc): a claim before the host's auth log arrives
    /// forks the device off a board the host's side may have claimed. A passkey claim waits
    /// too. The host's own session, and a joined one that has caught up, claim at once; a
    /// joined one that has heard the board is claimed gets the usual `false`.
    #[wasm_bindgen_test]
    async fn a_joined_session_claims_only_once_caught_up_with_the_host() {
        let joined = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("joined"), true);
        let refused = lane_trust(joined.lane.clone(), TrustAction::Claim).await;
        assert_eq!(refused.unwrap_err().as_string().as_deref(), Some(CLAIM_SYNCING_ERROR));
        let cred = PasskeyCredential {
            id: vec![1; 16],
            alg: riftpipe_core::security::passkey::ALG_EDDSA,
            public_key: vec![2; 32],
            rp_id: "localhost".into(),
        };
        let refused = lane_trust(joined.lane.clone(), TrustAction::ClaimPasskey(cred)).await;
        assert_eq!(refused.unwrap_err().as_string().as_deref(), Some(CLAIM_SYNCING_ERROR));
        assert!(!joined.lane.au.borrow().locked(), "nothing was claimed");

        joined.lane.caught_up.set(true);
        assert!(lane_trust(joined.lane.clone(), TrustAction::Claim).await.unwrap(), "caught up with an open board: it claims");
        assert!(joined.lane.au.borrow().is_author());

        let host = Tab::new(generate_secret(), DeviceKey::generate(), Syncer::new("host"));
        assert!(lane_trust(host.lane.clone(), TrustAction::Claim).await.unwrap(), "the host's session never waits");

        let heard = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("heard"), true);
        let owner = DeviceKey::generate();
        heard.lane.clone().process(TrustAction::Receive(owner.genesis()), None, None, Publish::None).await.unwrap();
        assert!(!lane_trust(heard.lane.clone(), TrustAction::Claim).await.unwrap(), "a claimed board: no claim, no error");
        assert_eq!(heard.lane.au.borrow().trust.founder(), Some(owner.id()));
    }

    /// What `tab` has queued to send, decoded (any kind of message).
    fn sent_messages(tab: &Tab) -> Vec<MeshMsg> {
        let mut assembler = MeshAssembler::new();
        let mut out = Vec::new();
        while let Some((_, frames)) = tab.lane.out.q.borrow_mut().pop() {
            out.extend(frames.iter().filter_map(|frame| assembler.feed(frame)));
        }
        out
    }

    /// `peer`'s catch-up for a new neighbor (`Publish::Neighbor`), as it sends it.
    async fn neighbor_catchup_of(peer: &Tab, id: [u8; 32]) -> Vec<MeshMsg> {
        sent_messages(peer);
        peer.lane.clone().process(TrustAction::Refresh, None, None, Publish::Neighbor(id)).await.unwrap();
        sent_messages(peer)
    }

    /// Deliver `messages`, sent straight to `tab` by peer `from`, as the receive loop does: an
    /// `AuthComplete` is noted in `auth_completes`; the rest go through the lane, and their Hellos
    /// count for catch-up when `from` is a [`CatchUpSource`] (the link's host being `host`). Then
    /// give a confirmation the time it needs.
    async fn hear_from(tab: &Tab, from: [u8; 32], host: [u8; 32], messages: Vec<MeshMsg>, auth_completes: &mut AuthCompletes) {
        let (mut ae, mut results) = (AntiEntropy::new(0, 1), LaneResults::default());
        for message in messages {
            let (action, incoming) = match message {
                MeshMsg::AuthComplete { id, founder } => {
                    auth_completes.note(from, true, tab.lane.my_id, id, founder);
                    continue;
                }
                MeshMsg::Version { .. } | MeshMsg::Presence { .. } | MeshMsg::Chunk { .. } | MeshMsg::AuthCompleteRequest => continue,
                MeshMsg::Trust(e) => (TrustAction::Receive(e), None),
                other => (TrustAction::Refresh, Some(other)),
            };
            let (catch_up, losses) = (CatchUpSource::of(from, true, Some(host), auth_completes), auth_completes.losses);
            let result = tab.lane.clone().process(action, incoming, Some(from), Publish::None).await;
            let tag = LaneTag::Message { from, catch_up, losses };
            results.settle(&tab.lane, &mut ae, auth_completes, 0, tag, result.map(|(_, hellos)| hellos).map_err(|_| ()));
        }
        for _ in 0..100 {
            if tab.lane.caught_up() {
                return;
            }
            gloo_timers::future::TimeoutFuture::new(10).await;
        }
    }

    /// The link's host is offline for good (tk_6c0785de). A joined session catches up with another
    /// member that holds the board's full auth log, one that caught up itself, and may claim.
    /// A joiner that never caught up doesn't count: it may not have heard the owner's claim.
    /// (Each tab stands for a browser of its own, so each gets its own topic: one browser's
    /// stores for a board belong to one device.)
    #[wasm_bindgen_test]
    async fn a_joined_session_claims_once_caught_up_with_a_member_holding_the_auth_log() {
        let (host, member, stray) = ([40; 32], [41; 32], [42; 32]);
        let joined = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("joined"), true);
        let mut auth_completes = AuthCompletes::default();

        let never_caught_up = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("stray"), true);
        assert!(!never_caught_up.lane.holds_full_auth_log());
        let catchup = neighbor_catchup_of(&never_caught_up, stray).await;
        assert!(!catchup.iter().any(|m| matches!(m, MeshMsg::AuthComplete { .. })), "it never says it holds the auth log");
        hear_from(&joined, stray, host, catchup, &mut auth_completes).await;
        assert!(!joined.lane.caught_up(), "only a never-caught-up joiner is online: still waiting");
        let refused = lane_trust(joined.lane.clone(), TrustAction::Claim).await;
        assert_eq!(refused.unwrap_err().as_string().as_deref(), Some(CLAIM_SYNCING_ERROR));

        let caught_up = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("member"), true);
        caught_up.lane.caught_up.set(true);
        assert!(caught_up.lane.holds_full_auth_log());
        let catchup = neighbor_catchup_of(&caught_up, member).await;
        let complete = catchup.iter().position(|m| matches!(m, MeshMsg::AuthComplete { id, founder: None } if *id == member));
        let hello = catchup.iter().position(|m| matches!(m, MeshMsg::Sync(SyncMsg::Hello { .. })));
        assert!(complete.is_some() && complete < hello, "it says so ahead of its Hello: {complete:?} {hello:?}");
        hear_from(&joined, member, host, catchup, &mut auth_completes).await;
        assert!(joined.lane.caught_up(), "caught up with a member that holds the auth log");
        assert!(!joined.lane.claim_waits_for_catch_up());
        assert!(lane_trust(joined.lane.clone(), TrustAction::Claim).await.unwrap(), "an open board: it claims");
        assert!(joined.lane.au.borrow().is_author());
    }

    /// A peer from before `AuthComplete` never sends it, so it counts only as the link's host,
    /// as it did before (tk_6c0785de).
    #[wasm_bindgen_test]
    async fn an_older_peer_counts_only_as_the_links_host() {
        let older = Tab::new(generate_secret(), DeviceKey::generate(), Syncer::new("older"));
        let older_catchup = || async {
            let catchup = neighbor_catchup_of(&older, [43; 32]).await;
            catchup.into_iter().filter(|m| !matches!(m, MeshMsg::AuthComplete { .. })).collect::<Vec<_>>()
        };

        let joined = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("joined"), true);
        hear_from(&joined, [43; 32], [40; 32], older_catchup().await, &mut Default::default()).await;
        assert!(!joined.lane.caught_up(), "an older peer that isn't the link's host doesn't count");
        assert!(joined.lane.claim_waits_for_catch_up());

        let joined = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("joined"), true);
        hear_from(&joined, [43; 32], [43; 32], older_catchup().await, &mut Default::default()).await;
        assert!(joined.lane.caught_up(), "an older link host counts, as before");
    }

    /// A member's `AuthComplete` names its founder. One that knows a claim we haven't applied yet
    /// doesn't count until we have: a claim in between would fork us off the owner's board.
    #[wasm_bindgen_test]
    fn a_member_that_knows_a_claim_counts_once_we_hold_it() {
        let (owner, stray) = (Some([50; 32]), Some([51; 32]));
        let unclaimed = CatchUpSource::AuthComplete { founder: None };
        assert!(unclaimed.counts(None) && unclaimed.counts(owner));
        let claimed = CatchUpSource::AuthComplete { founder: owner };
        assert!(!claimed.counts(None), "we haven't applied the owner's claim yet");
        assert!(claimed.counts(owner));
        assert!(!claimed.counts(stray), "we follow another claim: its Hellos say nothing about ours");
        assert!(CatchUpSource::Host.counts(None), "the link's host counts as before");

        let mut auth_completes = AuthCompletes::default();
        let (host, member, me) = (Some([60; 32]), [61; 32], [62; 32]);
        assert_eq!(CatchUpSource::of(member, true, host, &auth_completes), None, "no AuthComplete, not the host");
        assert_eq!(CatchUpSource::of([60; 32], true, host, &auth_completes), Some(CatchUpSource::Host));
        assert_eq!(CatchUpSource::of([60; 32], false, host, &auth_completes), None, "relayed: not from the host itself");
        auth_completes.note(member, false, me, member, owner);
        auth_completes.note([60; 32], true, me, member, owner);
        auth_completes.note(me, true, me, me, None);
        assert!(auth_completes.founders.is_empty(), "relayed, naming another peer, or our own echo: ignored");
        auth_completes.note(member, true, me, member, owner);
        assert_eq!(CatchUpSource::of(member, true, host, &auth_completes), Some(claimed));
        assert_eq!(CatchUpSource::of(member, false, host, &auth_completes), None, "relayed: not from the member itself");
        assert_eq!(CatchUpSource::of(member, true, None, &auth_completes), None, "a hosting session catches up with no one");
        auth_completes.forget(member);
        assert_eq!(CatchUpSource::of(member, true, host, &auth_completes), None, "gone with its neighbor");
    }

    /// A member's `AuthComplete` lasts only while it stays our neighbor (review of #110). Member B
    /// says the board is unclaimed, then leaves; the board gets claimed and B learns it; B comes
    /// back, but only its Hello reaches us (its fresh `AuthComplete` and trust log are lost). A
    /// joiner that forgot B on `NeighborDown` still waits; one that kept B's stale entry would
    /// catch up as unclaimed and could claim, forking itself off the owner's board.
    #[wasm_bindgen_test]
    async fn a_members_auth_complete_goes_with_its_neighbor() {
        let member_endpoint = SecretKey::generate().public();
        let (host, member) = ([40; 32], *member_endpoint.as_bytes());
        let b = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("member"), true);
        b.lane.caught_up.set(true);
        let says_unclaimed = MeshMsg::AuthComplete { id: member, founder: None };
        let first = neighbor_catchup_of(&b, member).await;
        assert!(first.iter().any(|m| matches!(m, MeshMsg::AuthComplete { id, founder: None } if *id == member)));

        let (forgot, kept) = (
            Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("forgot"), true),
            Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("kept"), true),
        );
        let (mut forgot_completes, mut kept_completes) = (AuthCompletes::default(), AuthCompletes::default());
        let copy = |m: &MeshMsg| -> MeshMsg { postcard::from_bytes(&postcard::to_allocvec(m).unwrap()).unwrap() };
        hear_from(&forgot, member, host, vec![copy(&says_unclaimed)], &mut forgot_completes).await;
        hear_from(&kept, member, host, vec![copy(&says_unclaimed)], &mut kept_completes).await;
        catch_up_on_event(&Event::NeighborDown(member_endpoint), &mut forgot_completes, &forgot.lane);

        let owner = DeviceKey::generate();
        for entry in [owner.genesis(), owner.set_access(AccessMode::LinkEditor, 1, [7; 16])] {
            b.lane.clone().process(TrustAction::Receive(entry), None, None, Publish::None).await.unwrap();
        }
        assert_eq!(b.lane.founder(), Some(owner.id()));
        let only_hello = || async {
            let again = neighbor_catchup_of(&b, member).await;
            assert!(again.iter().any(|m| matches!(m, MeshMsg::AuthComplete { founder: Some(_), .. })), "B now names the owner");
            let hello: Vec<MeshMsg> = again
                .into_iter()
                .filter(|m| matches!(m, MeshMsg::Sync(SyncMsg::Hello { .. }) | MeshMsg::SignedSync(_) | MeshMsg::Sealed(_)))
                .collect();
            assert!(!hello.is_empty(), "B sends a Hello");
            hello
        };

        hear_from(&kept, member, host, only_hello().await, &mut kept_completes).await;
        assert!(kept.lane.caught_up(), "a kept stale entry counts B's Hello as unclaimed: the hazard");
        hear_from(&forgot, member, host, only_hello().await, &mut forgot_completes).await;
        assert!(!forgot.lane.caught_up(), "B's Hello alone doesn't count once B was forgotten");
        assert!(forgot.lane.claim_waits_for_catch_up());
        let refused = lane_trust(forgot.lane.clone(), TrustAction::Claim).await;
        assert_eq!(refused.unwrap_err().as_string().as_deref(), Some(CLAIM_SYNCING_ERROR));
    }

    /// `peer`'s answer to a neighbor's `MeshMsg::AuthCompleteRequest` (`Publish::AuthComplete`), as
    /// it sends it, with its `AuthComplete` naming `id` (every test tab's own id is the same).
    async fn auth_complete_answer_of(peer: &Tab, id: [u8; 32]) -> Vec<MeshMsg> {
        sent_messages(peer);
        peer.lane.clone().process(TrustAction::Refresh, None, None, Publish::AuthComplete).await.unwrap();
        let mut answer = sent_messages(peer);
        for m in &mut answer {
            if let MeshMsg::AuthComplete { id: sender, .. } = m {
                assert_eq!(*sender, peer.lane.my_id, "an AuthComplete names its sender");
                *sender = id;
            }
        }
        answer
    }

    /// Gossip `Lagged` drops every stored `AuthComplete` (tk_3956b458). Member B stays our
    /// neighbor and says the board is unclaimed; then B learns the owner's claim, but a lag drops
    /// its trust log, and only its Hello reaches us. Kept, B's old entry would count that Hello as
    /// unclaimed, as in `a_members_auth_complete_goes_with_its_neighbor`. Forgotten on `Lagged`,
    /// the joiner still waits. It asks again (`MeshMsg::AuthCompleteRequest`); B's answer, its
    /// auth log, `AuthComplete` naming the owner, then its Hello, counts.
    #[wasm_bindgen_test]
    async fn a_lag_forgets_every_members_auth_complete() {
        let (host, member, other) = ([40; 32], [45; 32], [46; 32]);
        let b = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("member"), true);
        b.lane.caught_up.set(true);
        let joined = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("joined"), true);
        let mut auth_completes = AuthCompletes::default();
        for id in [member, other] {
            auth_completes.note(id, true, joined.lane.my_id, id, None);
            assert_eq!(CatchUpSource::of(id, true, Some(host), &auth_completes), Some(CatchUpSource::AuthComplete { founder: None }));
        }
        catch_up_on_event(&Event::Lagged, &mut auth_completes, &joined.lane);
        for id in [member, other] {
            assert_eq!(CatchUpSource::of(id, true, Some(host), &auth_completes), None, "gone on Lagged");
        }
        assert!(auth_completes.request_due(0, joined.lane.claim_waits_for_catch_up()), "it asks for a fresh one");

        let owner = DeviceKey::generate();
        for entry in [owner.genesis(), owner.set_access(AccessMode::LinkEditor, 1, [7; 16])] {
            b.lane.clone().process(TrustAction::Receive(entry), None, None, Publish::None).await.unwrap();
        }
        let answer = auth_complete_answer_of(&b, member).await;
        let trust = answer.iter().position(|m| matches!(m, MeshMsg::Trust(_)));
        let complete = answer.iter().position(|m| matches!(m, MeshMsg::AuthComplete { id, founder } if *id == member && *founder == Some(owner.id())));
        let hello = answer.iter().position(|m| matches!(m, MeshMsg::Sync(SyncMsg::Hello { .. }) | MeshMsg::SignedSync(_) | MeshMsg::Sealed(_)));
        assert!(trust.is_some() && trust < complete && complete < hello, "auth log, AuthComplete, Hello: {trust:?} {complete:?} {hello:?}");
        let copy = |m: &MeshMsg| -> MeshMsg { postcard::from_bytes(&postcard::to_allocvec(m).unwrap()).unwrap() };
        let only_hello = vec![copy(&answer[hello.unwrap()])];
        hear_from(&joined, member, host, only_hello, &mut auth_completes).await;
        assert!(!joined.lane.caught_up(), "B's Hello alone doesn't count after the lag");
        let refused = lane_trust(joined.lane.clone(), TrustAction::Claim).await;
        assert_eq!(refused.unwrap_err().as_string().as_deref(), Some(CLAIM_SYNCING_ERROR));

        hear_from(&joined, member, host, answer, &mut auth_completes).await;
        assert_eq!(joined.lane.founder(), Some(owner.id()), "B's trust log arrived");
        assert!(joined.lane.caught_up(), "a fresh AuthComplete after the gap counts");
        assert!(!joined.lane.claim_waits_for_catch_up());
        assert!(!auth_completes.request_due(u64::MAX, joined.lane.claim_waits_for_catch_up()), "it stops asking once caught up");
        assert!(!lane_trust(joined.lane.clone(), TrustAction::Claim).await.unwrap(), "a claimed board: no claim");

        let never_caught_up = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("stray"), true);
        assert!(auth_complete_answer_of(&never_caught_up, member).await.is_empty(), "a joiner that never caught up doesn't answer");
    }

    /// A link host that ever sent `AuthComplete` counts only by its current one, never as a host
    /// from before `AuthComplete` (whose Hellos count whatever claim it knows): not once it left
    /// and came back, nor after a lag. An older host counts as before, until we lose messages:
    /// its auth log may be among them (review of #114).
    #[wasm_bindgen_test]
    fn a_link_host_counts_as_an_older_host_only_until_it_sends_auth_complete_or_we_lose_messages() {
        let joined = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("joined"), true);
        let host_endpoint = SecretKey::generate().public();
        let host = *host_endpoint.as_bytes();
        let owner = Some([50; 32]);

        let mut auth_completes = AuthCompletes::default();
        assert_eq!(CatchUpSource::of(host, true, Some(host), &auth_completes), Some(CatchUpSource::Host), "an older host, as before");
        auth_completes.note(host, true, joined.lane.my_id, host, owner);
        assert_eq!(CatchUpSource::of(host, true, Some(host), &auth_completes), Some(CatchUpSource::AuthComplete { founder: owner }));
        catch_up_on_event(&Event::NeighborDown(host_endpoint), &mut auth_completes, &joined.lane);
        assert_eq!(CatchUpSource::of(host, true, Some(host), &auth_completes), None, "gone with its neighbor, and no older host");
        auth_completes.note(host, true, joined.lane.my_id, host, owner);
        catch_up_on_event(&Event::Lagged, &mut auth_completes, &joined.lane);
        assert_eq!(CatchUpSource::of(host, true, Some(host), &auth_completes), None, "gone on Lagged, and no older host");

        let mut auth_completes = AuthCompletes::default();
        catch_up_on_event(&Event::Lagged, &mut auth_completes, &joined.lane);
        assert_eq!(CatchUpSource::of(host, true, Some(host), &auth_completes), None, "an older host's auth log may be lost");
    }

    /// A lag also drops what the receive loop had already tagged as from a catch-up source: a
    /// Hello still on its way through the lane, and the Hello a catch-up waits to confirm.
    #[wasm_bindgen_test]
    async fn a_lag_drops_hellos_tagged_before_it_and_the_one_waiting_to_confirm() {
        let (host, member) = ([40; 32], [47; 32]);
        let b = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("member"), true);
        b.lane.caught_up.set(true);
        let hello = neighbor_catchup_of(&b, member)
            .await
            .into_iter()
            .find(|m| matches!(m, MeshMsg::Sync(SyncMsg::Hello { .. }) | MeshMsg::SignedSync(_)))
            .expect("B sends a Hello");

        let joined = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("joined"), true);
        let mut auth_completes = AuthCompletes::default();
        auth_completes.note(member, true, joined.lane.my_id, member, None);
        let (catch_up, losses) = (CatchUpSource::of(member, true, Some(host), &auth_completes), auth_completes.losses);
        assert!(catch_up.is_some());
        let result = joined.lane.clone().process(TrustAction::Refresh, Some(hello), Some(member), Publish::None).await;
        catch_up_on_event(&Event::Lagged, &mut auth_completes, &joined.lane);
        let (mut ae, mut results) = (AntiEntropy::new(0, 1), LaneResults::default());
        let tag = LaneTag::Message { from: member, catch_up, losses };
        results.settle(&joined.lane, &mut ae, &mut auth_completes, 0, tag, result.map(|(_, hellos)| hellos).map_err(|_| ()));
        gloo_timers::future::TimeoutFuture::new(300).await;
        assert!(joined.lane.catch_up_hello.borrow().is_none(), "a Hello tagged before the lag isn't kept for catch-up");
        assert!(!joined.lane.caught_up());

        joined.lane.catch_up_hello.replace(Some(Rc::new(SyncMsg::Resync { path: "p".into() })));
        catch_up_on_event(&Event::Lagged, &mut auth_completes, &joined.lane);
        assert!(joined.lane.catch_up_hello.borrow().is_none(), "the Hello waiting to confirm goes too");
    }

    /// After a loss, a waiting joiner asks its neighbors for a fresh `AuthComplete` every
    /// `AUTH_COMPLETE_REQUEST_MS` until it stops waiting. One `AuthComplete` doesn't stop it: its
    /// sender may leave before its Hello lands.
    #[wasm_bindgen_test]
    fn a_waiting_joiner_asks_for_auth_complete_after_a_loss_until_it_catches_up() {
        let interval = riftpipe_core::sync::AUTH_COMPLETE_REQUEST_MS;
        let mut auth_completes = AuthCompletes::default();
        assert!(!auth_completes.request_due(0, true), "no loss, no ask");
        auth_completes.lost();
        assert!(!auth_completes.request_due(1_000, false), "not waiting: no ask");
        assert!(auth_completes.request_due(1_000, true));
        assert!(!auth_completes.request_due(1_000 + interval - 1, true), "asked too recently");
        assert!(auth_completes.request_due(1_000 + interval, true), "nothing arrived: ask again");
        auth_completes.note([3; 32], true, [9; 32], [3; 32], None);
        assert!(auth_completes.request_due(1_000 + 2 * interval, true), "an AuthComplete alone doesn't stop the asking");
        auth_completes.forget([3; 32]);
        assert!(auth_completes.request_due(1_000 + 3 * interval, true), "its sender left before its Hello: still asking");
        assert!(!auth_completes.request_due(1_000 + 10 * interval, false), "caught up (or learned a claim): no more asks");
    }

    /// A link-holder neighbor that answers a waiting joiner's loss with a bogus `AuthComplete` (a
    /// founder whose genesis never comes, or none and no Hello) doesn't silence it: the joiner keeps
    /// asking, and an honest member's answer still ends the wait (review of #114).
    #[wasm_bindgen_test]
    async fn a_bogus_auth_complete_doesnt_stop_a_waiting_joiner_asking() {
        let interval = riftpipe_core::sync::AUTH_COMPLETE_REQUEST_MS;
        let (host, liar, member) = ([40; 32], [48; 32], [49; 32]);
        let joined = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("joined"), true);
        let mut auth_completes = AuthCompletes::default();
        catch_up_on_event(&Event::Lagged, &mut auth_completes, &joined.lane);
        assert!(auth_completes.request_due(0, joined.lane.claim_waits_for_catch_up()));

        for (at, founder) in [(interval, Some([0xAA; 32])), (2 * interval, None)] {
            let bogus = MeshMsg::AuthComplete { id: liar, founder };
            hear_from(&joined, liar, host, vec![bogus], &mut auth_completes).await;
            assert!(joined.lane.claim_waits_for_catch_up(), "a bogus AuthComplete with no Hello ends no wait");
            assert!(auth_completes.request_due(at, joined.lane.claim_waits_for_catch_up()), "nor silences the asking");
        }

        let b = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("member"), true);
        b.lane.caught_up.set(true);
        hear_from(&joined, member, host, auth_complete_answer_of(&b, member).await, &mut auth_completes).await;
        assert!(joined.lane.caught_up(), "an honest member's answer ends the wait");
        assert!(!auth_completes.request_due(10 * interval, joined.lane.claim_waits_for_catch_up()), "and the asking");
    }

    /// A joined session says it holds the board's auth log only once it has caught up: then it
    /// sends its auth log again and `AuthComplete` to the neighbors it already has. A session that
    /// knows the board is claimed but lacks the genesis never says so (it would read as unclaimed).
    #[wasm_bindgen_test]
    async fn a_joined_session_says_it_holds_the_auth_log_once_caught_up() {
        let joined = Tab::with_link(generate_secret(), DeviceKey::generate(), Syncer::new("joined"), true);
        assert!(!joined.lane.holds_full_auth_log());
        joined.lane.caught_up.set(true);
        joined.lane.announce_auth_complete();
        let sent = sent_messages(&joined);
        assert!(matches!(sent.last(), Some(MeshMsg::AuthComplete { id, founder: None }) if *id == [9; 32]), "{}", sent.len());

        let host = Tab::new(generate_secret(), DeviceKey::generate(), Syncer::new("host"));
        assert!(host.lane.holds_full_auth_log(), "a host session holds it from the start");
        host.lane.au.borrow_mut().set_claimed_hint();
        let au = host.lane.au.borrow();
        assert!(!auth_catchup(&au, [9; 32], true).iter().any(|(_, m)| matches!(m, MeshMsg::AuthComplete { .. })));
    }

    #[wasm_bindgen_test]
    async fn older_build_tab_disables_known_record_cache_while_new_build_keeps_it() {
        use js_sys::{Function, Promise};
        use wasm_bindgen::JsValue;
        use wasm_bindgen_futures::JsFuture;

        let topic = generate_secret();
        let key = DeviceKey::generate();
        let mut cache = Syncer::new(device_gossip_agent(&key));
        cache.local_text(CARD, OLD).unwrap();
        let rec = cache.durable(CARD).unwrap();
        with_recovery_lock(topic, move |_| async move {
            opfs::write_record_checked(&topic, &rec).await?;
            opfs::write_text_path_checked(&topic, CARD, OLD).await
        })
        .await
        .unwrap();

        // New-build Tab holding LateLease (shared riftpipe-v2 + exclusive riftpipe-late)
        // must keep KNOWN_RECORDS hits across publications.
        let mut tab = Tab::new(topic, key, cache);
        tab.hold_lease().await;
        assert!(!recovery::older_build_present(&topic).await);
        opfs::forget_known_records(&topic);

        let r0 = opfs::record_reads(&topic);
        tab.event(None, Publish::Hello(Scope::Swarm)).await;
        assert_eq!(opfs::record_reads(&topic), r0 + 1, "first publish reads OPFS");
        tab.drain();
        tab.event(None, Publish::Hello(Scope::Swarm)).await;
        assert_eq!(opfs::record_reads(&topic), r0 + 1, "second publish hits KNOWN_RECORDS");
        tab.drain();

        // An iframe waiting pending on riftpipe-late-<hex> without holding riftpipe-v2-<hex>
        // makes older_build_present == true and disables KNOWN_RECORDS.
        let late_name = recovery::late_lock_name(&topic);
        let spawn_pending = Function::new_with_args(
            "name",
            r#"
            const frame = document.createElement('iframe');
            document.body.append(frame);
            frame.contentWindow.eval(`name => {
                navigator.locks.request(name, () => new Promise(() => {})).catch(() => {});
            }`)(name);
            return frame;
        "#,
        );
        let frame = spawn_pending.call1(&JsValue::NULL, &late_name.into()).unwrap();
        for _ in 0..50 {
            if recovery::older_build_present(&topic).await {
                break;
            }
            gloo_timers::future::TimeoutFuture::new(10).await;
        }
        assert!(recovery::older_build_present(&topic).await);

        tab.event(None, Publish::Hello(Scope::Swarm)).await;
        assert_eq!(
            opfs::record_reads(&topic),
            r0 + 2,
            "pending older-build tab must disable KNOWN_RECORDS and force OPFS read"
        );
        tab.drain();

        // Closing the older-build iframe restores KNOWN_RECORDS hits.
        let _ = Function::new_with_args("frame", "frame.remove()").call1(&JsValue::NULL, &frame);
        for _ in 0..50 {
            if !recovery::older_build_present(&topic).await {
                break;
            }
            gloo_timers::future::TimeoutFuture::new(10).await;
        }
        assert!(!recovery::older_build_present(&topic).await);

        tab.event(None, Publish::Hello(Scope::Swarm)).await;
        assert_eq!(opfs::record_reads(&topic), r0 + 3, "re-populates KNOWN_RECORDS");
        tab.drain();
        tab.event(None, Publish::Hello(Scope::Swarm)).await;
        assert_eq!(opfs::record_reads(&topic), r0 + 3, "KNOWN_RECORDS hits restored");
        let _ = JsFuture::from(Promise::resolve(&JsValue::UNDEFINED)).await;
    }
}
