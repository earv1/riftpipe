//! Sans-I/O recovery coordinator, pure hold/alias tracking state, and
//! producer-fence decisions unifying native and browser text recovery.

use std::collections::{BTreeMap, BTreeSet};

use crate::security::identity::DeviceId;
use crate::sync::{Change, DurablePath, SyncMsg};

use super::retry::{RetryQueue, RetryReason, RETRY_BATCH_SIZE};
use super::witness::{
    can_publish_path, checked_publication, evaluate_finish_checkout, plan_finish_reconciliation,
    FinishReconciliation,
};
use super::{
    next_text_effect, record_proves_intent, stage_text, IntentId, Lookup, NativeParent,
    ProjectionId, ProjectionPhase, ProjectionWitness, ReadyAck, ReadyFence, RebirthCounter,
    RecoveryState, TextEffect, TextIntent, VisibleAck, VisibleBase,
};

/// Upper bound on recovery state-machine transitions executed in a single
/// resume batch before reporting exhaustion.
pub const MAX_RESUME_STEPS: usize = 16;

/// Pure hold, draft, deferred-input, follow-up, and confirmed-delete tracking
/// state for a board's text recovery coordinator.
///
/// Native adapters wrap this alongside OS file locks, filesystem alias checks,
/// and test fault-injection hooks.
#[derive(Clone, Debug, Default)]
pub struct HoldState {
    pub unknown: bool,
    pub rescan_records: bool,
    pub reserved: BTreeSet<String>,
    pub checkout_holds: BTreeSet<String>,
    pub drafts: BTreeMap<String, TextIntent>,
    pub blocked: BTreeSet<String>,
    pub deferred: BTreeSet<String>,
    pub follow_up: BTreeSet<String>,
    pub confirmed_missing: BTreeSet<String>,
    pub confirmed_deletes: BTreeSet<String>,
    pub releases: u64,
}

