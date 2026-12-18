use std::{cell::RefCell, rc::Rc};

use riftpipe_core::{
    security::{crypto::generate_secret, identity::DeviceId},
    sync::{
        recovery::{
            next_text_effect, record_proves_intent, stage_text, valid_text_path, DraftTextInput,
            Lookup, ProducerBase, Projection, ProjectionPhase, ProjectionWitness, ReadyAck,
            ReadyFence, RebirthCounter, RecoveryState, TextDraft, TextEffect, TextIntent,
            VisibleAck, VisibleBase,
        },
        Change, DurableKind, DurablePath, SyncMsg, Syncer,
    },
};
use wasm_bindgen::JsValue;

use crate::storage::opfs;

use super::{
    idb::MeasureOnDrop,
    locks::{describe_error, error, RecoveryLock},
};

pub(crate) type SessionRebirths = Rc<RefCell<RebirthCounter>>;

pub(crate) enum TextInput {
    Admitted {
        message: SyncMsg,
        defer_conflicts: bool,
        resync_cache: Option<Rc<RefCell<Syncer>>>,
    },
    Save(String),
    Remove,
    Scan,
    Retry,
}

pub(crate) enum TextOutcome {
    Committed {
        record: DurablePath,
        notify: Option<Change>,
        resync: bool,
        observe_again: bool,
    },
    NoChange {
        record: Option<DurablePath>,
        resync_for_record: Option<Box<Syncer>>,
        replies: Vec<SyncMsg>,
        saved: bool,
        pending: bool,
    },
    AwaitingCompensator,
    Blocked(String),
}

pub(crate) const AWAITING_COMPENSATOR: &str = "Text recovery is waiting for the tab handling a device removal.";

pub(super) fn new_id() -> [u8; 16] {
    generate_secret()[..16].try_into().expect("16-byte ID")
}

pub(super) fn observed_text(observed: Lookup<String>) -> Result<Option<String>, JsValue> {
    match observed {
        Lookup::Found(s) => Ok(Some(s)),
        Lookup::Missing => Ok(None),
        Lookup::Unreadable(e) => Err(error(&e)),
    }
}

fn standalone_restore(record: &DurablePath) -> bool {
    // The executor only uses this after core validated the record or journal.
    matches!(&record.kind, DurableKind::TextReborn { ops, .. } if ops.is_empty())
}

pub(super) fn checked_record(record: Lookup<DurablePath>) -> Result<Option<DurablePath>, JsValue> {
    match record {
        Lookup::Found(record) => Ok(Some(record)),
        Lookup::Missing => Ok(None),
        Lookup::Unreadable(e) => Err(error(&e)),
    }
}

impl RecoveryLock {
    pub(crate) async fn load_or_new(&self, device: DeviceId) -> Result<RecoveryState, JsValue> {
        match self.load(device).await {
            Lookup::Found(s) => Ok(s),
            Lookup::Missing => Ok(RecoveryState::new(self.topic, device)),
            Lookup::Unreadable(e) => Err(error(&e)),
        }
    }

    pub(crate) async fn resume_text_locked(
        &self,
        device: DeviceId,
        writer: &str,
        path: &str,
        input: TextInput,
        lease: bool,
        rebirths: &SessionRebirths,
    ) -> TextOutcome {
        self.run_text(device, writer, path, input, lease, rebirths)
            .await
            .unwrap_or_else(|e| TextOutcome::Blocked(describe_error(&e)))
    }

