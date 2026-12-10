//! The mesh's text lane: only checked, finished records enter the publishing Syncer.

use super::*;
use crate::{
    opfs,
    recovery::{self, TextOutcome},
};
use riftpipe_core::{
    recovery::RestoreHint,
    sync::{is_text_path, is_wal_path, Change, DurablePath},
};
use std::collections::{BTreeMap, BTreeSet};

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
    hints: BTreeMap<String, RestoreHint>,
    cursor: Option<String>,
}

enum Delivery {
    Text(Change),
    Ordinary {
        change: Option<Change>,
        record: Option<(String, Option<DurablePath>)>,
    },
}

pub(super) struct MeshText {
    topic: [u8; 32],
    sy: Rc<SyncerCell>,
    au: Rc<RefCell<Auth>>,
    session: Weak<()>,
    out: Out,
    on_merged: crate::tree_sync::OnChange,
    work: RefCell<Work>,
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
        out: Out,
        on_merged: crate::tree_sync::OnChange,
    ) -> Self {
        Self {
            topic,
            sy,
            au,
            session,
            out,
            on_merged,
            work: RefCell::new(Work::default()),
        }
    }

    fn lease(&self) -> bool {
        LATE_LOCKS.with(|locks| locks.borrow().get(&self.topic) == Some(&true))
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
    ) -> Result<bool, JsValue> {
        let device = self.au.borrow().my_id();
        let writer = self.sy.borrow().agent().to_owned();
        let local = matches!(input, TextInput::Save(_) | TextInput::Remove);
        let remove = matches!(input, TextInput::Remove);
        let removed = if remove {
            lock.read_visible_text(device, path).await?.is_some()
        } else {
            false
        };
        let old_hint = matches!(input, TextInput::Admitted { .. })
            .then(|| self.work.borrow_mut().hints.remove(path))
            .flatten();
        let refetch_restore = matches!(&input, TextInput::Admitted { source, message: SyncMsg::TextDelta { .. }, .. }
            if old_hint.as_ref().is_some_and(|hint| *source == AdmissionSource::Unattributed || hint.source() != *source));
        let input = match input {
            TextInput::Admitted {
                source,
                message,
                defer_conflicts,
                ..
            } => TextInput::Admitted {
                source,
                message,
                restore: old_hint.clone(),
                defer_conflicts,
            },
            other => other,
        };
        let was_blocked = self.work.borrow().retry.contains(path);
        let outcome = lock
            .resume_text_locked(device, &writer, path, input, self.lease())
            .await;
        if self.session.strong_count() == 0 {
            return Ok(!remove || removed);
        }
        let (record, mut replies, resync, saved, reflect_sibling) = match outcome {
            TextOutcome::Committed {
                record,
                notify: land,
                resync,
                observe_again,
            } => {
                if !local && !observe_again {
                    notify.push(Delivery::Text(land));
                }
                self.work.borrow_mut().hints.remove(path);
                (
                    Some(record),
                    Vec::new(),
                    resync || was_blocked || refetch_restore,
                    !remove || removed,
                    false,
                )
            }
            TextOutcome::NoChange {
                record,
                replies,
                hint,
                saved,
                pending,
            } => {
                if pending {
                    self.work.borrow_mut().retry.insert(path.to_owned());
                    return Ok(saved);
                }
                let replies = if let Some(hint) = hint {
                    let same = old_hint.as_ref() == Some(&hint);
                    self.work.borrow_mut().hints.insert(path.to_owned(), hint);
                    if same {
                        Vec::new()
                    } else {
                        replies
                    }
                } else {
                    replies
                };
                (record, replies, was_blocked, saved, !local)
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
        self.work.borrow_mut().retry.remove(path);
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
        Ok(saved)
    }

    fn notify(&self, deliveries: Vec<Delivery>) {
        for delivery in deliveries {
            if self.session.strong_count() == 0 {
                break;
            }
            match delivery {
                Delivery::Text(change) => (self.on_merged)(change),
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
                let (_, acc) = update_trust_locked(
                    &lock,
                    this.topic,
                    &this.au,
                    &this.sy,
                    TrustAction::Refresh,
                    &this.session,
                )
                .await?;
                let mut notify = Vec::new();
                this.apply_locked(&lock, acc, None, &mut notify).await?;
                let result = this.path_locked(&lock, &path, input, &mut notify).await;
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
        if saved.is_ok() {
            recovery::wake_siblings(self.topic);
        }
        saved.map_err(|e| {
            warn(&e);
            storage_error("Unable to save text safely. Check browser storage and retry.")
        })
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

    async fn apply_locked(
        &self,
        lock: &RecoveryLock,
        mut acc: Accepted,
        direct: Option<[u8; 32]>,
        notify: &mut Vec<Delivery>,
    ) -> Result<Vec<riftpipe_core::sync::HelloCmp>, JsValue> {
        if self.session.strong_count() == 0 {
            return Ok(Vec::new());
        }
        self.out.swarm_all(acc.send);
        let mut comparisons = Vec::new();
        let defer = self.au.borrow().view_only();
        self.sy.borrow_mut().set_defer_conflicts(defer);
        for (index, msg) in acc.apply.into_iter().enumerate() {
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
                let source = acc
                    .text_sources
                    .remove(&index)
                    .unwrap_or(AdmissionSource::Unattributed);
                if let Err(e) = self
                    .path_locked(
                        lock,
                        &path,
                        TextInput::Admitted {
                            source,
                            message: msg,
                            restore: None,
                            defer_conflicts: defer,
                        },
                        notify,
                    )
                    .await
                {
                    warn(&e);
                }
            } else {
                let paths = self.blocked_locked(lock).await?;
                let blocked = |p: &str| paths.contains(p);
                let Some(msg) = msg.without_blocked_paths(blocked) else {
                    continue;
                };
                comparisons.extend(
                    self.sy
                        .borrow()
                        .compare_hello(&msg)
                        .filter(|_| direct.is_some() && paths.is_empty()),
                );
                self.receive(msg, &blocked, notify);
            }
        }
        let paths = self.blocked_locked(lock).await?;
        let blocked = |p: &str| paths.contains(p);
        for msg in acc.read_only {
            let Some(msg) = msg.without_blocked_paths(blocked) else {
                continue;
            };
            comparisons.extend(
                self.sy
                    .borrow()
                    .compare_hello(&msg)
                    .filter(|_| direct.is_some() && paths.is_empty())
                    .and_then(|c| c.from_reader(defer)),
            );
            let replies = self.sy.borrow_mut().receive_untrusted_read(msg).replies;
            for reply in replies {
                self.sign(Scope::Swarm, reply, &blocked);
            }
        }
        if acc.send_full_state {
            for msg in self.sy.borrow().full_state() {
                self.sign(Scope::Swarm, msg, &blocked);
            }
        }
        Ok(comparisons)
    }

    pub(super) async fn process(
        self: Rc<Self>,
        action: TrustAction,
        incoming: Option<MeshMsg>,
        direct: Option<[u8; 32]>,
        publish: Publish,
    ) -> Result<(bool, Vec<riftpipe_core::sync::HelloCmp>), JsValue> {
        let this = self.clone();
        let (ok, comparisons, notify, changed) =
            with_recovery_lock(self.topic, move |lock| async move {
                let (ok, mut acc) = update_trust_locked(
                    &lock,
                    this.topic,
                    &this.au,
                    &this.sy,
                    action,
                    &this.session,
                )
                .await?;
                if this.session.strong_count() == 0 {
                    return Ok((false, Vec::new(), Vec::new(), false));
                }
                if let Some(incoming) = incoming {
                    let mut data = this.au.borrow_mut().accept(incoming);
                    if let Some(from) = direct {
                        // A direct envelope supplies a transport source only for its
                        // own unsigned Sync, never for messages released from the epoch buffer.
                        if publish == Publish::DirectUnsigned {
                            for source in data.text_sources.values_mut() {
                                if *source == AdmissionSource::Unattributed {
                                    *source = AdmissionSource::DirectPeer(from);
                                }
                            }
                        }
                    }
                    acc.merge(data);
                }
                let mut notify = Vec::new();
                let prev = this.sy.borrow().generation();
                let comparisons = match this.apply_locked(&lock, acc, direct, &mut notify).await {
                    Ok(cmp) => cmp,
                    Err(e) if ok => {
                        warn(&e);
                        Vec::new()
                    }
                    Err(e) => return Err(e),
                };
                if matches!(publish, Publish::Hello(_) | Publish::Neighbor(_)) {
                    let paths = this.blocked_locked(&lock).await?;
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
        mark_claimed_if_due(&self.au, self.topic);
        self.notify(notify);
        if changed {
            recovery::wake_siblings(self.topic);
        }
        Ok((ok, comparisons))
    }

    pub(super) async fn retry(self: Rc<Self>, cleanup: bool) -> bool {
        if self.session.strong_count() == 0 {
            return false;
        }
        // Directory discovery is a hint. Neither a partial listing nor a failed
        // read there decides whether a known record or file is missing.
        let discovered = opfs::recovery_text_paths(self.topic)
            .await
            .unwrap_or_else(|e| {
                warn(&e);
                BTreeSet::new()
            });
        let this = self.clone();
        let result = with_recovery_lock(self.topic, move |lock| async move {
            if this.session.strong_count() == 0 {
                return Ok((Vec::new(), false));
            }
            let (_, acc) = update_trust_locked(
                &lock,
                this.topic,
                &this.au,
                &this.sy,
                TrustAction::Refresh,
                &this.session,
            )
            .await?;
            if cleanup {
                if let Err(e) = opfs::clear_recovery_record_temps(&this.topic).await {
                    warn(&e);
                }
                this.work.borrow_mut().hints.clear();
            }
            let prev = this.sy.borrow().generation();
            let mut notify = Vec::new();
            this.apply_locked(&lock, acc, None, &mut notify).await?;
            let mut paths = this.blocked_locked(&lock).await?;
            let blocked = paths.clone();
            paths.extend(discovered);
            paths.extend(
                this.sy
                    .borrow()
                    .tombstoned_paths()
                    .into_iter()
                    .filter(|p| is_text_path(p)),
            );
            let held = this.sy.borrow().hello();
            if let SyncMsg::Hello { versions, .. } = held {
                paths.extend(
                    versions
                        .into_iter()
                        .map(|(p, _)| p)
                        .filter(|p| is_text_path(p)),
                );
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
                this.work.borrow_mut().cursor = Some(path.clone());
            }
            let released = blocked
                .difference(&this.blocked_locked(&lock).await?)
                .next()
                .is_some();
            Ok((notify, released || this.sy.borrow().generation() != prev))
        })
        .await;
        match result {
            Ok((notify, changed)) => {
                mark_claimed_if_due(&self.au, self.topic);
                self.notify(notify);
                if changed {
                    recovery::wake_siblings(self.topic);
                }
                changed
            }
            Err(e) => {
                warn(&e);
                false
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Publish {
    None,
    DirectUnsigned,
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
    use wasm_bindgen_test::wasm_bindgen_test;

    const CARD: &str = "card.md";
    const OLD: &str = "hello world\n";

    struct Tab {
        lane: Rc<MeshText>,
        _session: Rc<()>,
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
                Out {
                    q: Rc::new(RefCell::new(OutQueue::new())),
                    wake,
                },
                Rc::new(move |change| captured.borrow_mut().push(change)),
            ));
            Self {
                lane,
                _session: session,
                changes,
            }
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
        let topic = generate_secret();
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

    fn contains_card(message: &SyncMsg) -> bool {
        message.path() == Some(CARD)
            || matches!(message, SyncMsg::Hello { versions, lww_versions }
            if versions.iter().any(|(path, _)| path == CARD) || lww_versions.iter().any(|(path, _)| path == CARD))
    }

    #[wasm_bindgen_test]
    async fn recovery_web_takeover_missing_vs_error() {
        for fault in [false, true] {
            let (topic, seed, cache, incoming) = fixture(false, true).await;
            assert_eq!(acquire_late_lock(topic).await, Some(LateLockGrant::Free));
            let original = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
            stop_after(topic, CARD, TextBarrier::Planned);
            original
                .event(Some(incoming), Publish::DirectUnsigned)
                .await;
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
                waiter.lane.clone().retry(true).await;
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
            waiter.lane.clone().retry(true).await;
            assert_eq!(
                opfs::read_record_checked(&topic, CARD).await,
                Lookup::Found(expected.clone())
            );
            assert_eq!(waiter.lane.sy.borrow().durable(CARD), Some(expected));
            assert!(waiter.drain().iter().any(contains_card));
        }
    }

    #[wasm_bindgen_test]
    async fn recovery_web_read_masks_an_uninstalled_empty_create() {
        let (topic, seed, cache, incoming) = fixture(false, true).await;
        let old = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
        stop_after(topic, CARD, TextBarrier::Ready);
        old.event(Some(incoming), Publish::DirectUnsigned).await;
        let id = DeviceKey::from_seed(&seed).id();
        with_recovery_lock(topic, move |lock| async move {
            // Simulate createWritable's file handle surviving without close().
            opfs::write_text_path_checked(&topic, CARD, "").await?;
            assert_eq!(lock.read_visible_text(id, CARD).await?, None);
            Ok(())
        })
        .await
        .unwrap();
        old.lane.clone().retry(false).await;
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
        assert_eq!(acquire_late_lock(topic).await, Some(LateLockGrant::Free));
        let original = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
        inject_recovery_io(topic, CARD, RecoveryIo::WriteText);
        original
            .event(Some(incoming), Publish::DirectUnsigned)
            .await;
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
        other.lane.clone().retry(true).await;
        let Lookup::Found(text) = opfs::read_text_path_checked(&topic, CARD).await else {
            panic!("installed file")
        };
        assert!(text.contains("teammate") && text.contains("my work"));
        assert_eq!(text.matches("hello").count(), 1);
        assert!(other.drain().iter().any(contains_card));
    }

    #[wasm_bindgen_test]
    async fn recovery_web_equal_bytes_wait_for_ops() {
        let (topic, seed, cache, incoming) = fixture(true, false).await;
        assert_eq!(acquire_late_lock(topic).await, Some(LateLockGrant::Free));
        let old = cache.durable(CARD).unwrap();
        let tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
        inject_recovery_io(topic, CARD, RecoveryIo::WriteRecord);
        tab.event(Some(incoming), Publish::DirectUnsigned).await;
        tab.event(None, Publish::Neighbor([1; 32])).await;
        tab.event(None, Publish::Hello(Scope::Swarm)).await;
        tab.event(
            Some(SyncMsg::Resync { path: CARD.into() }),
            Publish::DirectUnsigned,
        )
        .await;
        tab.event(
            Some(SyncMsg::Hello {
                versions: Vec::new(),
                lww_versions: Vec::new(),
            }),
            Publish::DirectUnsigned,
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
        tab.lane.clone().retry(false).await;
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