impl HoldState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether `path` is directly held by any active intent, blocked state,
    /// in-memory draft, pending confirmed delete, or filesystem checkout hold.
    pub fn is_held(&self, path: &str) -> bool {
        self.reserved.contains(path)
            || self.blocked.contains(path)
            || self.drafts.contains_key(path)
            || self.confirmed_deletes.contains(path)
            || self.checkout_holds.contains(path)
    }

    /// Whether any path on the board currently has an active hold.
    pub fn has_any_held(&self) -> bool {
        !self.reserved.is_empty()
            || !self.blocked.is_empty()
            || !self.drafts.is_empty()
            || !self.confirmed_deletes.is_empty()
            || !self.checkout_holds.is_empty()
    }

    /// Whether `path` is currently reserved by a durable intent or an unpersisted
    /// draft (cannot accept concurrent admission).
    pub fn is_busy(&self, path: &str) -> bool {
        self.reserved.contains(path) || self.drafts.contains_key(path)
    }

    /// Whether `path` must be blocked from admission/publication given its
    /// filesystem/path classification predicates.
    pub fn blocks_path(
        &self,
        path: &str,
        resembles_text: bool,
        traverses_symlink: bool,
        is_alias: bool,
    ) -> bool {
        (self.unknown && (resembles_text || traverses_symlink))
            || self.is_held(path)
            || (self.has_any_held() && is_alias)
    }

    /// Pure publication-gate check for a canonical path without filesystem alias
    /// ambiguity.
    pub fn can_publish_path(&self, path: &str) -> bool {
        !self.unknown && !self.is_held(path)
    }

    /// Whether any recovery retry or rescan work remains pending.
    pub fn has_pending_work(&self) -> bool {
        self.unknown
            || !self.reserved.is_empty()
            || !self.blocked.is_empty()
            || !self.drafts.is_empty()
            || !self.follow_up.is_empty()
            || !self.deferred.is_empty()
            || !self.confirmed_deletes.is_empty()
    }

    /// All currently held paths across every hold set.
    pub fn held_paths(&self) -> BTreeSet<String> {
        self.reserved
            .iter()
            .chain(&self.blocked)
            .chain(self.drafts.keys())
            .chain(&self.confirmed_deletes)
            .chain(&self.checkout_holds)
            .cloned()
            .collect()
    }

    /// All paths requiring a retry pass.
    pub fn retry_paths(&self) -> BTreeSet<String> {
        self.reserved
            .iter()
            .chain(&self.blocked)
            .chain(self.drafts.keys())
            .chain(&self.follow_up)
            .chain(&self.deferred)
            .chain(&self.confirmed_deletes)
            .cloned()
            .collect()
    }

    /// Paths whose absence on disk should be tracked for confirmed deletion.
    pub fn missing_candidates(&self) -> BTreeSet<String> {
        self.blocked.iter().chain(&self.reserved).cloned().collect()
    }

    /// Reconcile hold sets against a freshly loaded `RecoveryState` and any
    /// adapter-detected checkout holds (e.g. uncommitted projection files).
    ///
    /// Returns `true` if the journal transitioned from `unknown` to known
    /// (requiring callers to rescan canonical records).
    pub fn sync_loaded_state(
        &mut self,
        state: &RecoveryState,
        holds: BTreeSet<String>,
    ) -> bool {
        let was_unknown = self.unknown;
        if was_unknown {
            self.unknown = false;
            self.rescan_records = true;
            self.releases += 1;
        }
        self.reserved.extend(state.text_intents().keys().cloned());
        self.reserved.extend(holds.iter().cloned());
        self.checkout_holds = holds;
        was_unknown
    }

    /// Mark the journal state unknown (e.g. unreadable recovery file). Returns
    /// `true` on the initial transition into `unknown`.
    pub fn mark_unknown(&mut self) -> bool {
        let first = !self.unknown;
        self.unknown = true;
        first
    }

    /// Mark `path` blocked. Returns `true` if newly inserted.
    pub fn mark_blocked(&mut self, path: &str) -> bool {
        self.blocked.insert(path.to_owned())
    }

    /// Transition an empty-over-tomb path out of `reserved` into `blocked`.
    pub fn mark_empty_over_tomb_blocked(&mut self, path: &str) -> bool {
        self.reserved.remove(path);
        self.blocked.insert(path.to_owned())
    }

    /// Reserve `path` in memory (and remove any superseded in-memory draft).
    pub fn note_intent_planned(&mut self, path: &str) {
        self.drafts.remove(path);
        self.reserved.insert(path.to_owned());
    }

    /// Retain an unpersisted draft for retry on the next tick.
    pub fn insert_draft(&mut self, path: &str, intent: TextIntent) {
        self.drafts.insert(path.to_owned(), intent);
    }

    /// Discard an in-memory draft whose cut updates went stale and schedule a
    /// deferred follow-up resync.
    pub fn note_draft_stale_cuts(&mut self, path: &str) {
        self.drafts.remove(path);
        self.deferred.insert(path.to_owned());
        self.follow_up.insert(path.to_owned());
    }

    /// Note that an inbound message arrived while `path` was held.
    pub fn note_deferred(&mut self, path: &str) {
        self.deferred.insert(path.to_owned());
    }

    /// Note that a recovery intent committed for `path`; enqueue follow-up
    /// observation when required (e.g. metadata-only Restore/SavedDelete or
    /// concurrent edit during projection).
    pub fn note_committed(&mut self, path: &str, observe_again: bool) {
        if observe_again {
            self.follow_up.insert(path.to_owned());
        }
    }

    /// Clear confirmed-missing state once a checkout has been installed.
    pub fn note_installed(&mut self, path: &str) {
        self.confirmed_missing.remove(path);
    }

    pub fn mark_confirmed_missing(&mut self, path: &str) {
        self.confirmed_missing.insert(path.to_owned());
    }

    pub fn mark_confirmed_delete(&mut self, path: &str) {
        self.confirmed_deletes.insert(path.to_owned());
    }

    pub fn take_confirmed_delete(&mut self, path: &str) -> bool {
        self.confirmed_deletes.remove(path)
    }

    pub fn retain_confirmed_missing(&mut self, mut still_missing: impl FnMut(&str) -> bool) {
        self.confirmed_missing.retain(|p| still_missing(p));
    }

    /// Release `reserved` and `blocked` holds on `path` after a clean or
    /// committed pass. Returns `true` if a `SyncMsg::Resync` should be emitted
    /// because inbound messages were deferred while `path` was held.
    pub fn release(&mut self, path: &str) -> bool {
        let was_reserved = self.reserved.remove(path);
        let was_blocked = self.blocked.remove(path);
        if was_reserved || was_blocked {
            self.releases += 1;
        }
        self.deferred.remove(path)
    }

    /// Consume the `rescan_records` flag once canonical records have been
    /// rescanned.
    pub fn take_rescan_records(&mut self) -> bool {
        std::mem::take(&mut self.rescan_records)
    }

    /// Whether an incoming `Restore` may retry a blocked empty-over-tomb path.
    pub fn can_retry_restore_over_empty_tomb(
        &self,
        path: &str,
        incoming_restore: bool,
        is_tombstoned: bool,
    ) -> bool {
        incoming_restore && !self.is_busy(path) && self.blocked.contains(path) && is_tombstoned
    }
}

/// Pure decision for fencing a local browser save/remove against an active
/// `TextIntent`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProducerFenceDecision {
    /// Visible base is immediately known without normalizing a `Ready` phase.
    Resolved(VisibleBase),
    /// The intent is `Ready` and requires `RecoveryState::normalize_for_producer`
    /// against a checked observation of the visible file.
    NormalizeReady {
        id: IntentId,
        revision: ProjectionId,
        before: VisibleBase,
        after: VisibleBase,
    },
    /// The canonical record failed to prove the active `Visible` or `Ready` phase.
    Unproven(&'static str),
}