    async fn run_text(
        &self,
        device: DeviceId,
        writer: &str,
        path: &str,
        input: TextInput,
        lease: bool,
        rebirths: &SessionRebirths,
    ) -> Result<TextOutcome, JsValue> {
        if !valid_text_path(path) {
            return Err(error("invalid recovery text path"));
        }
        let state = self.load_or_new(device).await?;
        if let Some(intent) = state.text_intents().get(path) {
            let local = matches!(input, TextInput::Save(_) | TextInput::Remove);
            if local && !standalone_restore(intent.initial()) {
                let base = self.fence_producer(device, path, intent).await?;
                return match input {
                    TextInput::Save(text) => {
                        let observed =
                            observed_text(opfs::read_text_path_checked(&self.topic, path).await)?;
                        if base == VisibleBase::Missing || observed.is_none() {
                            return Err(error("recovery file is not installed yet"));
                        }
                        opfs::write_text_path_checked(&self.topic, path, &text).await?;
                        Ok(pending_save(true))
                    }
                    TextInput::Remove => {
                        self.record_pending_remove(device, writer, path, lease, rebirths)
                            .await
                    }
                    _ => unreachable!("fenced producer"),
                };
            }
            if let Some(mut committed) = self
                .resume_intent(device, writer, path, Some(lease), rebirths, None)
                .await?
            {
                if let TextOutcome::Committed { resync, .. } = &mut committed {
                    if local {
                        return Box::pin(self.run_text(device, writer, path, input, lease, rebirths))
                            .await;
                    }
                    *resync = true;
                }
                return Ok(committed);
            }
        }
        // Neither read depends on the other: both files are only written under this lock.
        let (record, observed) = futures_util::future::join(
            opfs::read_record_checked(&self.topic, path),
            opfs::read_text_path_checked(&self.topic, path),
        )
        .await;
        let record = checked_record(record)?;
        let observed = observed_text(observed)?;
        let mut scratch = Syncer::new(writer);
        scratch.set_defer_conflicts(matches!(
            input,
            TextInput::Admitted {
                defer_conflicts: true,
                ..
            }
        ));
        if let Some(record) = &record {
            scratch.import_committed_text(record).map_err(error)?;
        }
        let mut base = scratch.committed_text_base(path);
        if record.as_ref().is_none_or(standalone_restore) && observed.as_deref() == Some("") {
            base = VisibleBase::EmptyUntracked;
        }
        let projected = match scratch.current_path_write(path).change {
            Some(Change::Write { bytes, .. }) => {
                Some(String::from_utf8(bytes).map_err(|e| error(&e.to_string()))?)
            }
            _ if base == VisibleBase::EmptyUntracked => Some(String::new()),
            _ => None,
        };
        // A detached scan imports offline saves before a new peer delta can choose a base.
        // An empty file beside a tomb is not an admissible save. Restore can still
        // resolve the tomb without projecting; its Finish will reobserve the file.
        let restore_over_empty_tomb = observed.as_deref() == Some("")
            && scratch.is_tombstoned(path)
            && matches!(
                input,
                TextInput::Admitted {
                    message: SyncMsg::Restore { .. },
                    ..
                }
            );
        let plan = if observed != projected && !restore_over_empty_tomb {
            let draft = match &observed {
                Some(s) => DraftTextInput::SavedSnapshot(s),
                None => DraftTextInput::SavedDelete,
            };
            self.plan_text(
                device,
                writer,
                path,
                &mut scratch,
                record.as_ref(),
                base.clone(),
                draft,
                &state,
                lease,
                None,
                rebirths,
            )
            .await?
        } else {
            None
        };
        if let Some(mut outcome) = plan {
            match input {
                TextInput::Save(_) | TextInput::Remove => {
                    // Observe the app edit again at the installed checkout from that scan.
                    return Box::pin(self.run_text(device, writer, path, input, lease, rebirths))
                        .await;
                }
                TextInput::Admitted { .. } => {
                    if let TextOutcome::Committed { resync, .. } = &mut outcome {
                        *resync = true;
                    }
                    return Ok(outcome);
                }
                TextInput::Scan | TextInput::Retry => return Ok(outcome),
            }
        }
        let saved = matches!(input, TextInput::Save(_));
        let resync_cache = match &input {
            TextInput::Admitted { resync_cache, .. } => resync_cache.clone(),
            _ => None,
        };
        let snapshot;
        let draft = match input {
            TextInput::Admitted { message, .. } => DraftTextInput::Admitted(message),
            TextInput::Save(text) => {
                snapshot = text;
                DraftTextInput::LocalSnapshot(&snapshot)
            }
            TextInput::Remove => DraftTextInput::LocalDelete,
            TextInput::Scan | TextInput::Retry => DraftTextInput::StartupScan,
        };
        Ok(self
            .plan_text(
                device,
                writer,
                path,
                &mut scratch,
                record.as_ref(),
                base,
                draft,
                &state,
                lease,
                resync_cache,
                rebirths,
            )
            .await?
            .unwrap_or_else(|| no_change(record, saved)))
    }

