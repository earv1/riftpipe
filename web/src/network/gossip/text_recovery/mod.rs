//! The mesh's text lane: only checked, finished records enter the publishing Syncer.

use super::auth::{storage_error, Accepted, Auth};
use super::loop_driver::{notify_auth_change, Out};
use super::store::{update_trust_locked, SyncerCell, TrustAction};
use crate::sync::recovery::{with_recovery_lock, RecoveryLock, TextInput};
use riftpipe_core::sync::outqueue::{coalesce_key, Scope};
use riftpipe_core::sync::recovery::{
    cached_record_matches_canonical, cached_text_paths as core_cached_text_paths, hello_names_any,
    is_disallowed_text_channel, lane_hold_exceeded, publication_check_scope, text_mutation_path,
    PublicationCheckScope, RetryQueue, RETRY_BATCH_SIZE,
};
pub(super) use riftpipe_core::sync::recovery::{DirectHello, RetryReason};
use riftpipe_core::sync::session::MeshSession;
use riftpipe_core::sync::{MeshMsg, SyncMsg};
use std::cell::RefCell;
use std::rc::{Rc, Weak};
use wasm_bindgen::JsValue;
use crate::{
    perf,
    storage::opfs,
    sync::recovery::{self, SessionRebirths, TextOutcome},
};
use riftpipe_core::sync::{is_text_path, is_wal_path, Change, DurablePath};
use std::{cell::Cell, collections::BTreeSet};

pub(super) fn mutation_path(msg: &SyncMsg) -> Option<&str> {
    text_mutation_path(msg)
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
    mesh: Rc<RefCell<MeshSession>>,
    resync_signals: RefCell<Vec<ResyncSignal>>,
    session: Weak<()>,
    holds_compensator: Rc<std::cell::Cell<bool>>,
    out: Out,
    on_merged: crate::sync::tree_sync::OnChange,
    work: RefCell<RetryQueue>,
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
        mesh: Rc<RefCell<MeshSession>>,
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
            mesh,
            resync_signals: RefCell::new(Vec::new()),
            session,
            holds_compensator,
            out,
            on_merged,
            work: RefCell::new(RetryQueue::new()),
            rebirths,
            joined,
            my_id,
            catch_up_hello: RefCell::new(None),
            catch_up_held: Cell::new(false),
            caught_up: Cell::new(false),
        }
    }

    pub(in crate::network::gossip) fn take_resync_signals(&self) -> Vec<ResyncSignal> {
        std::mem::take(&mut *self.resync_signals.borrow_mut())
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
        self.work.borrow().is_pending(self.catch_up_held())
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
        let was_blocked = self.work.borrow().is_retrying(path);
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
                    self.work.borrow_mut().mark_retry(path);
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
                if self.work.borrow_mut().mark_awaiting_compensator(path) {
                    notify.push(Delivery::WakeCompensator);
                }
                return Ok(PathOutcome::AwaitingCompensator);
            }
            TextOutcome::Blocked(e) => {
                self.work.borrow_mut().mark_retry(path);
                return Err(storage_error(&e));
            }
        };
        let changed_record = if let Some(record) = record {
            let mut sy = self.sy.borrow_mut();
            let changed = sy.durable(path).as_ref() != Some(&record);
            if let Err(e) = sy.import_committed_text(&record) {
                self.work.borrow_mut().mark_retry(path);
                return Err(storage_error(e));
            }
            changed
        } else if self.sy.borrow().durable(path).is_some() {
            self.work.borrow_mut().mark_retry(path);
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
        self.work.borrow_mut().clear_path(path);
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
                let auth_changed = acc.auth_changed;
                let mut notify = Vec::new();
                let result = this
                    .produce_locked(&lock, &path, input, acc, &mut notify)
                    .await;
                Ok((result, notify, auth_changed))
            }
        })
        .await;
        let saved = match result {
            Ok((saved, notify, auth_changed)) => {
                self.notify(notify);
                if auth_changed && self.session.strong_count() > 0 {
                    notify_auth_change();
                }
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
        let is_hello = matches!(msg, SyncMsg::Hello { .. } | SyncMsg::ScopedHello { .. });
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
        if is_hello {
            let bulk: Vec<SyncMsg> = applied
                .replies
                .into_iter()
                .filter_map(|m| m.without_blocked_paths(blocked))
                .collect();
            if !bulk.is_empty() {
                self.mesh.borrow_mut().enqueue_bulk(Scope::Swarm, bulk);
            }
        } else {
            for msg in applied.replies {
                self.sign(Scope::Swarm, msg, blocked);
            }
        }
    }

    async fn blocked_locked(&self, lock: &RecoveryLock) -> Result<BTreeSet<String>, JsValue> {
        let device = self.au.borrow().my_id();
        let state = lock.load_or_new(device).await?;
        Ok(self.work.borrow().blocked_with_intents(&state))
    }

    fn cached_text_paths(&self) -> BTreeSet<String> {
        core_cached_text_paths(&self.sy.borrow())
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
        if !cached_record_matches_canonical(&cached, &canonical) {
            self.work.borrow_mut().mark_retry(path);
            blocked.insert(path.to_owned());
        }
    }

    async fn checked_reply_locked(
        &self,
        lock: &RecoveryLock,
        msg: &SyncMsg,
    ) -> Result<BTreeSet<String>, JsValue> {
        match publication_check_scope(msg) {
            PublicationCheckScope::AllCachedText => self.checked_publication_locked(lock).await,
            PublicationCheckScope::SinglePath(path) => {
                let mut blocked = self.blocked_locked(lock).await?;
                let token = self.current_record_token(lock).await?;
                self.check_cached_path(path, token.as_deref(), &mut blocked).await;
                Ok(blocked)
            }
            PublicationCheckScope::BlockedOnly => self.blocked_locked(lock).await,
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
    StateDigest,
    ResyncRequest,
    FullResend,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResyncSignal {
    Digest { from: [u8; 32], digest: [u8; 32] },
    Request { from: [u8; 32] },
}

mod lane;

#[cfg(test)]
mod tests;