/// Decide how a local producer should fence against an active `TextIntent`
/// given the checked canonical `record`.
pub fn decide_producer_fence(
    intent: &TextIntent,
    record: Option<&DurablePath>,
) -> ProducerFenceDecision {
    match intent.phase() {
        ProjectionPhase::Planned { previous } => ProducerFenceDecision::Resolved(
            previous
                .as_ref()
                .map_or(intent.initial_visible(), |p| p.before())
                .clone(),
        ),
        ProjectionPhase::Staged(p) => ProducerFenceDecision::Resolved(p.before().clone()),
        ProjectionPhase::Visible(p) => {
            if record.is_some_and(|rec| record_proves_intent(rec, intent, p)) {
                ProducerFenceDecision::Resolved(p.after().clone())
            } else {
                ProducerFenceDecision::Unproven("installed record failed producer verification")
            }
        }
        ProjectionPhase::Ready { projection: p, .. } => {
            if record.is_some() {
                ProducerFenceDecision::NormalizeReady {
                    id: intent.id(),
                    revision: p.id(),
                    before: p.before().clone(),
                    after: p.after().clone(),
                }
            } else {
                ProducerFenceDecision::Unproven("Ready record missing during producer fence")
            }
        }
    }
}

/// Input events fed into [`RecoveryCoordinator::step`].
pub enum RecoveryInput {
    /// Synchronize the coordinator with a loaded journal and adapter-detected
    /// checkout holds.
    SyncJournal {
        state: RecoveryState,
        checkout_holds: BTreeSet<String>,
    },
    /// The recovery journal could not be read; block text publication until
    /// a clean read succeeds.
    JournalUnreadable,
    /// Plan a newly drafted intent into the recovery journal.
    PlanIntent {
        path: String,
        intent: Box<TextIntent>,
    },
    /// Advance an active intent by one recovery step.
    StepIntent {
        path: String,
        record: Lookup<DurablePath>,
        witness: Option<ProjectionWitness>,
        checked_before: Option<Lookup<String>>,
        native_parent: Option<NativeParent>,
        stage_id: ProjectionId,
        writer: String,
    },
    /// Fence a local save/remove against an active intent.
    FenceLocalProducer {
        path: String,
        record: Option<DurablePath>,
    },
    /// Finish a `Visible` or metadata-only intent, credit cuts, check for
    /// follow-up compensation, release holds, and filter publication messages.
    FinishIntent {
        path: String,
        record: DurablePath,
        current_visible: Option<String>,
        writer: String,
        can_plan_undo: bool,
        next_id: IntentId,
        replies: Vec<SyncMsg>,
    },
    /// Check the publication gate before emitting messages for `path`.
    RequestPublication {
        path: String,
        messages: Vec<SyncMsg>,
        cached_matches_canonical: bool,
    },
    /// Trigger a retry/sweep pass at explicit timestamp `now_ms`.
    TriggerRetry {
        reason: RetryReason,
        discovered: Option<BTreeSet<String>>,
        now_ms: u64,
    },
    /// Record the outcome of attempting one path during a retry pass.
    PathAttempted {
        path: String,
        still_held: bool,
        awaiting_compensator: bool,
    },
}

/// Explicit I/O and state-propagation effects emitted by
/// [`RecoveryCoordinator::step`].
pub enum CoordinatorEffect {
    /// Load/observe the visible file (and/or canonical record) for `path`.
    LoadPath { path: String },
    /// Atomically write the canonical durable record for `path`.
    WriteRecord { path: String, record: DurablePath },
    /// Project (write or remove) the visible file checkout for `path`.
    WriteVisible { path: String, content: Option<String> },
    /// Persist the updated [`RecoveryState`] journal before continuing.
    PersistState { path: String },
    /// Publish gate-approved sync messages for `path`.
    Publish { path: String, messages: Vec<SyncMsg> },
    /// Deliver the producer-fence decision for a local write/remove.
    FenceProducer {
        path: String,
        decision: ProducerFenceDecision,
    },
    /// Update held status for `path` (true = blocked from publication/admission).
    SetPathHeld { path: String, held: bool },
    /// Execute a retry/sweep batch at explicit timestamp `now_ms`.
    ScheduleSweep {
        reason: RetryReason,
        list_paths: bool,
        batch: Vec<String>,
        now_ms: u64,
    },
    /// Notify the app/UI of a committed visible checkout change.
    EmitChange { change: Change },
    /// Wake sibling tabs to run a compensator lease holder for `path`.
    WakeCompensator { path: String },
    /// Report a blocking recovery failure for `path`.
    Blocked { path: String, reason: String },
}