    // Recovery decision inputs, each used on its own below; a params struct would
    // not make the recovery logic clearer and risks drifting from its callers.
    #[allow(clippy::too_many_arguments)]
    async fn plan_text(
        &self,
        device: DeviceId,
        writer: &str,
        path: &str,
        scratch: &mut Syncer,
        record: Option<&DurablePath>,
        base: VisibleBase,
        draft: DraftTextInput<'_>,
        state: &RecoveryState,
        lease: bool,
        resync_cache: Option<Rc<RefCell<Syncer>>>,
        rebirths: &SessionRebirths,
    ) -> Result<Option<TextOutcome>, JsValue> {
        let planned = if let Some(cache) = &resync_cache {
            let cache = cache.borrow();
            if scratch.durable(path) == cache.durable(path) {
                scratch.copy_text_resync(path, &cache);
            }
            scratch.draft_text_with_resync(
                path,
                base,
                draft,
                state.cuts(),
                lease,
                new_id(),
                &mut rebirths.borrow_mut(),
            )
        } else {
            scratch.draft_text(
                path,
                base,
                draft,
                state.cuts(),
                lease,
                new_id(),
                &mut rebirths.borrow_mut(),
            )
        };
        match planned.map_err(|e| error(&e))? {
            TextDraft::Planned(intent) => {
                self.update(device, move |s| s.plan(*intent).map_err(error))
                    .await?;
                checkpoint(self.topic, path, TextBarrier::Planned)?;
                // The intent was planned on `record`: no record was written since it was read.
                let record_read = record.map_or(Lookup::Missing, |r| Lookup::Found(r.clone()));
                self.resume_intent(device, writer, path, None, rebirths, Some(record_read))
                    .await
            }
            TextDraft::Unchanged { replies } if resync_cache.is_some() || !replies.is_empty() => {
                let resync_for_record = resync_cache.map(|_| {
                    let mut progress = Box::new(Syncer::new(writer));
                    progress.copy_text_resync(path, scratch);
                    progress
                });
                Ok(Some(TextOutcome::NoChange {
                    record: scratch.durable(path),
                    resync_for_record,
                    replies,
                    saved: false,
                    pending: false,
                }))
            }
            TextDraft::Unchanged { .. } => Ok(None),
            TextDraft::CreateUntrackedEmpty => {
                self.with_direct_text_write(path, opfs::write_text_path_checked(&self.topic, path, ""))
                    .await?;
                Ok(Some(no_change(scratch.durable(path), true)))
            }
            TextDraft::RemoveUntrackedEmpty => {
                let removed = self
                    .with_direct_text_write(path, opfs::remove_text_path_checked(&self.topic, path))
                    .await?;
                Ok(Some(no_change(scratch.durable(path), removed)))
            }
        }
    }

    async fn fence_producer(
        &self,
        device: DeviceId,
        path: &str,
        intent: &TextIntent,
    ) -> Result<VisibleBase, JsValue> {
        let record = checked_record(opfs::read_record_checked(&self.topic, path).await)?;
        match intent.phase() {
            ProjectionPhase::Planned { previous } => Ok(previous
                .as_ref()
                .map_or(intent.initial_visible(), |p| p.before())
                .clone()),
            ProjectionPhase::Staged(p) => Ok(p.before().clone()),
            ProjectionPhase::Visible(p) => {
                if !record
                    .as_ref()
                    .is_some_and(|rec| record_proves_intent(rec, intent, p))
                {
                    return Err(error("installed record failed producer verification"));
                }
                Ok(p.after().clone())
            }
            ProjectionPhase::Ready { projection: p, .. } => {
                let record =
                    record.ok_or_else(|| error("Ready record missing during producer fence"))?;
                let id = intent.id();
                let rev = p.id();
                for _ in 0..2 {
                    let observed = opfs::read_text_path_checked(&self.topic, path).await;
                    let (path_owned, record) = (path.to_owned(), record.clone());
                    let base = self
                        .update(device, move |s| {
                            s.normalize_for_producer(&path_owned, id, rev, &record, &observed)
                                .map_err(|e| error(&e))
                        })
                        .await?;
                    match base {
                        ProducerBase::Before => {
                            checkpoint(self.topic, path, TextBarrier::ProducerFence)?;
                            return Ok(p.before().clone());
                        }
                        ProducerBase::After => {
                            checkpoint(self.topic, path, TextBarrier::ProducerFence)?;
                            return Ok(p.after().clone());
                        }
                        ProducerBase::IncompleteCreate => {
                            opfs::remove_text_path_checked(&self.topic, path).await?;
                        }
                    }
                }
                Err(error("could not clear incomplete recovery file"))
            }
        }
    }

