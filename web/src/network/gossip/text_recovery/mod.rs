//! The mesh's text lane: only checked, finished records enter the publishing Syncer.

use super::auth::{storage_error, Accepted, Auth};
use super::loop_driver::Out;
use super::store::{update_trust_locked, SyncerCell, TrustAction};
use crate::sync::recovery::{with_recovery_lock, RecoveryLock, TextInput};
use riftpipe_core::sync::outqueue::{coalesce_key, Scope};
use riftpipe_core::sync::recovery::Lookup;
use riftpipe_core::sync::{MeshMsg, SyncMsg};
use std::cell::RefCell;
use std::rc::{Rc, Weak};
use wasm_bindgen::JsValue;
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

mod lane;

#[cfg(test)]
mod tests;