/// Sans-I/O recovery coordinator combining the durable [`RecoveryState`]
/// journal, pure [`HoldState`], [`RetryQueue`], and session [`RebirthCounter`].
#[derive(Debug)]
pub struct RecoveryCoordinator {
    pub state: RecoveryState,
    pub holds: HoldState,
    pub queue: RetryQueue,
    pub rebirths: RebirthCounter,
}

impl RecoveryCoordinator {
    pub fn new(topic: [u8; 32], device: DeviceId) -> Self {
        Self {
            state: RecoveryState::new(topic, device),
            holds: HoldState::new(),
            queue: RetryQueue::new(),
            rebirths: RebirthCounter::default(),
        }
    }

    pub fn from_state(state: RecoveryState) -> Self {
        let mut coord = Self {
            state,
            holds: HoldState::new(),
            queue: RetryQueue::new(),
            rebirths: RebirthCounter::default(),
        };
        let state_snapshot = coord.state.clone();
        coord.holds.sync_loaded_state(&state_snapshot, BTreeSet::new());
        coord
    }

    /// Compute the complete set of currently blocked paths (retry queue +
    /// journal intents + local holds).
    pub fn blocked_paths(&self) -> BTreeSet<String> {
        let mut blocked = self.queue.blocked_with_intents(&self.state);
        blocked.extend(self.holds.held_paths());
        blocked
    }

    /// Pure publication-gate check for `path`.
    pub fn can_publish(&self, path: &str, cached_matches_canonical: bool) -> bool {
        if self.holds.unknown {
            return false;
        }
        let blocked = self.blocked_paths();
        can_publish_path(path, &blocked, Some(&self.state), cached_matches_canonical)
    }