    async fn record_pending_remove(
        &self,
        device: DeviceId,
        writer: &str,
        path: &str,
        lease: bool,
        rebirths: &SessionRebirths,
    ) -> Result<TextOutcome, JsValue> {
        let state = self.load_or_new(device).await?;
        let intent = state
            .text_intents()
            .get(path)
            .ok_or_else(|| error("missing fenced removal intent"))?;
        match intent.phase() {
            ProjectionPhase::Visible(_) => {
                // Finish the installed checkout first. A new intent then owns the removal.
                if let Some(TextOutcome::AwaitingCompensator) = self
                    .resume_intent(device, writer, path, Some(lease), rebirths, None)
                    .await?
                {
                    return Ok(TextOutcome::AwaitingCompensator);
                }
                return Box::pin(self.run_text(device, writer, path, TextInput::Remove, lease, rebirths)).await;
            }
            ProjectionPhase::Planned { .. } | ProjectionPhase::Staged(_) => {}
            ProjectionPhase::Ready { .. } => return Err(error("removal was not fenced")),
        }
        let observed = observed_text(opfs::read_text_path_checked(&self.topic, path).await)?;
        let removed = if observed.is_some() {
            opfs::remove_text_path_checked(&self.topic, path).await?
        } else {
            false
        };
        let staged =
            stage_text(intent, Lookup::Missing, new_id(), writer).map_err(|e| error(&e))?;
        let id = intent.id();
        let path = path.to_owned();
        self.update(device, move |s| s.stage(&path, id, staged).map_err(error))
            .await?;
        Ok(pending_save(removed))
    }

    async fn resume_intent(
        &self,
        device: DeviceId,
        writer: &str,
        path: &str,
        redo_lease: Option<bool>,
        rebirths: &SessionRebirths,
        record_read: Option<Lookup<DurablePath>>,
    ) -> Result<Option<TextOutcome>, JsValue> {
        // The path's record: `record_read` (what OPFS held earlier in this hold), else read once there
        // is an intent, then carried from one transition to the next. It stays what OPFS holds: the
        // recovery lock keeps every other tab from writing a record until this hold ends, and the only
        // record write here is `WriteRecord`, which carries the record it wrote.
        let mut carried = record_read;
        for _ in 0..16 {
            let step = crate::perf::start();
            let state = self.load_or_new(device).await?;
            let Some(intent) = state.text_intents().get(path) else {
                return Ok(None);
            };
            if carried.is_none() {
                carried = Some(opfs::read_record_checked(&self.topic, path).await);
            }
            let record = carried.as_ref().expect("record read above");
            let mut written = None;
            let witness = if let (
                ProjectionPhase::Ready {
                    projection,
                    native_parent: None,
                },
                Lookup::Found(rec),
            ) = (intent.phase(), record)
            {
                if record_proves_intent(rec, intent, projection) {
                    Some(self.observe_ready(path, intent, projection).await?)
                } else {
                    None
                }
            } else {
                None
            };
            let mut effect = next_text_effect(Some(intent), record.clone(), witness, None);
            let id = intent.id();
            let projection = || {
                intent
                    .phase()
                    .projection()
                    .ok_or_else(|| error("no staged text revision"))
            };
            let found =
                || checked_record(record.clone())?.ok_or_else(|| error("no checked text record"));
            let fence = ReadyFence::new(self);
            let mut checked_before = None;
            if effect == TextEffect::CheckBefore {
                checked_before = Some(opfs::read_text_path_checked(&self.topic, path).await);
                effect = next_text_effect(
                    Some(intent),
                    record.clone(),
                    witness,
                    checked_before.as_ref().map(|observed| (observed, &fence)),
                );
            }
            let path_owned = path.to_owned();
            crate::perf::measure("recovery:effect-inputs", step);
            let step = crate::perf::start();
            let span = match &effect {
                TextEffect::Stage => "recovery:effect:stage",
                TextEffect::WriteRecord => "recovery:effect:write-record",
                TextEffect::MarkReady(_) => "recovery:effect:mark-ready",
                TextEffect::Project => "recovery:effect:project",
                TextEffect::MarkVisible => "recovery:effect:mark-visible",
                TextEffect::Finish => "recovery:effect:finish",
                _ => "recovery:effect:other",
            };
            let _measure = MeasureOnDrop(span, step);
            match effect {
                TextEffect::Stage => {
                    let observed = match checked_before {
                        Some(observed) => observed,
                        None => opfs::read_text_path_checked(&self.topic, path).await,
                    };
                    let staged =
                        stage_text(intent, observed, new_id(), writer).map_err(|e| error(&e))?;
                    self.update(device, move |s| {
                        s.stage(&path_owned, id, staged).map_err(error)
                    })
                    .await?;
                    checkpoint(self.topic, path, TextBarrier::Staged)?;
                }
                TextEffect::WriteRecord => {
                    let candidate = projection()?.candidate();
                    opfs::write_record_checked(&self.topic, candidate).await?;
                    written = Some(candidate.clone());
                    checkpoint(self.topic, path, TextBarrier::Record)?;
                }
                TextEffect::CheckBefore => return Err(error("missing checked before observation")),
                TextEffect::MarkReady(before) => {
                    let rev = projection()?.id();
                    let record = found()?;
                    self.update(device, move |s| {
                        s.ready(
                            &path_owned,
                            id,
                            rev,
                            ReadyAck {
                                record: &record,
                                native_parent: None,
                                before,
                            },
                        )
                        .map_err(error)
                    })
                    .await?;
                    checkpoint(self.topic, path, TextBarrier::Ready)?;
                }
                TextEffect::Project => {
                    let p = projection()?;
                    let after = intent.checkout(p.after(), p.candidate()).map_err(error)?;
                    match after {
                        Some(text) => {
                            opfs::write_text_path_checked(&self.topic, path, &text).await?
                        }
                        None => {
                            opfs::remove_text_path_checked(&self.topic, path).await?;
                        }
                    }
                    checkpoint(self.topic, path, TextBarrier::Project)?;
                }
                TextEffect::MarkVisible => {
                    let rev = projection()?.id();
                    let record = found()?;
                    self.update(device, move |s| {
                        s.visible(
                            &path_owned,
                            id,
                            rev,
                            VisibleAck {
                                record: &record,
                                witness: ProjectionWitness::Installed,
                            },
                        )
                        .map_err(error)
                    })
                    .await?;
                    checkpoint(self.topic, path, TextBarrier::Visible)?;
                }
                TextEffect::Finish => {
                    let p = projection()?;
                    let (notify, observe_again) =
                        if !matches!(intent.phase(), ProjectionPhase::Visible(_)) {
                            // No checkout was installed. Observe it only after committing and
                            // importing the metadata so the save has the correct causal base.
                            (None, true)
                        } else {
                            let installed =
                                intent.checkout(p.after(), p.candidate()).map_err(error)?;
                            let current = observed_text(
                                opfs::read_text_path_checked(&self.topic, path).await,
                            )?;
                            let observe_again = current != installed;
                            let notify = match installed {
                                Some(text) => Change::Write {
                                    path: path_owned.clone(),
                                    bytes: text.into_bytes(),
                                },
                                None => Change::Remove {
                                    path: path_owned.clone(),
                                },
                            };
                            (Some(notify), observe_again)
                        };
                    let rev = p.id();
                    let record = found()?;
                    let writer = writer.to_owned();
                    let rebirths = rebirths.clone();
                    let (_, completion) = self
                        .access(device, true, move |state| {
                            let mut s = state.ok_or_else(|| error("missing recovery journal during finish"))?;
                            s.finish(&path_owned, id, rev, &record).map_err(error)?;
                            // Check cuts after crediting the exact redo. Keep the path reserved
                            // across crashes by committing a follow-up in the same IDB update.
                            if let Some(lease) = redo_lease.filter(|_| !s.cuts().is_empty()) {
                                let mut committed = Syncer::new(writer);
                                committed.import_committed_text(&record).map_err(error)?;
                                let draft = committed
                                    .draft_text(
                                        &path_owned,
                                        committed.committed_text_base(&path_owned),
                                        // StartupScan only plans compensation; it never allocates a rebirth.
                                        DraftTextInput::StartupScan,
                                        s.cuts(),
                                        true,
                                        new_id(),
                                        &mut rebirths.borrow_mut(),
                                    )
                                    .map_err(|e| error(&e))?;
                                if let TextDraft::Planned(next) = draft {
                                    if !lease {
                                        // No put: retain the old intent and cuts together until
                                        // a lease holder can reconcile in the same transaction.
                                        return Ok((None, None));
                                    }
                                    s.plan(*next).map_err(error)?;
                                    return Ok((Some(s), Some((record, true))));
                                }
                            }
                            Ok((Some(s), Some((record, false))))
                        })
                        .await?;
                    let Some((record, reconciles)) = completion else {
                        return Ok(Some(TextOutcome::AwaitingCompensator));
                    };
                    checkpoint(self.topic, path, TextBarrier::Finish)?;
                    if reconciles {
                        continue;
                    }
                    return Ok(Some(TextOutcome::Committed {
                        record,
                        notify,
                        resync: false,
                        observe_again,
                    }));
                }
                TextEffect::Blocked(e) => return Err(error(&e)),
                TextEffect::Done => return Ok(None),
            }
            if let Some(written) = written {
                carried = Some(Lookup::Found(written));
            }
        }
        Err(error("recovery transition batch exhausted"))
    }