    /// Process one [`RecoveryInput`] and return the ordered list of
    /// [`CoordinatorEffect`]s the adapter must execute.
    pub fn step(&mut self, input: RecoveryInput) -> Vec<CoordinatorEffect> {
        match input {
            RecoveryInput::SyncJournal {
                state,
                checkout_holds,
            } => {
                self.state = state;
                self.holds
                    .sync_loaded_state(&self.state, checkout_holds);
                self.blocked_paths()
                    .into_iter()
                    .map(|path| CoordinatorEffect::SetPathHeld { path, held: true })
                    .collect()
            }
            RecoveryInput::JournalUnreadable => {
                self.holds.mark_unknown();
                self.queue.note_retry_failed();
                Vec::new()
            }
            RecoveryInput::PlanIntent { path, intent } => match self.state.plan(*intent) {
                Ok(()) => {
                    self.holds.note_intent_planned(&path);
                    self.queue.mark_retry(path.clone());
                    vec![
                        CoordinatorEffect::SetPathHeld {
                            path: path.clone(),
                            held: true,
                        },
                        CoordinatorEffect::PersistState { path },
                    ]
                }
                Err(reason) => {
                    self.holds.mark_blocked(&path);
                    self.queue.mark_retry(path.clone());
                    vec![
                        CoordinatorEffect::SetPathHeld {
                            path: path.clone(),
                            held: true,
                        },
                        CoordinatorEffect::Blocked {
                            path,
                            reason: reason.to_owned(),
                        },
                    ]
                }
            },
            RecoveryInput::FenceLocalProducer { path, record } => {
                let decision = match self.state.text_intents().get(&path) {
                    Some(intent) => decide_producer_fence(intent, record.as_ref()),
                    None => ProducerFenceDecision::Unproven("no active text intent to fence"),
                };
                vec![CoordinatorEffect::FenceProducer { path, decision }]
            }
            RecoveryInput::StepIntent {
                path,
                record,
                witness,
                checked_before,
                native_parent,
                stage_id,
                writer,
            } => self.step_intent(
                path,
                record,
                witness,
                checked_before,
                native_parent,
                stage_id,
                &writer,
            ),
            RecoveryInput::FinishIntent {
                path,
                record,
                current_visible,
                writer,
                can_plan_undo,
                next_id,
                replies,
            } => self.finish_intent(
                path,
                record,
                current_visible.as_deref(),
                &writer,
                can_plan_undo,
                next_id,
                replies,
            ),
            RecoveryInput::RequestPublication {
                path,
                messages,
                cached_matches_canonical,
            } => {
                if !self.can_publish(&path, cached_matches_canonical) {
                    self.queue.mark_retry(path.clone());
                    return vec![CoordinatorEffect::SetPathHeld { path, held: true }];
                }
                let blocked = self.blocked_paths();
                let filtered: Vec<SyncMsg> = messages
                    .into_iter()
                    .filter_map(|msg| checked_publication(msg, &blocked))
                    .collect();
                if filtered.is_empty() {
                    Vec::new()
                } else {
                    vec![CoordinatorEffect::Publish {
                        path,
                        messages: filtered,
                    }]
                }
            }
            RecoveryInput::TriggerRetry {
                reason,
                discovered,
                now_ms,
            } => {
                let list_paths = self.queue.begin_retry(reason);
                let had_discovered = discovered.is_some();
                if let Some(paths) = discovered {
                    self.queue.seed_sweep(paths);
                }
                let mut blocked = self.queue.blocked_with_intents(&self.state);
                blocked.extend(self.holds.retry_paths());
                let batch = self.queue.next_batch(&blocked, RETRY_BATCH_SIZE);
                vec![CoordinatorEffect::ScheduleSweep {
                    reason,
                    list_paths: list_paths && !had_discovered,
                    batch,
                    now_ms,
                }]
            }
            RecoveryInput::PathAttempted {
                path,
                still_held,
                awaiting_compensator,
            } => {
                self.queue.note_attempted(&path);
                self.queue.finish_sweep_if_empty();
                let mut effects = Vec::new();
                if awaiting_compensator {
                    let wake = self.queue.mark_awaiting_compensator(path.clone());
                    effects.push(CoordinatorEffect::SetPathHeld {
                        path: path.clone(),
                        held: true,
                    });
                    if wake {
                        effects.push(CoordinatorEffect::WakeCompensator { path });
                    }
                } else if still_held {
                    self.queue.mark_retry(path.clone());
                    effects.push(CoordinatorEffect::SetPathHeld { path, held: true });
                } else {
                    self.queue.clear_path(&path);
                    self.holds.release(&path);
                    effects.push(CoordinatorEffect::SetPathHeld { path, held: false });
                }
                effects
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn step_intent(
        &mut self,
        path: String,
        record: Lookup<DurablePath>,
        witness: Option<ProjectionWitness>,
        checked_before: Option<Lookup<String>>,
        native_parent: Option<NativeParent>,
        stage_id: ProjectionId,
        writer: &str,
    ) -> Vec<CoordinatorEffect> {
        let Some(intent) = self.state.text_intents().get(&path).cloned() else {
            return Vec::new();
        };
        let fence = ReadyFence::new(&());
        let effect = next_text_effect(
            Some(&intent),
            record.clone(),
            witness,
            checked_before.as_ref().map(|obs| (obs, &fence)),
        );
        let id = intent.id();
        match effect {
            TextEffect::CheckBefore => vec![CoordinatorEffect::LoadPath { path }],
            TextEffect::Stage => {
                let Some(observed) = checked_before else {
                    return vec![CoordinatorEffect::LoadPath { path }];
                };
                match stage_text(&intent, observed, stage_id, writer)
                    .and_then(|staged| {
                        self.state
                            .stage(&path, id, staged)
                            .map_err(str::to_owned)
                    }) {
                    Ok(()) => vec![CoordinatorEffect::PersistState { path }],
                    Err(reason) => self.block_path(path, reason),
                }
            }
            TextEffect::WriteRecord => {
                let Some(projection) = intent.phase().projection() else {
                    return self.block_path(path, "no staged text revision".into());
                };
                vec![CoordinatorEffect::WriteRecord {
                    path,
                    record: projection.candidate().clone(),
                }]
            }
            TextEffect::MarkReady(before) => {
                let Some(projection) = intent.phase().projection() else {
                    return self.block_path(path, "no staged text revision".into());
                };
                let Lookup::Found(ref rec) = record else {
                    return self.block_path(path, "no checked text record".into());
                };
                match self.state.ready(
                    &path,
                    id,
                    projection.id(),
                    ReadyAck {
                        record: rec,
                        native_parent,
                        before,
                    },
                ) {
                    Ok(()) => vec![CoordinatorEffect::PersistState { path }],
                    Err(reason) => self.block_path(path, reason.to_owned()),
                }
            }
            TextEffect::Project => {
                let Some(projection) = intent.phase().projection() else {
                    return self.block_path(path, "no staged text revision".into());
                };
                match intent.checkout(projection.after(), projection.candidate()) {
                    Ok(content) => vec![CoordinatorEffect::WriteVisible { path, content }],
                    Err(reason) => self.block_path(path, reason.to_owned()),
                }
            }
            TextEffect::MarkVisible => {
                let Some(projection) = intent.phase().projection() else {
                    return self.block_path(path, "no staged text revision".into());
                };
                let Lookup::Found(ref rec) = record else {
                    return self.block_path(path, "no checked text record".into());
                };
                match self.state.visible(
                    &path,
                    id,
                    projection.id(),
                    VisibleAck {
                        record: rec,
                        witness: ProjectionWitness::Installed,
                    },
                ) {
                    Ok(()) => vec![CoordinatorEffect::PersistState { path }],
                    Err(reason) => self.block_path(path, reason.to_owned()),
                }
            }
            TextEffect::Finish => vec![CoordinatorEffect::PersistState { path }],
            TextEffect::Blocked(reason) => self.block_path(path, reason),
            TextEffect::Done => Vec::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_intent(
        &mut self,
        path: String,
        record: DurablePath,
        current_visible: Option<&str>,
        writer: &str,
        can_plan_undo: bool,
        next_id: IntentId,
        mut replies: Vec<SyncMsg>,
    ) -> Vec<CoordinatorEffect> {
        let Some(intent) = self.state.text_intents().get(&path).cloned() else {
            return Vec::new();
        };
        let Some(projection) = intent.phase().projection() else {
            return self.block_path(path, "no staged text revision".into());
        };
        let checkout = match evaluate_finish_checkout(&path, &intent, projection, current_visible) {
            Ok(checkout) => checkout,
            Err(reason) => return self.block_path(path, reason.to_owned()),
        };
        let mut next_state = self.state.clone();
        if let Err(reason) = next_state.finish(&path, intent.id(), projection.id(), &record) {
            return self.block_path(path, reason.to_owned());
        }
        let reconciliation = match plan_finish_reconciliation(
            &next_state,
            &path,
            writer,
            &record,
            can_plan_undo,
            next_id,
            &mut self.rebirths,
        ) {
            Ok(rec) => rec,
            Err(reason) => return self.block_path(path, reason),
        };
        match reconciliation {
            FinishReconciliation::AwaitingCompensator => {
                // Retain the old intent and cuts together until a lease holder reconciles.
                let wake = self.queue.mark_awaiting_compensator(path.clone());
                let mut effects = vec![CoordinatorEffect::SetPathHeld {
                    path: path.clone(),
                    held: true,
                }];
                if wake {
                    effects.push(CoordinatorEffect::WakeCompensator { path });
                }
                effects
            }
            FinishReconciliation::Reconcile(next_intent) => {
                if let Err(reason) = next_state.plan(*next_intent) {
                    return self.block_path(path, reason.to_owned());
                }
                self.state = next_state;
                self.holds.note_intent_planned(&path);
                self.queue.mark_retry(path.clone());
                vec![
                    CoordinatorEffect::PersistState { path: path.clone() },
                    CoordinatorEffect::SetPathHeld { path, held: true },
                ]
            }
            FinishReconciliation::Complete => {
                self.state = next_state;
                self.holds.note_committed(&path, checkout.observe_again);
                let needs_resync = self.holds.release(&path);
                self.queue.clear_path(&path);
                if needs_resync {
                    replies.push(SyncMsg::Resync { path: path.clone() });
                }
                let blocked = self.blocked_paths();
                let publish: Vec<SyncMsg> = replies
                    .into_iter()
                    .filter_map(|msg| checked_publication(msg, &blocked))
                    .collect();
                let mut effects = vec![
                    CoordinatorEffect::PersistState { path: path.clone() },
                    CoordinatorEffect::SetPathHeld {
                        path: path.clone(),
                        held: false,
                    },
                ];
                if let Some(change) = checkout.notify {
                    effects.push(CoordinatorEffect::EmitChange { change });
                }
                if !publish.is_empty() {
                    effects.push(CoordinatorEffect::Publish {
                        path,
                        messages: publish,
                    });
                }
                effects
            }
        }
    }

    fn block_path(&mut self, path: String, reason: String) -> Vec<CoordinatorEffect> {
        self.holds.mark_blocked(&path);
        self.queue.mark_retry(path.clone());
        vec![
            CoordinatorEffect::SetPathHeld {
                path: path.clone(),
                held: true,
            },
            CoordinatorEffect::Blocked { path, reason },
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::recovery::{DraftTextInput, TextDraft};
    use crate::sync::Syncer;

    const PATH: &str = "card.md";

    fn draft_create_intent(text: &str, id: IntentId) -> TextIntent {
        let syncer = Syncer::new("writer");
        match syncer
            .draft_text(
                PATH,
                VisibleBase::Missing,
                DraftTextInput::LocalSnapshot(text),
                &BTreeMap::new(),
                true,
                id,
                &mut RebirthCounter::default(),
            )
            .unwrap()
        {
            TextDraft::Planned(intent) => *intent,
            _ => panic!("expected Planned"),
        }
    }

    #[test]
    fn hold_state_tracks_aliases_unknown_and_deferred_resync() {
        let mut holds = HoldState::new();
        assert!(!holds.has_pending_work());
        assert!(holds.can_publish_path(PATH));

        // Unknown journal blocks text-resembling paths and symlinks, not ordinary JSON.
        assert!(holds.mark_unknown());
        assert!(!holds.mark_unknown());
        assert!(holds.blocks_path(PATH, true, false, false));
        assert!(holds.blocks_path("meta.json", false, true, false));
        assert!(!holds.blocks_path("meta.json", false, false, false));
        assert!(!holds.can_publish_path(PATH));

        // Loading a clean journal clears unknown and triggers a record rescan.
        let state = RecoveryState::new([1; 32], [2; 32]);
        assert!(holds.sync_loaded_state(&state, BTreeSet::new()));
        assert!(!holds.unknown);
        assert!(holds.take_rescan_records());
        assert!(!holds.take_rescan_records());

        // Holding a path blocks direct access and aliases, and releases Resync when deferred.
        holds.note_intent_planned(PATH);
        holds.note_deferred(PATH);
        assert!(holds.blocks_path(PATH, true, false, false));
        assert!(holds.blocks_path("CARD.MD", true, false, true));
        assert!(!holds.can_publish_path(PATH));

        assert!(holds.release(PATH), "deferred path must trigger Resync on release");
        assert!(!holds.release(PATH));
        assert!(holds.can_publish_path(PATH));
        assert_eq!(holds.releases, 2);

        // Empty-over-tomb restore retry rule.
        holds.mark_empty_over_tomb_blocked(PATH);
        assert!(holds.can_retry_restore_over_empty_tomb(PATH, true, true));
        assert!(!holds.can_retry_restore_over_empty_tomb(PATH, false, true));
        assert!(!holds.can_retry_restore_over_empty_tomb(PATH, true, false));
    }

    #[test]
    fn coordinator_steps_full_create_lifecycle_and_fences_publication() {
        let mut coord = RecoveryCoordinator::new([4; 32], [9; 32]);
        let intent = draft_create_intent("hello world", [1; 16]);

        // 1. Plan intent -> holds path and requests state persistence.
        let effects = coord.step(RecoveryInput::PlanIntent {
            path: PATH.into(),
            intent: Box::new(intent),
        });
        assert!(matches!(
            effects.as_slice(),
            [
                CoordinatorEffect::SetPathHeld { path: p1, held: true },
                CoordinatorEffect::PersistState { path: p2 },
            ] if p1 == PATH && p2 == PATH
        ));
        assert!(!coord.can_publish(PATH, true));

        // Publication attempt while held is fenced and returns SetPathHeld.
        let pub_effects = coord.step(RecoveryInput::RequestPublication {
            path: PATH.into(),
            messages: vec![SyncMsg::Resync { path: PATH.into() }],
            cached_matches_canonical: true,
        });
        assert!(matches!(
            pub_effects.as_slice(),
            [CoordinatorEffect::SetPathHeld { path, held: true }] if path == PATH
        ));

        // 2. Step without checked_before -> asks to LoadPath.
        let effects = coord.step(RecoveryInput::StepIntent {
            path: PATH.into(),
            record: Lookup::Missing,
            witness: None,
            checked_before: None,
            native_parent: None,
            stage_id: [2; 16],
            writer: "writer".into(),
        });
        assert!(matches!(
            effects.as_slice(),
            [CoordinatorEffect::LoadPath { path }] if path == PATH
        ));

        // 3. Stage with Missing observation -> PersistState.
        let effects = coord.step(RecoveryInput::StepIntent {
            path: PATH.into(),
            record: Lookup::Missing,
            witness: None,
            checked_before: Some(Lookup::Missing),
            native_parent: None,
            stage_id: [2; 16],
            writer: "writer".into(),
        });
        assert!(matches!(
            effects.as_slice(),
            [CoordinatorEffect::PersistState { path }] if path == PATH
        ));

        // 4. WriteRecord.
        let effects = coord.step(RecoveryInput::StepIntent {
            path: PATH.into(),
            record: Lookup::Missing,
            witness: None,
            checked_before: None,
            native_parent: None,
            stage_id: [2; 16],
            writer: "writer".into(),
        });
        let [CoordinatorEffect::WriteRecord { record, .. }] = effects.as_slice() else {
            panic!("expected WriteRecord");
        };
        let record = record.clone();

        // 5. MarkReady requires checked_before -> first LoadPath, then PersistState.
        let effects = coord.step(RecoveryInput::StepIntent {
            path: PATH.into(),
            record: Lookup::Found(record.clone()),
            witness: None,
            checked_before: None,
            native_parent: None,
            stage_id: [2; 16],
            writer: "writer".into(),
        });
        assert!(matches!(
            effects.as_slice(),
            [CoordinatorEffect::LoadPath { path }] if path == PATH
        ));

        let effects = coord.step(RecoveryInput::StepIntent {
            path: PATH.into(),
            record: Lookup::Found(record.clone()),
            witness: None,
            checked_before: Some(Lookup::Missing),
            native_parent: None,
            stage_id: [2; 16],
            writer: "writer".into(),
        });
        assert!(matches!(
            effects.as_slice(),
            [CoordinatorEffect::PersistState { path }] if path == PATH
        ));

        // Producer fence during Ready returns NormalizeReady when record is present, Unproven when missing.
        let fence_ok = coord.step(RecoveryInput::FenceLocalProducer {
            path: PATH.into(),
            record: Some(record.clone()),
        });
        assert!(matches!(
            fence_ok.as_slice(),
            [CoordinatorEffect::FenceProducer {
                decision: ProducerFenceDecision::NormalizeReady { .. },
                ..
            }]
        ));
        let fence_missing = coord.step(RecoveryInput::FenceLocalProducer {
            path: PATH.into(),
            record: None,
        });
        assert!(matches!(
            fence_missing.as_slice(),
            [CoordinatorEffect::FenceProducer {
                decision: ProducerFenceDecision::Unproven(_),
                ..
            }]
        ));

        // 6. Project -> WriteVisible.
        let effects = coord.step(RecoveryInput::StepIntent {
            path: PATH.into(),
            record: Lookup::Found(record.clone()),
            witness: Some(ProjectionWitness::NotInstalled),
            checked_before: None,
            native_parent: None,
            stage_id: [2; 16],
            writer: "writer".into(),
        });
        assert!(matches!(
            effects.as_slice(),
            [CoordinatorEffect::WriteVisible { path, content: Some(c) }] if path == PATH && c == "hello world"
        ));

        // 7. MarkVisible -> PersistState.
        let effects = coord.step(RecoveryInput::StepIntent {
            path: PATH.into(),
            record: Lookup::Found(record.clone()),
            witness: Some(ProjectionWitness::Installed),
            checked_before: None,
            native_parent: None,
            stage_id: [2; 16],
            writer: "writer".into(),
        });
        assert!(matches!(
            effects.as_slice(),
            [CoordinatorEffect::PersistState { path }] if path == PATH
        ));

        // Producer fence during Visible resolves `after` when record matches.
        let fence_vis = coord.step(RecoveryInput::FenceLocalProducer {
            path: PATH.into(),
            record: Some(record.clone()),
        });
        assert!(matches!(
            fence_vis.as_slice(),
            [CoordinatorEffect::FenceProducer {
                decision: ProducerFenceDecision::Resolved(VisibleBase::Present { .. }),
                ..
            }]
        ));

        // 8. FinishIntent -> PersistState, SetPathHeld(false), EmitChange, Publish.
        let effects = coord.step(RecoveryInput::FinishIntent {
            path: PATH.into(),
            record,
            current_visible: Some("hello world".into()),
            writer: "writer".into(),
            can_plan_undo: true,
            next_id: [3; 16],
            replies: vec![SyncMsg::Resync { path: PATH.into() }],
        });
        assert!(matches!(
            effects.as_slice(),
            [
                CoordinatorEffect::PersistState { path: p1 },
                CoordinatorEffect::SetPathHeld { path: p2, held: false },
                CoordinatorEffect::EmitChange { change: Change::Write { path: p3, bytes } },
                CoordinatorEffect::Publish { path: p4, messages },
            ] if p1 == PATH
                && p2 == PATH
                && p3 == PATH
                && bytes == b"hello world"
                && p4 == PATH
                && matches!(messages.as_slice(), [SyncMsg::Resync { path }] if path == PATH)
        ));
        assert!(coord.can_publish(PATH, true));
        assert!(!coord.can_publish(PATH, false));
    }

    #[test]
    fn coordinator_retry_sweep_and_journal_unreadable_fencing() {
        let mut coord = RecoveryCoordinator::new([4; 32], [9; 32]);
        let discovered: BTreeSet<String> = ["a.md", "b.md"].into_iter().map(str::to_owned).collect();

        let effects = coord.step(RecoveryInput::TriggerRetry {
            reason: RetryReason::Startup,
            discovered: Some(discovered),
            now_ms: 42_000,
        });
        assert!(matches!(
            effects.as_slice(),
            [CoordinatorEffect::ScheduleSweep {
                reason: RetryReason::Startup,
                list_paths: false,
                batch,
                now_ms: 42_000,
            }] if batch == &["a.md".to_owned(), "b.md".to_owned()]
        ));

        // First awaiting compensator wakes siblings; second does not.
        let eff1 = coord.step(RecoveryInput::PathAttempted {
            path: "a.md".into(),
            still_held: true,
            awaiting_compensator: true,
        });
        assert!(matches!(
            eff1.as_slice(),
            [
                CoordinatorEffect::SetPathHeld { path: p1, held: true },
                CoordinatorEffect::WakeCompensator { path: p2 },
            ] if p1 == "a.md" && p2 == "a.md"
        ));
        let eff2 = coord.step(RecoveryInput::PathAttempted {
            path: "a.md".into(),
            still_held: true,
            awaiting_compensator: true,
        });
        assert!(matches!(
            eff2.as_slice(),
            [CoordinatorEffect::SetPathHeld { path, held: true }] if path == "a.md"
        ));

        // Journal unreadable blocks all publication until SyncJournal recovers.
        coord.step(RecoveryInput::JournalUnreadable);
        assert!(!coord.can_publish("b.md", true));
        assert!(coord.queue.held_after_retry());

        coord.step(RecoveryInput::SyncJournal {
            state: RecoveryState::new([4; 32], [9; 32]),
            checkout_holds: BTreeSet::new(),
        });
        assert!(coord.can_publish("b.md", true));
    }
}