    async fn observe_ready(
        &self,
        path: &str,
        intent: &TextIntent,
        p: &Projection,
    ) -> Result<ProjectionWitness, JsValue> {
        let observed = observed_text(opfs::read_text_path_checked(&self.topic, path).await)?;
        let before = intent.checkout(p.before(), p.candidate()).map_err(error)?;
        let after = intent.checkout(p.after(), p.candidate()).map_err(error)?;
        if observed == after {
            Ok(ProjectionWitness::Installed)
        } else if observed == before || (before.is_none() && observed.as_deref() == Some("")) {
            Ok(ProjectionWitness::NotInstalled)
        } else {
            Err(error("file matches neither recovery checkout"))
        }
    }
}

fn pending_save(saved: bool) -> TextOutcome {
    TextOutcome::NoChange {
        record: None,
        resync_for_record: None,
        replies: Vec::new(),
        saved,
        pending: true,
    }
}

fn no_change(record: Option<DurablePath>, saved: bool) -> TextOutcome {
    TextOutcome::NoChange {
        record,
        resync_for_record: None,
        replies: Vec::new(),
        saved,
        pending: false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextBarrier {
    Planned,
    Staged,
    Record,
    Ready,
    Project,
    Visible,
    Finish,
    ProducerFence,
}

#[cfg(test)]
thread_local! {
    static STOP_AFTER: RefCell<Option<([u8; 32], String, TextBarrier)>> = const { RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn stop_after(topic: [u8; 32], path: &str, barrier: TextBarrier) {
    STOP_AFTER.with(|s| assert!(s.replace(Some((topic, path.to_owned(), barrier))).is_none()));
}

fn checkpoint(_topic: [u8; 32], _path: &str, _barrier: TextBarrier) -> Result<(), JsValue> {
    #[cfg(test)]
    if STOP_AFTER.with(|s| {
        let mut s = s.borrow_mut();
        s.as_ref()
            .is_some_and(|(t, p, b)| (*t, p.as_str(), *b) == (_topic, _path, _barrier))
            && s.take().is_some()
    }) {
        return Err(error(&format!("interrupted after {_barrier:?}")));
    }
    Ok(())
}
