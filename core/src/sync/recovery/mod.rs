//! Shared native/browser write-ahead protocol. Read `RecoveryState` with checked `Lookup`;
//! only Missing permits initialization. Draft from a committed text record using
//! `Syncer::import_committed_text` and `draft_text` without mutating the publishing Syncer.
//! Persist `plan`, then use `next_text_effect` and `stage_text`, persisting each successful
//! transition before executing the next effect. A canonical record must never be partially
//! exposed: install it atomically (including first creation); a decode error is not Missing.
//! `MarkReady` requires a fresh checked `before` match after verifying the record. Adapters must
//! hold the actual operation lock from the read through durable persistence of `ready`; create
//! `ReadyFence` inside that lock. Core only checks that the fence epoch is alive, not that the
//! adapter holds a lock or persists before unlocking. If the checkout changed, durably restage
//! from the previous `before`. Native
//! passes Missing only after confirming removal and separately rechecks just before projection.
//! Resolve the Ready witness before `visible` or `reset_ready`; use `Projection::before` for
//! uninstalled saves and `after` once installed, never a tip fallback. Publish only after durable
//! `finish`, fresh import and `SyncMsg::without_blocked_paths`. Apply admitted Hello using
//! `Syncer::receive_with_blocked_paths` so peer vectors stay gated too. Queue only path IDs and use
//! `current_path_reply`/`current_path_write`; re-read journal, record and file on retry.
//!
//! Prepare a new revoke against checked authoritative trust. Resume a journaled revoke via
//! `prepared_revoke`; after confirming that exact entry in trust, `finish_revoke` before any
//! later trust mutation. Do not prepare it anew if the ordinary auth write already landed.
//!
//! Journal a standalone text Restore through `DraftTextInput::Admitted`, just like Delete and
//! TextDelta, but the exact empty-op `TextReborn` candidate commits directly from Staged
//! via `Finish`. It retains earlier-round deletions without a live tomb or document. Never
//! stage, replace, remove, or notify a file change for this metadata-only commit. Reobserve
//! the actual file after durable `finish` and import, before admitting more text for the path.
//! Do not correlate a companion. Resync refetches Restore and full live state when present.
//! A `SavedDelete` of a confirmed local removal also finishes metadata-only. Its tomb must be
//! recorded exactly, but the checkout must not be removed again: reobserve it after durable
//! finish and import any recreation as a separate intent, even if the bytes are identical.
//!
//! `EmptyUntracked` is a checked zero-byte file with no live text or active tomb. It can coexist
//! with an empty-op Restore record. Fence `CreateUntrackedEmpty` and `RemoveUntrackedEmpty` as
//! file-only operations: no record or journal changes and no publishable ops. Keep the Restore
//! history; typing at that base inserts, never deletes unseen text. A checked empty file
//! overrules a replayed Delete only if every deletion ID is already superseded.
//! Rebirth order matches the ordinary Syncer: guaranteed within a writer session. Adapters
//! keep one `RebirthCounter` per board writer session and pass it into every detached draft.
//! Only allocations by this session advance its counter. The counter is not journaled.

pub mod coordinator;
pub mod retry;
pub mod witness;

pub use coordinator::{
    decide_producer_fence, CoordinatorEffect, HoldState, ProducerFenceDecision, RecoveryCoordinator,
    RecoveryInput, MAX_RESUME_STEPS,
};
pub use retry::{
    lane_hold_exceeded, DirectHello, RetryQueue, RetryReason, Sweep, LANE_HOLD_BUDGET_MS,
    RETRY_BATCH_SIZE,
};
pub use witness::{
    active_cuts_for_plan, analyze_checkout, cached_record_matches_canonical, cached_text_paths,
    can_publish_path, checked_publication, classify_browser_witness, classify_native_stage_witness,
    classify_ready_witness, decide_follow_up, decide_observation, draft_has_stale_cuts,
    evaluate_finish_checkout, hello_names_any, is_disallowed_text_channel, is_empty_over_tomb,
    is_ordinary_inbound_merge, is_restore_over_empty_tomb, is_standalone_restore,
    needs_fenced_record_check, plan_finish_reconciliation, plan_text_draft, publication_check_scope,
    resolve_fenced_visible_text, restore_over_empty_intent, text_mutation_path, CheckoutObservation,
    FinishCheckout, FinishReconciliation, FollowUpDecision, ObserveDecision, PublicationCheckScope,
    WitnessClass,
};

use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;
use std::sync::{Arc, Weak};

use serde::{Deserialize, Serialize};

use crate::security::identity::{entry_id, valid_signed_revoke, DeviceId, TrustEntry, TrustLog};
use crate::security::provenance::{agent_tag, device_tag};
use crate::sync::{deletable_path, is_text_path, DurableKind, DurablePath, SyncMsg, Syncer};
use crate::file_types::text::EgWalkerText;

pub const RECOVERY_MAGIC: &str = "riftpipe-recovery-v2";
pub type IntentId = [u8; 16];
pub type ProjectionId = [u8; 16];
pub type RevokeId = [u8; 32];
pub type OpId = (String, u64);
pub type Frontier = Vec<OpId>;

#[derive(Clone, Debug, PartialEq)]
pub enum Lookup<T> {
    Found(T),
    Missing,
    Unreadable(String),
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct OpSpan {
    pub agent: String,
    pub start: u64,
    pub end: u64,
}

impl OpSpan {
    pub(crate) fn valid(&self) -> bool {
        !self.agent.is_empty() && self.start < self.end && usize::try_from(self.end).is_ok()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PathCut {
    pub origin: OpId,
    pub ends: BTreeMap<String, u64>,
}

/// The signed revoker's view. A missing path or agent has cutoff zero.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LateCut {
    pub device: DeviceId,
    pub paths: BTreeMap<String, PathCut>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActiveCut {
    pub revoke_id: RevokeId,
    pub cut: LateCut,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RevokeIntent {
    pub id: RevokeId,
    pub entry: TrustEntry,
    pub cut: LateCut,
}

impl RevokeIntent {
    pub fn new(entry: TrustEntry, cut: LateCut) -> Self {
        Self { id: entry_id(&entry), entry, cut }
    }
}

/// Exact newly accounted source IDs, including a pass that generated no undo.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CutUpdate {
    pub revoke_id: RevokeId,
    pub origin: OpId,
    pub sources: Vec<OpSpan>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum VisibleBase {
    Missing,
    EmptyUntracked,
    Present { origin: OpId, frontier: Frontier },
}

/// The recovery core owns this candidate; adapters can only inspect it.
///
/// ```compile_fail
/// use riftpipe_core::{sync::recovery::Projection, sync::DurablePath};
///
/// fn substitute(value: &mut Projection, record: DurablePath) {
///     value.candidate = record;
/// }
/// ```
///
/// ```compile_fail
/// use riftpipe_core::sync::recovery::Projection;
/// fn bypass_journal(bytes: &[u8]) -> Projection {
///     postcard::from_bytes(bytes).unwrap()
/// }
/// ```
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Projection {
    pub(crate) id: ProjectionId,
    pub(crate) before: VisibleBase,
    pub(crate) after: VisibleBase,
    pub(crate) candidate: DurablePath,
    pub(crate) target_frontier: Frontier,
}

impl Projection {
    pub fn id(&self) -> ProjectionId {
        self.id
    }
    pub fn before(&self) -> &VisibleBase {
        &self.before
    }
    pub fn after(&self) -> &VisibleBase {
        &self.after
    }
    pub fn candidate(&self) -> &DurablePath {
        &self.candidate
    }
    pub fn target_frontier(&self) -> &Frontier {
        &self.target_frontier
    }
}

/// Native Ready also binds its witness to the exact destination parent. Browser Ready has no
/// native parent and uses the before/after file observation under its operation lock.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct NativeParent {
    pub dev: u64,
    pub ino: u64,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub enum ProjectionPhase {
    Planned { previous: Option<Projection> },
    Staged(Projection),
    Ready { projection: Projection, native_parent: Option<NativeParent> },
    Visible(Projection),
}

impl ProjectionPhase {
    pub fn projection(&self) -> Option<&Projection> {
        match self {
            Self::Planned { previous } => previous.as_ref(),
            Self::Staged(p) | Self::Ready { projection: p, .. } | Self::Visible(p) => Some(p),
        }
    }
}

/// The recovery core owns this candidate; adapters can only inspect it.
///
/// ```compile_fail
/// use riftpipe_core::{sync::recovery::TextIntent, sync::DurablePath};
///
/// fn substitute(value: &mut TextIntent, record: DurablePath) {
///     value.initial = record;
/// }
/// ```
///
/// ```compile_fail
/// use riftpipe_core::sync::recovery::TextIntent;
/// fn bypass_journal(bytes: &[u8]) -> TextIntent {
///     postcard::from_bytes(bytes).unwrap()
/// }
/// ```
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct TextIntent {
    pub(crate) id: IntentId,
    pub(crate) path: String,
    pub(crate) initial_visible: VisibleBase,
    pub(crate) initial: DurablePath,
    pub(crate) target_frontier: Frontier,
    /// The predecessor for an origin replacement, or the live record of a confirmed `SavedDelete`.
    pub(crate) prior_visible: Option<DurablePath>,
    pub(crate) undo: Vec<OpSpan>,
    pub(crate) cut_updates: BTreeMap<DeviceId, CutUpdate>,
    pub(crate) phase: ProjectionPhase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectionWitness {
    NotInstalled,
    Installed,
}

/// A pre-Ready epoch. The borrowed value is not checked to be a lock guard, and `ready`
/// only mutates the in-memory journal. Adapters must borrow the actual operation guard and
/// hold it through durable persistence. Moving a proof into an async storage callback does
/// not keep the epoch alive after the fence is dropped.
pub struct ReadyFence<'operation> {
    epoch: Arc<()>,
    _guard: PhantomData<&'operation ()>,
}

impl<'operation> ReadyFence<'operation> {
    pub fn new<Guard: ?Sized>(_guard: &'operation Guard) -> Self {
        Self { epoch: Arc::new(()), _guard: PhantomData }
    }
}

/// A checked match for this intent/revision's staged `before`; not an installation witness.
/// Consume it in the same fence, without an intervening visible-file write.
#[derive(Debug)]
pub struct CheckedBefore {
    intent: IntentId,
    revision: ProjectionId,
    epoch: Weak<()>,
}

/// The result of fencing a browser producer against a Ready projection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProducerBase {
    Before,
    After,
    /// No transition occurred; remove the incomplete create and re-observe absence first.
    IncompleteCreate,
}

impl PartialEq for CheckedBefore {
    fn eq(&self, other: &Self) -> bool {
        self.intent == other.intent && self.revision == other.revision && self.epoch.ptr_eq(&other.epoch)
    }
}

impl Eq for CheckedBefore {}

/// Issued only after checking the canonical record and file and preparing any native stage witness.
pub struct ReadyAck<'a> {
    pub record: &'a DurablePath,
    pub native_parent: Option<NativeParent>,
    pub before: CheckedBefore,
}

/// Issued only after verifying a completed projection against its storage adapter.
pub struct VisibleAck<'a> {
    pub record: &'a DurablePath,
    pub witness: ProjectionWitness,
}

#[derive(Clone, Debug, Serialize)]
pub struct RecoveryState {
    topic: [u8; 32],
    device: DeviceId,
    cuts: BTreeMap<DeviceId, ActiveCut>,
    revoke: Option<RevokeIntent>,
    text: BTreeMap<String, TextIntent>,
    /// Browser's accepted trust entries in application order. `None` is not initialized;
    /// native has a separate authoritative trust store and leaves this unset.
    trust: Option<Vec<TrustEntry>>,
}

impl RecoveryState {
    pub fn new(topic: [u8; 32], device: DeviceId) -> Self {
        Self { topic, device, cuts: BTreeMap::new(), revoke: None, text: BTreeMap::new(), trust: None }
    }

    pub fn encode(&self) -> Vec<u8> {
        postcard::to_allocvec(&(RECOVERY_MAGIC, self)).expect("encode recovery state")
    }

    pub fn decode(bytes: &[u8], topic: &[u8; 32], device: &DeviceId) -> Result<Self, String> {
        Self::decode_checked(bytes, topic, Some(device))
    }

    /// Inspect another board-local namespace without authorizing its device to resume it.
    /// The reported paths and prepared-revoke flag are the only exports from this inspection.
    pub fn pending_for_topic(bytes: &[u8], topic: &[u8; 32]) -> Result<(Vec<String>, bool), String> {
        let state = Self::decode_checked(bytes, topic, None)?;
        let paths = match &state.revoke {
            Some(revoke) => state.text.keys().chain(revoke.cut.paths.keys()).cloned().collect::<BTreeSet<_>>()
                .into_iter().collect(),
            None => state.text.keys().cloned().collect(),
        };
        Ok((paths, state.revoke.is_some()))
    }

    fn decode_checked(bytes: &[u8], topic: &[u8; 32], device: Option<&DeviceId>) -> Result<Self, String> {
        let (magic, journal::State(state)): (&str, journal::State) =
            postcard::from_bytes(bytes).map_err(|e| e.to_string())?;
        // Map deserialization alone accepts duplicate keys. Only our canonical encoding (including
        // nested ordered maps) is accepted, which also rejects trailing bytes.
        if magic != RECOVERY_MAGIC || &state.topic != topic || device.is_some_and(|d| &state.device != d)
            || state.encode() != bytes
        {
            return Err("invalid recovery envelope or board/device identity".into());
        }
        if !state.valid() {
            return Err("invalid recovery state".into());
        }
        Ok(state)
    }

    pub fn cuts(&self) -> &BTreeMap<DeviceId, ActiveCut> {
        &self.cuts
    }
    pub fn prepared_revoke(&self) -> Option<&RevokeIntent> {
        self.revoke.as_ref()
    }
    pub fn text_intents(&self) -> &BTreeMap<String, TextIntent> {
        &self.text
    }
    pub fn accepted_trust(&self) -> Option<&[TrustEntry]> {
        self.trust.as_deref()
    }

    /// The browser adapter validates with TrustLog before storing accepted entries here.
    pub fn set_accepted_trust(&mut self, entries: Vec<TrustEntry>) -> Result<(), &'static str> {
        if !unique_trust(&entries) {
            return Err("duplicate accepted trust entry");
        }
        self.trust = Some(entries);
        Ok(())
    }

    /// Prepare a fresh request against the checked authoritative trust log, not an in-memory
    /// cache. Resume a durable request via `prepared_revoke` even if trust already holds it.
    pub fn prepare_revoke(&mut self, intent: RevokeIntent, authoritative_trust: &TrustLog) -> Result<(), &'static str> {
        if self.revoke.is_some() || !valid_revoke(&intent, &self.device) {
            return Err("invalid revoke or another revoke is prepared");
        }
        if authoritative_trust.holds(&intent.entry) {
            return Err("revoke was already applied to authoritative trust");
        }
        self.revoke = Some(intent);
        Ok(())
    }

    /// Call only after this exact entry is confirmed in authoritative trust. A repeat revoke
    /// preserves the original cutoff and its identity until a durable re-grant.
    pub fn finish_revoke(&mut self, id: RevokeId) -> Result<(), &'static str> {
        if self.revoke.as_ref().map(|r| r.id) != Some(id) {
            return Err("stale revoke confirmation");
        }
        let r = self.revoke.take().expect("matched revoke");
        self.cuts.entry(r.cut.device).or_insert(ActiveCut { revoke_id: r.id, cut: r.cut });
        Ok(())
    }

    /// Apply an observed durable re-grant only to the specified active cut.
    pub fn drop_cut(&mut self, device: &DeviceId, id: RevokeId) -> bool {
        self.cuts.get(device).is_some_and(|c| c.revoke_id == id) && self.cuts.remove(device).is_some()
    }

    pub fn plan(&mut self, intent: TextIntent) -> Result<(), &'static str> {
        if !matches!(intent.phase, ProjectionPhase::Planned { previous: None })
            || self.text.contains_key(&intent.path)
            || self.text.values().any(|i| i.id == intent.id)
            || !intent.valid()
            || !self.plan_matches_cuts(&intent)
        {
            return Err("invalid, stale or already reserved text plan");
        }
        self.text.insert(intent.path.clone(), intent);
        Ok(())
    }

    pub fn stage(&mut self, path: &str, id: IntentId, projection: Projection) -> Result<(), &'static str> {
        if self
            .text
            .iter()
            .any(|(other, i)| other != path && i.phase.projection().is_some_and(|p| p.id == projection.id))
        {
            return Err("duplicate projection id");
        }
        let intent = self.intent_mut(path, id)?;
        if !matches!(intent.phase, ProjectionPhase::Planned { .. } | ProjectionPhase::Staged(_))
            || !intent.valid_projection(&projection)
        {
            return Err("invalid or out-of-order stage");
        }
        if let Some(previous) = intent.phase.projection() {
            if previous.id == projection.id {
                return if matches!(intent.phase, ProjectionPhase::Staged(_)) && previous == &projection {
                    Ok(())
                } else {
                    Err("projection id was already used")
                };
            }
            if !extends_history(&projection.candidate, &previous.candidate) {
                return Err("stage discarded previously staged operations");
            }
        }
        intent.phase = ProjectionPhase::Staged(projection);
        Ok(())
    }

    pub fn ready(
        &mut self,
        path: &str,
        id: IntentId,
        revision: ProjectionId,
        ack: ReadyAck<'_>,
    ) -> Result<(), &'static str> {
        let intent = self.intent_mut(path, id)?;
        let ProjectionPhase::Staged(p) = &intent.phase else {
            return Err("projection is not Staged");
        };
        if p.id != revision
            || ack.before.intent != id
            || ack.before.revision != revision
            || ack.before.epoch.upgrade().is_none()
            || !record_proves_intent(ack.record, intent, p)
        {
            return Err("unproven Staged record or before observation");
        }
        intent.phase = ProjectionPhase::Ready { projection: p.clone(), native_parent: ack.native_parent };
        Ok(())
    }

    pub fn visible(
        &mut self,
        path: &str,
        id: IntentId,
        revision: ProjectionId,
        ack: VisibleAck<'_>,
    ) -> Result<(), &'static str> {
        let intent = self.intent_mut(path, id)?;
        let ProjectionPhase::Ready { projection, .. } = &intent.phase else {
            return Err("projection is not Ready");
        };
        if projection.id != revision
            || ack.witness != ProjectionWitness::Installed
            || !record_proves_intent(ack.record, intent, projection)
        {
            return Err("projection is not proven installed");
        }
        intent.phase = ProjectionPhase::Visible(projection.clone());
        Ok(())
    }

    /// Persist before allowing a new file observation or removing a native stage. The prior
    /// candidate/checkout remain available for restaging so already imported user ops survive.
    pub fn reset_ready(
        &mut self,
        path: &str,
        id: IntentId,
        revision: ProjectionId,
        witness: ProjectionWitness,
    ) -> Result<(), &'static str> {
        let intent = self.intent_mut(path, id)?;
        let ProjectionPhase::Ready { projection, .. } = &intent.phase else {
            return Err("projection is not Ready");
        };
        if projection.id != revision || witness != ProjectionWitness::NotInstalled {
            return Err("unresolved Ready projection");
        }
        intent.phase = ProjectionPhase::Planned { previous: Some(projection.clone()) };
        Ok(())
    }

    /// Fence a browser save against the observed Ready checkout without installing new bytes.
    /// Exact record proof is required even for an equal-byte projection. Persist the transition
    /// before letting the producer change the file. Planned keeps the previous revision so the
    /// next restage must extend the operations that are already durably recorded.
    pub fn normalize_for_producer(
        &mut self, path: &str, id: IntentId, revision: ProjectionId, record: &DurablePath,
        observation: &Lookup<String>,
    ) -> Result<ProducerBase, String> {
        let intent = self.intent_mut(path, id)?;
        let ProjectionPhase::Ready { projection, native_parent: None } = &intent.phase else {
            return Err("projection is not browser Ready".into());
        };
        if revision != projection.id || !record_proves_intent(record, intent, projection) {
            return Err("unproven Ready record for producer".into());
        }
        let before = intent.checkout(&projection.before, record)?;
        let after = intent.checkout(&projection.after, record)?;
        let actual = match observation {
            Lookup::Missing => None,
            Lookup::Found(text) => Some(text.as_str()),
            Lookup::Unreadable(error) => return Err(error.clone()),
        };
        match witness::classify_browser_witness(before.as_deref(), after.as_deref(), actual) {
            witness::WitnessClass::Installed => {
                intent.phase = ProjectionPhase::Visible(projection.clone());
                Ok(ProducerBase::After)
            }
            witness::WitnessClass::NotInstalled if actual == before.as_deref() => {
                intent.phase = ProjectionPhase::Planned { previous: Some(projection.clone()) };
                Ok(ProducerBase::Before)
            }
            witness::WitnessClass::NotInstalled => Ok(ProducerBase::IncompleteCreate),
            witness::WitnessClass::Diverged => Err("producer found neither Ready checkout".into()),
        }
    }

    /// Cut advancement and path release are one journal mutation. Publish only after it persists.
    /// Standalone Restore and confirmed SavedDelete need only the canonical record, not a file witness.
    pub fn finish(
        &mut self,
        path: &str,
        id: IntentId,
        revision: ProjectionId,
        record: &DurablePath,
    ) -> Result<TextIntent, &'static str> {
        let intent = self.intent_mut(path, id)?;
        let p = match &intent.phase {
            ProjectionPhase::Visible(p) => p,
            ProjectionPhase::Staged(p) | ProjectionPhase::Ready { projection: p, .. }
                if intent.is_metadata_only_projection(p) =>
            {
                p
            }
            _ => return Err("projection is not Visible or metadata-only"),
        };
        if p.id != revision || !record_proves_intent(record, intent, p) {
            return Err("unproven finish record");
        }
        let intent = self.text.remove(path).expect("matched text intent");
        for (device, update) in &intent.cut_updates {
            let Some(active) = self.cuts.get_mut(device).filter(|c| c.revoke_id == update.revoke_id) else {
                continue;
            };
            let cut = active
                .cut
                .paths
                .entry(path.into())
                .or_insert_with(|| PathCut { origin: update.origin.clone(), ends: BTreeMap::new() });
            if cut.origin != update.origin {
                *cut = PathCut { origin: update.origin.clone(), ends: BTreeMap::new() };
            }
            for span in &update.sources {
                let end = cut.ends.entry(span.agent.clone()).or_default();
                *end = (*end).max(span.end);
            }
        }
        Ok(intent)
    }

    fn intent_mut(&mut self, path: &str, id: IntentId) -> Result<&mut TextIntent, &'static str> {
        self.text.get_mut(path).filter(|i| i.id == id).ok_or("stale text intent")
    }

    fn plan_matches_cuts(&self, intent: &TextIntent) -> bool {
        intent.cut_updates.iter().all(|(device, update)| {
            let Some(active) = self.cuts.get(device).filter(|c| c.revoke_id == update.revoke_id) else {
                return false;
            };
            let prior = active.cut.paths.get(&intent.path).filter(|p| p.origin == update.origin);
            let Ok(Some(doc)) = record_history(&intent.initial, "") else {
                return false;
            };
            update.sources == source_spans(&doc, device, prior)
        })
    }

    fn valid(&self) -> bool {
        let mut ids = BTreeSet::new();
        let mut revisions = BTreeSet::new();
        let mut revokes = BTreeSet::new();
        self.cuts.iter().all(|(d, c)| d == &c.cut.device && revokes.insert(c.revoke_id) && valid_cut(&c.cut))
            && self.revoke.as_ref().is_none_or(|r| valid_revoke(r, &self.device))
            && self.text.iter().all(|(p, i)| {
                p == &i.path
                    && ids.insert(i.id)
                    && i.phase.projection().is_none_or(|p| revisions.insert(p.id))
                    && i.valid()
            })
            && self.trust.as_deref().is_none_or(unique_trust)
    }
}

// Only the checked envelope decoder can deserialize planner output. Remote derives use the
// existing postcard field/variant order without implementing Deserialize on the public types.
mod journal {
    use super::*;
    use serde::Deserializer;

    #[derive(Deserialize)]
    pub(super) struct State(#[serde(deserialize_with = "StateFields::deserialize")] pub(super) RecoveryState);

    #[derive(Deserialize)]
    #[serde(remote = "RecoveryState")]
    struct StateFields {
        topic: [u8; 32],
        device: DeviceId,
        cuts: BTreeMap<DeviceId, ActiveCut>,
        revoke: Option<RevokeIntent>,
        #[serde(deserialize_with = "text_intents")]
        text: BTreeMap<String, TextIntent>,
        trust: Option<Vec<TrustEntry>>,
    }

    fn text_intents<'de, D: Deserializer<'de>>(deserializer: D) -> Result<BTreeMap<String, TextIntent>, D::Error> {
        BTreeMap::<String, Intent>::deserialize(deserializer)
            .map(|map| map.into_iter().map(|(path, Intent(intent))| (path, intent)).collect())
    }

    #[derive(Deserialize)]
    struct Intent(#[serde(deserialize_with = "IntentFields::deserialize")] TextIntent);

    #[derive(Deserialize)]
    #[serde(remote = "TextIntent")]
    struct IntentFields {
        id: IntentId,
        path: String,
        initial_visible: VisibleBase,
        initial: DurablePath,
        target_frontier: Frontier,
        prior_visible: Option<DurablePath>,
        undo: Vec<OpSpan>,
        cut_updates: BTreeMap<DeviceId, CutUpdate>,
        #[serde(deserialize_with = "Phase::deserialize")]
        phase: ProjectionPhase,
    }

    #[derive(Deserialize)]
    #[serde(remote = "ProjectionPhase")]
    enum Phase {
        Planned {
            #[serde(deserialize_with = "previous")]
            previous: Option<Projection>,
        },
        Staged(#[serde(deserialize_with = "ProjectionFields::deserialize")] Projection),
        Ready {
            #[serde(deserialize_with = "ProjectionFields::deserialize")]
            projection: Projection,
            native_parent: Option<NativeParent>,
        },
        Visible(#[serde(deserialize_with = "ProjectionFields::deserialize")] Projection),
    }

    fn previous<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Projection>, D::Error> {
        Option::<Revision>::deserialize(deserializer).map(|previous| previous.map(|Revision(projection)| projection))
    }

    #[derive(Deserialize)]
    struct Revision(#[serde(deserialize_with = "ProjectionFields::deserialize")] Projection);

    #[derive(Deserialize)]
    #[serde(remote = "Projection")]
    struct ProjectionFields {
        id: ProjectionId,
        before: VisibleBase,
        after: VisibleBase,
        candidate: DurablePath,
        target_frontier: Frontier,
    }
}

fn unique_trust(entries: &[TrustEntry]) -> bool {
    let mut ids = BTreeSet::new();
    entries.iter().all(|e| ids.insert(entry_id(e)))
}

pub fn valid_text_path(path: &str) -> bool {
    is_text_path(path) && deletable_path(path) && !path.contains(['\\', '\0', ':'])
}

fn valid_id((agent, seq): &OpId) -> bool {
    !agent.is_empty() && usize::try_from(*seq).is_ok_and(|s| s < usize::MAX)
}

fn valid_cut(cut: &LateCut) -> bool {
    let tag = device_tag(&cut.device);
    cut.paths.iter().all(|(path, c)| {
        valid_text_path(path)
            && valid_id(&c.origin)
            && !c.ends.is_empty()
            && c.ends
                .iter()
                .all(|(agent, &end)| agent_tag(agent) == Some(tag.as_str()) && end > 0 && usize::try_from(end).is_ok())
    })
}

fn valid_revoke(r: &RevokeIntent, signer: &DeviceId) -> bool {
    r.id == entry_id(&r.entry) && valid_signed_revoke(&r.entry, signer, &r.cut.device) && valid_cut(&r.cut)
}

fn valid_spans(spans: &[OpSpan]) -> bool {
    spans.iter().all(OpSpan::valid)
        && spans.windows(2).all(|w| w[0].agent < w[1].agent || (w[0].agent == w[1].agent && w[0].end < w[1].start))
}

pub(crate) fn source_spans(doc: &EgWalkerText, device: &DeviceId, prior: Option<&PathCut>) -> Vec<OpSpan> {
    let tag = device_tag(device);
    doc.op_spans()
        .into_iter()
        .filter_map(|mut span| {
            if agent_tag(&span.agent) != Some(&tag) {
                return None;
            }
            span.start = span.start.max(prior.and_then(|p| p.ends.get(&span.agent)).copied().unwrap_or_default());
            (span.start < span.end).then_some(span)
        })
        .collect()
}

pub(crate) fn portable_origin(doc: &EgWalkerText) -> Option<OpId> {
    doc.origin().map(|(agent, seq)| (agent, seq as u64))
}

/// Decode the exact text history without reconciling any file bytes. A never-held text tombstone
/// can legitimately lack an oplog, even if it remembers another peer's origin and version vector.
pub(crate) fn record_history(record: &DurablePath, agent: &str) -> Result<Option<EgWalkerText>, &'static str> {
    if !valid_text_path(&record.path) {
        return Err("invalid text record path");
    }
    let (ops, tomb, past) = match &record.kind {
        DurableKind::Text { ops } => (ops, None, &[][..]),
        DurableKind::TextReborn { ops, past, .. } => (ops, None, past.as_slice()),
        DurableKind::Deleted { tomb, ops, past } => (ops, Some(tomb), past.as_slice()),
        _ => return Err("non-text recovery record"),
    };
    for p in past {
        if !p.ops.is_empty() {
            let d = decode_history(&p.ops, "")?;
            if d.origin() != p.tomb.origin {
                return Err("past tombstone origin does not match its history");
            }
        }
    }
    if ops.is_empty() {
        if matches!(record.kind, DurableKind::TextReborn { .. }) {
            if is_restore_metadata(record) {
                return Ok(None);
            }
            return Err("invalid standalone Restore record");
        }
        if tomb.is_some() {
            return Ok(None);
        }
    }
    let doc = decode_history(ops, agent)?;
    if tomb.is_some_and(|t| t.origin != doc.origin()) {
        return Err("tombstone origin does not match its history");
    }
    Ok(Some(doc))
}

pub(crate) fn is_restore_metadata(record: &DurablePath) -> bool {
    matches!(&record.kind, DurableKind::TextReborn { ops, superseded, .. }
        if ops.is_empty() && !superseded.is_empty() && record.disk == [0; 32])
}

fn decode_history(ops: &[u8], agent: &str) -> Result<EgWalkerText, &'static str> {
    let mut doc = EgWalkerText::new(agent);
    if !doc.merge(ops) || doc.origin().is_none() {
        return Err("invalid text oplog");
    }
    Ok(doc)
}

fn extends_history(candidate: &DurablePath, base: &DurablePath) -> bool {
    match (record_history(candidate, ""), record_history(base, "")) {
        (Ok(Some(c)), Ok(Some(b))) => c.origin() == b.origin() && c.contains_op_spans(&b.op_spans()),
        (Ok(_), Ok(None)) => true,
        _ => false,
    }
}

fn is_tip(doc: Option<&EgWalkerText>, frontier: &Frontier) -> bool {
    match doc {
        Some(d) => d.resolve_frontier(frontier).is_some_and(|v| v == d.version()),
        None => frontier.is_empty(),
    }
}

pub(crate) fn base_at_tip(rec: &DurablePath, doc: Option<&EgWalkerText>) -> VisibleBase {
    if let Some(doc) = doc.filter(|_| !matches!(rec.kind, DurableKind::Deleted { .. })) {
        VisibleBase::Present {
            origin: portable_origin(doc).expect("decoded history"),
            frontier: doc.portable_frontier(&doc.version()),
        }
    } else {
        VisibleBase::Missing
    }
}

pub(crate) fn resolve_visible(base: &VisibleBase, doc: Option<&EgWalkerText>) -> Result<Option<String>, &'static str> {
    match base {
        VisibleBase::Missing => Ok(None),
        VisibleBase::EmptyUntracked => Ok(Some(String::new())),
        VisibleBase::Present { origin, frontier } => {
            let d = doc
                .filter(|d| portable_origin(d).as_ref() == Some(origin))
                .ok_or("visible and candidate origins differ")?;
            let v =
                d.resolve_frontier(frontier).filter(|v| !v.is_empty()).ok_or("unknown or invalid visible frontier")?;
            Ok(Some(d.content_at(&v)))
        }
    }
}

impl TextIntent {
    pub fn id(&self) -> IntentId {
        self.id
    }
    pub fn path(&self) -> &str {
        &self.path
    }
    pub fn initial_visible(&self) -> &VisibleBase {
        &self.initial_visible
    }
    pub fn initial(&self) -> &DurablePath {
        &self.initial
    }
    pub fn target_frontier(&self) -> &Frontier {
        &self.target_frontier
    }
    pub fn prior_visible(&self) -> Option<&DurablePath> {
        self.prior_visible.as_ref()
    }
    pub fn undo(&self) -> &[OpSpan] {
        &self.undo
    }
    pub fn cut_updates(&self) -> &BTreeMap<DeviceId, CutUpdate> {
        &self.cut_updates
    }
    pub fn phase(&self) -> &ProjectionPhase {
        &self.phase
    }

    /// Retrieve exact previously visible bytes (or absence) from self-contained journal history.
    pub fn checkout(&self, base: &VisibleBase, record: &DurablePath) -> Result<Option<String>, &'static str> {
        if record.path != self.path {
            return Err("wrong checkout path");
        }
        let doc = record_history(record, "")?;
        match resolve_visible(base, doc.as_ref()) {
            Err(_) if self.prior_visible.is_some() => {
                let prior = record_history(self.prior_visible.as_ref().expect("checked"), "")?;
                resolve_visible(base, prior.as_ref())
            }
            result => result,
        }
    }

    fn has_confirmed_removal(&self) -> bool {
        matches!(self.initial_visible, VisibleBase::Missing)
            && matches!(self.initial.kind, DurableKind::Deleted { .. })
            && self.prior_visible.as_ref().is_some_and(|prior| {
                matches!(&prior.kind, DurableKind::Text { ops } | DurableKind::TextReborn { ops, .. } if !ops.is_empty())
            })
    }

    fn is_metadata_only(&self) -> bool {
        is_restore_metadata(&self.initial) || self.has_confirmed_removal()
    }

    fn is_metadata_only_projection(&self, p: &Projection) -> bool {
        self.is_metadata_only() && self.initial == p.candidate
    }

    fn history_proves(&self, doc: Option<&EgWalkerText>) -> bool {
        if !valid_spans(&self.undo) || (!self.undo.is_empty() && !doc.is_some_and(|d| d.contains_op_spans(&self.undo)))
        {
            return false;
        }
        self.cut_updates.iter().all(|(device, update)| {
            let tag = device_tag(device);
            let Some(d) = doc else {
                return false;
            };
            portable_origin(d).as_ref() == Some(&update.origin)
                && !update.sources.is_empty()
                && valid_spans(&update.sources)
                && update.sources.iter().all(|s| agent_tag(&s.agent) == Some(tag.as_str()))
                && d.contains_op_spans(&update.sources)
        })
    }

    fn valid(&self) -> bool {
        if self.initial.path != self.path || !valid_text_path(&self.path) {
            return false;
        }
        let Ok(doc) = record_history(&self.initial, "") else {
            return false;
        };
        if let Some(prior) = &self.prior_visible {
            let relevant = if self.has_confirmed_removal() {
                extends_history(&self.initial, prior)
            } else {
                resolve_visible(&self.initial_visible, doc.as_ref()).is_err()
            };
            if prior.path != self.path || !relevant {
                return false;
            }
        }
        is_tip(doc.as_ref(), &self.target_frontier)
            && self.history_proves(doc.as_ref())
            && self.checkout(&self.initial_visible, &self.initial).is_ok()
            && self.phase.projection().is_none_or(|p| self.valid_projection(p))
    }

    fn valid_projection(&self, p: &Projection) -> bool {
        if p.candidate.path != self.path
            || (matches!(p.before, VisibleBase::EmptyUntracked)
                && !matches!(self.initial_visible, VisibleBase::EmptyUntracked))
        {
            return false;
        }
        let Ok(doc) = record_history(&p.candidate, "") else {
            return false;
        };
        let expected = base_at_tip(&p.candidate, doc.as_ref());
        let after_matches = match (&expected, &p.after) {
            (VisibleBase::Missing, VisibleBase::Missing) => true,
            (VisibleBase::Present { origin, .. }, VisibleBase::Present { origin: after, frontier }) => {
                after == origin && is_tip(doc.as_ref(), frontier)
            }
            _ => false,
        };
        after_matches
            && is_tip(doc.as_ref(), &p.target_frontier)
            && self.history_proves(doc.as_ref())
            && extends_history(&p.candidate, &self.initial)
            && self.checkout(&p.before, &p.candidate).is_ok()
    }
}

/// Checked record proof: the exact staged state (including deletion metadata), target frontier,
/// original history and all compensation/source ranges must be present. No file bytes are proof.
pub fn record_proves_intent(record: &DurablePath, intent: &TextIntent, projection: &Projection) -> bool {
    record == &projection.candidate && intent.valid_projection(projection)
}

pub enum DraftTextInput<'a> {
    Admitted(SyncMsg),
    LocalSnapshot(&'a str),
    /// An explicitly checked snapshot already on disk, including a first native create.
    SavedSnapshot(&'a str),
    LocalDelete,
    /// A confirmed local removal; native observes its usual two-observation rule first.
    SavedDelete,
    StartupScan,
}

pub enum TextDraft {
    Planned(Box<TextIntent>),
    Unchanged {
        replies: Vec<SyncMsg>,
    },
    /// Create a zero-byte file under the operation fence; leave any Restore record intact.
    CreateUntrackedEmpty,
    /// Remove a checked zero-byte file without emitting a wire delete or changing Restore history.
    RemoveUntrackedEmpty,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TextEffect {
    Stage,
    WriteRecord,
    CheckBefore,
    MarkReady(CheckedBefore),
    Project,
    MarkVisible,
    Finish,
    Blocked(String),
    Done,
}

/// Drives a single effect from the latest persisted phase. In Staged, check the exact record
/// before supplying an observation freshly read for `CheckBefore`. If `Stage` is returned, use
/// that observation to restage and persist the revision before rechecking the record and file.
/// A metadata-only intent goes straight to Finish once the canonical record is proven.
/// For Ready, prove the record and supply the checked witness. Project must recheck the file
/// against `before`; if changed and still NotInstalled, persist `reset_ready` and observe again.
pub fn next_text_effect(
    intent: Option<&TextIntent>,
    record: Lookup<DurablePath>,
    witness: Option<ProjectionWitness>,
    observed_before: Option<(&Lookup<String>, &ReadyFence<'_>)>,
) -> TextEffect {
    let Some(intent) = intent else {
        return TextEffect::Done;
    };
    let record = match record {
        Lookup::Missing => None,
        Lookup::Unreadable(error) => return TextEffect::Blocked(error),
        Lookup::Found(record) => {
            if record.path != intent.path || record_history(&record, "").is_err() {
                return TextEffect::Blocked("invalid checked text record".into());
            }
            Some(record)
        }
    };
    match &intent.phase {
        ProjectionPhase::Planned { .. } => TextEffect::Stage,
        ProjectionPhase::Staged(p) => {
            if !record.as_ref().is_some_and(|r| record_proves_intent(r, intent, p)) {
                return TextEffect::WriteRecord;
            }
            if intent.is_metadata_only_projection(p) {
                return TextEffect::Finish;
            }
            let Some((observed, fence)) = observed_before else {
                return TextEffect::CheckBefore;
            };
            let observed = match observed {
                Lookup::Missing => None,
                Lookup::Found(text) => Some(text.as_str()),
                Lookup::Unreadable(error) => return TextEffect::Blocked(error.clone()),
            };
            match intent.checkout(&p.before, &p.candidate) {
                Ok(before) if before.as_deref() == observed => TextEffect::MarkReady(CheckedBefore {
                    intent: intent.id,
                    revision: p.id,
                    epoch: Arc::downgrade(&fence.epoch),
                }),
                Ok(_) => TextEffect::Stage,
                Err(error) => TextEffect::Blocked(error.into()),
            }
        }
        ProjectionPhase::Ready { projection: p, .. } | ProjectionPhase::Visible(p) => {
            let Some(record) = record else {
                return TextEffect::WriteRecord;
            };
            if !record_proves_intent(&record, intent, p) {
                return TextEffect::Blocked("canonical record contradicts acknowledged projection".into());
            }
            if matches!(intent.phase, ProjectionPhase::Visible(_)) || intent.is_metadata_only_projection(p) {
                return TextEffect::Finish;
            }
            match witness {
                Some(ProjectionWitness::NotInstalled) => TextEffect::Project,
                Some(ProjectionWitness::Installed) => TextEffect::MarkVisible,
                None => TextEffect::Blocked("Ready requires a checked projection witness".into()),
            }
        }
    }
}

/// Observe and stage one attempt without modifying the journal or the publishing Syncer.
/// `revision` is a fresh random ID and also namespaces new edit ops; unchanged Staged
/// observations reuse the already stored revision (including its ops) instead.
pub fn stage_text(
    intent: &TextIntent,
    observed: Lookup<String>,
    revision: ProjectionId,
    writer: &str,
) -> Result<Projection, String> {
    if !matches!(intent.phase, ProjectionPhase::Planned { .. } | ProjectionPhase::Staged(_)) {
        return Err("resolve the Ready/Visible projection before staging".into());
    }
    let previous = intent.phase.projection();
    // A Restore or an already-observed local removal does not change the file. Any file
    // now present is a separate edit to observe after committing the tomb metadata.
    if intent.is_metadata_only() && previous.is_none_or(|p| intent.is_metadata_only_projection(p)) {
        if let ProjectionPhase::Staged(p) = &intent.phase {
            return Ok(p.clone());
        }
        return Ok(Projection {
            id: revision,
            before: intent.initial_visible.clone(),
            after: VisibleBase::Missing,
            candidate: intent.initial.clone(),
            target_frontier: intent.target_frontier.clone(),
        });
    }
    let (before, record) = previous.map_or((&intent.initial_visible, &intent.initial), |p| (&p.before, &p.candidate));
    let bytes = intent.checkout(before, record)?;
    let observed = match observed {
        Lookup::Found(text) => Some(text),
        Lookup::Missing => None,
        Lookup::Unreadable(error) => return Err(error),
    };
    if bytes == observed {
        if let ProjectionPhase::Staged(p) = &intent.phase {
            return Ok(p.clone());
        }
    }
    let mut scratch = Syncer::new(recovery_agent(writer, 'r', revision));
    scratch.import_committed_text(record)?;
    let before = if bytes == observed {
        before.clone()
    } else {
        match observed {
            Some(text) if !matches!(before, VisibleBase::Missing) => {
                scratch.apply_recovery_snapshot(&intent.path, before, &text)?
            }
            Some(_) => return Err("saved text has no proven visible base".into()),
            None => {
                scratch.apply_recovery_delete(&intent.path, before)?;
                VisibleBase::Missing
            }
        }
    };
    let candidate = scratch.durable(&intent.path).ok_or("staging lost its text record")?;
    let doc = record_history(&candidate, "")?;
    let target_frontier = doc.as_ref().map(|d| d.portable_frontier(&d.version())).unwrap_or_default();
    let after = base_at_tip(&candidate, doc.as_ref());
    let projection = Projection { id: revision, before, after, candidate, target_frontier };
    if !intent.valid_projection(&projection) {
        return Err("staged projection lost its original operations or checkout".into());
    }
    Ok(projection)
}

fn hex_recovery_id(id: [u8; 16]) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn recovery_agent(writer: &str, phase: char, id: [u8; 16]) -> String {
    format!("{writer}~{phase}{}", hex_recovery_id(id))
}

/// One counter per long-lived board writer session, shared by its detached drafts.
/// Allocation may leave gaps when a draft is discarded. Do not reset it when reloading the journal.
#[derive(Debug, Default)]
pub struct RebirthCounter(u64);

impl RebirthCounter {
    pub(crate) fn next_agent(&mut self, writer: &str, id: IntentId) -> Result<String, &'static str> {
        // A committed root can have a remotely supplied agent name. Only local allocation
        // advances the counter. The fixed-width generation sorts before the uniqueness suffix.
        let generation = self.0.checked_add(1).ok_or("text rebirth generation overflow")?;
        self.0 = generation;
        Ok(format!("{writer}~z{generation:016x}-{}", hex_recovery_id(id)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::identity::DeviceKey;
    use crate::security::provenance::device_agent;
    use crate::sync::{fingerprint, Syncer};

    const PATH: &str = "card.md";
    const TOPIC: [u8; 32] = [42; 32];
    const ID: IntentId = [1; 16];
    const REVISION: ProjectionId = [2; 16];

    #[test]
    fn rebirth_order_is_monotone_until_counter_exhaustion() {
        let mut counter = RebirthCounter(u64::MAX - 2);
        let penultimate = counter.next_agent("writer", [255; 16]).unwrap();
        let last = counter.next_agent("writer", [1; 16]).unwrap();
        assert!(penultimate < last, "generation, not intent ID, orders rebirths at the limit");
        assert_eq!(counter.next_agent("writer", [2; 16]), Err("text rebirth generation overflow"));
        assert_eq!(counter.next_agent("writer", [3; 16]), Err("text rebirth generation overflow"));
    }

    fn record(doc: &EgWalkerText) -> DurablePath {
        DurablePath {
            path: PATH.into(),
            kind: DurableKind::Text { ops: doc.encode_full() },
            disk: fingerprint(doc.content().as_bytes()),
        }
    }

    fn fixture() -> (RecoveryState, TextIntent, Projection, DurablePath, DeviceId) {
        let admin = DeviceKey::from_seed(&[1; 32]);
        let removed = DeviceKey::from_seed(&[3; 32]).id();
        let mut doc = EgWalkerText::new("admin");
        doc.edit_to("x");
        let old = record(&doc);
        let before = base_at_tip(&old, Some(&doc));
        let mut late = EgWalkerText::new(&device_agent(&removed, 3));
        assert!(late.merge(&doc.encode_full()));
        late.edit_to("");
        late.edit_to("x");
        let stale = record(&late);
        assert!(doc.merge(&late.encode_full()));
        let sources = source_spans(&doc, &removed, None);
        let mut flags = vec![false; doc.op_count()];
        assert!(doc.flag_late(&device_tag(&removed), None, &mut flags));
        let start = doc.next_seq("admin");
        assert_eq!(doc.undo_late(&flags), Some(true));
        assert_eq!(doc.content(), late.content());
        let undo = vec![OpSpan { agent: "admin".into(), start, end: doc.next_seq("admin") }];
        let candidate = record(&doc);
        let frontier = doc.portable_frontier(&doc.version());
        let origin = portable_origin(&doc).unwrap();
        let revoke =
            RevokeIntent::new(admin.revoke(removed, [1; 16]), LateCut { device: removed, paths: BTreeMap::new() });
        let cut_updates = BTreeMap::from([(removed, CutUpdate { revoke_id: revoke.id, origin, sources })]);
        let mut state = RecoveryState::new(TOPIC, admin.id());
        let mut forged = revoke.clone();
        forged.id[0] ^= 1;
        assert!(state.prepare_revoke(forged, &TrustLog::new()).is_err());
        state.prepare_revoke(revoke.clone(), &TrustLog::new()).unwrap();
        state = RecoveryState::decode(&state.encode(), &TOPIC, &admin.id()).unwrap();
        assert_eq!(state.prepared_revoke().unwrap().id, revoke.id);
        state.finish_revoke(revoke.id).unwrap();
        let intent = TextIntent {
            id: ID,
            path: PATH.into(),
            initial_visible: before.clone(),
            initial: candidate.clone(),
            target_frontier: frontier.clone(),
            prior_visible: None,
            undo,
            cut_updates,
            phase: ProjectionPhase::Planned { previous: None },
        };
        let projection = Projection {
            id: REVISION,
            before,
            after: base_at_tip(&candidate, Some(&doc)),
            candidate,
            target_frontier: frontier,
        };
        (state, intent, projection, stale, removed)
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum TextBarrier {
        Plan,
        Stage,
        WriteRecord,
        Ready,
        Project,
        Visible,
        Finish,
    }

    // The only state surviving a fake adapter restart. `installed` is the projection witness:
    // like native rename it distinguishes a completed install even if the file bytes didn't change.
    struct ContractStorage {
        journal: Vec<u8>,
        record: Lookup<DurablePath>,
        file: Lookup<String>,
        installed: bool,
    }

    struct ContractAdapter<'a> {
        storage: &'a mut ContractStorage,
        interruption: Option<(TextBarrier, bool)>,
    }

    impl ContractAdapter<'_> {
        fn write(&mut self, barrier: TextBarrier, save: impl FnOnce(&mut ContractStorage)) -> bool {
            if self.interruption == Some((barrier, false)) {
                return false; // Failed write: no durable change and no success acknowledgment.
            }
            save(self.storage);
            self.interruption != Some((barrier, true)) // Crash after durable write, before acknowledgment.
        }

        fn run(&mut self, draft: Option<&TextIntent>, device: &DeviceId) -> Option<DurablePath> {
            use TextBarrier as B;
            let mut journal = RecoveryState::decode(&self.storage.journal, &TOPIC, device).unwrap();
            if let Some(draft) = draft {
                journal.plan(draft.clone()).unwrap();
                if !self.write(B::Plan, |disk| disk.journal = journal.encode()) {
                    return None;
                }
            }
            let guard = ();
            let fence = ReadyFence::new(&guard);
            let mut observation = None;
            for _ in 0..20 {
                let intent = journal.text_intents().get(PATH);
                let witness =
                    if self.storage.installed { ProjectionWitness::Installed } else { ProjectionWitness::NotInstalled };
                let effect = next_text_effect(
                    intent,
                    self.storage.record.clone(),
                    Some(witness),
                    observation.as_ref().map(|file| (file, &fence)),
                );
                let (barrier, record) = match effect {
                    TextEffect::Stage => {
                        let intent = intent.unwrap();
                        let revision = intent.phase.projection().map_or(REVISION, |p| {
                            let mut next = p.id;
                            next[0] += 1;
                            next
                        });
                        let file = observation.take().unwrap_or_else(|| self.storage.file.clone());
                        let p = stage_text(intent, file, revision, "admin").unwrap();
                        journal.stage(PATH, ID, p).unwrap();
                        (B::Stage, None)
                    }
                    TextEffect::WriteRecord => {
                        let p = intent.unwrap().phase().projection().unwrap();
                        (B::WriteRecord, Some(p.candidate.clone()))
                    }
                    TextEffect::CheckBefore => {
                        observation = Some(self.storage.file.clone());
                        continue;
                    }
                    TextEffect::MarkReady(before) => {
                        let Lookup::Found(record) = &self.storage.record else { panic!("checked record") };
                        let revision = intent.unwrap().phase.projection().unwrap().id;
                        journal.ready(PATH, ID, revision, ReadyAck { record, native_parent: None, before }).unwrap();
                        observation = None;
                        (B::Ready, None)
                    }
                    TextEffect::Project => {
                        let intent = intent.unwrap();
                        let p = intent.phase.projection().unwrap();
                        let Lookup::Found(record) = &self.storage.record else { panic!("checked record") };
                        if self.storage.file != Lookup::Found(intent.checkout(&p.before, record).unwrap().unwrap()) {
                            journal.reset_ready(PATH, ID, p.id, witness).unwrap();
                            self.storage.journal = journal.encode();
                            continue;
                        }
                        let file = intent.checkout(&p.after, record).unwrap().unwrap();
                        if !self.write(B::Project, |disk| {
                            assert!(!disk.installed, "restart must not project twice");
                            disk.file = Lookup::Found(file);
                            disk.installed = true;
                        }) {
                            return None;
                        }
                        continue;
                    }
                    TextEffect::MarkVisible => {
                        let Lookup::Found(record) = &self.storage.record else { panic!("checked record") };
                        let revision = intent.unwrap().phase.projection().unwrap().id;
                        journal.visible(PATH, ID, revision, VisibleAck { record, witness }).unwrap();
                        (B::Visible, None)
                    }
                    TextEffect::Finish => {
                        let Lookup::Found(record) = &self.storage.record else { panic!("checked record") };
                        let revision = intent.unwrap().phase.projection().unwrap().id;
                        journal.finish(PATH, ID, revision, record).unwrap();
                        (B::Finish, None)
                    }
                    TextEffect::Done => {
                        return match &self.storage.record {
                            Lookup::Found(record) => Some(record.clone()),
                            _ => None,
                        };
                    }
                    TextEffect::Blocked(_) => return None,
                };
                if !self.write(barrier, |disk| match record {
                    Some(record) => disk.record = Lookup::Found(record),
                    None => disk.journal = journal.encode(),
                }) {
                    return None;
                }
            }
            panic!("recovery did not settle");
        }
    }

    #[test]
    fn recovery_contract_restarts_at_every_barrier() {
        use TextBarrier as B;

        fn startup_draft(record: &DurablePath, state: &RecoveryState, visible: Option<VisibleBase>) -> TextDraft {
            let mut peer = Syncer::new("admin");
            peer.import_committed_text(record).unwrap();
            peer.draft_text(
                PATH, visible.unwrap_or_else(|| peer.committed_text_base(PATH)), DraftTextInput::StartupScan,
                state.cuts(), true, ID, &mut RebirthCounter::default(),
            ).unwrap()
        }
        for barrier in [B::Plan, B::Stage, B::WriteRecord, B::Ready, B::Project, B::Visible, B::Finish] {
            for confirmed in [false, true] {
                let (state, draft, projection, stale, removed) = fixture();
                assert_eq!(stale.disk, projection.candidate.disk);
                assert!(!record_proves_intent(&stale, &draft, &projection));
                let device = state.device;
                let original_admin = record_history(&stale, "").unwrap().unwrap().next_seq("admin");
                assert_eq!(draft.undo[0].start, original_admin);
                let saved = "x\nmy work\n";
                let mut disk = ContractStorage {
                    journal: state.encode(),
                    record: Lookup::Found(stale),
                    file: Lookup::Found(saved.into()),
                    installed: false,
                };
                let label = format!("{barrier:?}, confirmed={confirmed}");
                let mut adapter = ContractAdapter { storage: &mut disk, interruption: Some((barrier, confirmed)) };
                assert!(adapter.run(Some(&draft), &device).is_none(), "published during {label}");
                let mut reopened = RecoveryState::decode(&disk.journal, &TOPIC, &device).unwrap();
                let finished = barrier == B::Finish && confirmed;
                assert_eq!(
                    reopened.cuts()[&removed].cut.paths.contains_key(PATH),
                    finished,
                    "cut advanced during {label}"
                );
                if let Some(pending) = reopened.text_intents().get(PATH) {
                    assert_eq!(pending.undo, draft.undo, "changed undo identity during {label}");
                    let rival = TextIntent { id: [99; 16], ..draft.clone() };
                    assert!(reopened.plan(rival).is_err(), "replaced the in-flight undo during {label}");
                    let record = std::mem::replace(&mut disk.record, Lookup::Unreadable("record fault".into()));
                    let interrupted = disk.journal.clone();
                    assert!(ContractAdapter { storage: &mut disk, interruption: None }.run(None, &device).is_none());
                    assert_eq!(disk.journal, interrupted, "read failure moved the journal during {label}");
                    // Also exercise typed Missing after Ready: install the stored candidate, not a new undo.
                    disk.record = if barrier == B::Ready && confirmed { Lookup::Missing } else { record };
                }
                let changed = matches!(barrier, B::Stage | B::WriteRecord | B::Ready);
                if changed {
                    disk.file = Lookup::Found(format!("{saved}another save\n"));
                }
                let replay = if barrier == B::Plan && !confirmed {
                    let Lookup::Found(prior) = &disk.record else { panic!("checked prior record") };
                    let TextDraft::Planned(retry) = startup_draft(prior, &reopened, Some(draft.initial_visible.clone())) else {
                        panic!("failed Plan must be redrafted by a fresh peer");
                    };
                    assert_eq!(retry.undo, draft.undo);
                    Some(retry)
                } else {
                    None
                };
                let record = ContractAdapter { storage: &mut disk, interruption: None }
                    .run(replay.as_deref(), &device)
                    .unwrap_or_else(|| panic!("failed to resume {label}"));
                let done = RecoveryState::decode(&disk.journal, &TOPIC, &device).unwrap();
                assert!(done.text_intents().is_empty(), "did not release {label}");
                assert!(matches!(startup_draft(&record, &done, None), TextDraft::Unchanged { .. }),
                    "startup must not plan another undo after {label}");
                let cut = &done.cuts()[&removed].cut.paths[PATH];
                let source = &draft.cut_updates[&removed].sources;
                assert_eq!(cut.origin, draft.cut_updates[&removed].origin);
                assert!(source.iter().all(|span| cut.ends[&span.agent] == span.end));
                let doc = record_history(&record, "").unwrap().unwrap();
                assert!(doc.contains_op_spans(&draft.undo));
                let admin_spans: Vec<_> = doc.op_spans().into_iter().filter(|span| span.agent == "admin").collect();
                assert_eq!(admin_spans, vec![OpSpan { agent: "admin".into(), start: 0, end: draft.undo[0].end }],
                    "an equal-byte duplicate undo must still fail during {label}");
                assert!(doc.contains_op_spans(source));
                assert!(doc.next_seq(&recovery_agent("admin", 'r', REVISION)) > 0);
                assert_eq!(doc.content().matches('x').count(), 1, "duplicated restoration during {label}");
                assert!(doc.content().contains("my work\n"), "lost authorized save during {label}");
                if changed {
                    assert!(doc.content().contains("another save\n"), "lost later save during {label}");
                    if barrier != B::Stage || confirmed {
                        let mut next_revision = REVISION;
                        next_revision[0] += 1;
                        assert!(doc.next_seq(&recovery_agent("admin", 'r', next_revision)) > 0,
                            "later save must extend the first staged branch during {label}");
                    }
                }
                assert_eq!(disk.file, Lookup::Found(doc.content()));
            }
        }
    }

    #[test]
    fn recovery_exact_op_proof() {
        let (_, intent, projection, stale, _) = fixture();
        assert_eq!(stale.disk, projection.candidate.disk);
        assert!(
            !record_proves_intent(&stale, &intent, &projection),
            "equal bytes and late source ops are not proof of undo IDs"
        );
        assert!(record_proves_intent(&projection.candidate, &intent, &projection));
        let mut other = Syncer::new("different origin");
        other.local_text(PATH, "x").unwrap();
        let wrong_origin = other.durable(PATH).unwrap();
        let wrong_stage = Projection { candidate: wrong_origin.clone(), ..projection.clone() };
        assert!(!record_proves_intent(&wrong_origin, &intent, &wrong_stage));
        let mut incomplete = intent.clone();
        incomplete.undo[0].end += 1;
        assert!(!record_proves_intent(&projection.candidate, &incomplete, &projection));
        let mut invalid_source = intent.clone();
        invalid_source.cut_updates.values_mut().next().unwrap().sources[0].end += 1;
        assert!(!record_proves_intent(&projection.candidate, &invalid_source, &projection));
        let doc = record_history(&projection.candidate, "").unwrap().unwrap();
        assert!(doc.resolve_frontier(&[("never seen".into(), 0)]).is_none());
        let mut redundant = projection.target_frontier.clone();
        redundant.push(portable_origin(&doc).unwrap());
        assert!(doc.resolve_frontier(&redundant).is_none());
        let mut duplicate = projection.target_frontier.clone();
        duplicate.extend_from_slice(&projection.target_frontier);
        assert!(doc.resolve_frontier(&duplicate).is_none());
    }

    fn observe_before(intent: &TextIntent, p: &Projection, text: &str, fence: &ReadyFence<'_>) -> CheckedBefore {
        let TextEffect::MarkReady(token) = next_text_effect(
            Some(intent),
            Lookup::Found(p.candidate.clone()),
            None,
            Some((&Lookup::Found(text.into()), fence)),
        ) else {
            panic!("expected matching before observation");
        };
        token
    }

    #[test]
    fn recovery_ready_rejects_a_proof_from_an_ended_fence() {
        let (mut state, intent, projection, _, _) = fixture();
        state.plan(intent).unwrap();
        state.stage(PATH, ID, projection.clone()).unwrap();
        let before = {
            let operation = ();
            let fence = ReadyFence::new(&operation);
            observe_before(&state.text_intents()[PATH], &projection, "x", &fence)
        };
        let next_operation = ();
        let next_fence = ReadyFence::new(&next_operation);
        let ack = ReadyAck { record: &projection.candidate, native_parent: None, before };
        assert!(
            state.ready(PATH, ID, REVISION, ack).is_err(),
            "an ended fence cannot authorize Ready for the same revision"
        );
        assert!(matches!(state.text_intents()[PATH].phase(), ProjectionPhase::Staged(_)));
        let before = observe_before(&state.text_intents()[PATH], &projection, "x", &next_fence);
        state
            .ready(PATH, ID, REVISION, ReadyAck { record: &projection.candidate, native_parent: None, before })
            .unwrap();
    }

    #[test]
    fn recovery_revoke_replay_after_grant() {
        use crate::security::identity::Role;

        let admin = DeviceKey::from_seed(&[1; 32]);
        let member = DeviceKey::from_seed(&[3; 32]).id();
        let mut trust = TrustLog::new();
        trust.set_board(crate::security::identity::BoardBinding::legacy(TOPIC));
        assert!(trust.apply(admin.genesis()));
        assert!(trust.apply(admin.grant(member, Role::Member, [0; 16])));
        let revoke =
            RevokeIntent::new(admin.revoke(member, [1; 16]), LateCut { device: member, paths: Default::default() });
        let mut state = RecoveryState::new(TOPIC, admin.id());
        state.prepare_revoke(revoke.clone(), &trust).unwrap();
        assert!(trust.apply(revoke.entry.clone()));

        // Restart after auth persistence, before journal finalization.
        let mut state = RecoveryState::decode(&state.encode(), &TOPIC, &admin.id()).unwrap();
        let pending = state.prepared_revoke().unwrap();
        assert_eq!(pending.id, revoke.id);
        assert!(trust.holds(&pending.entry));
        state.finish_revoke(pending.id).unwrap();
        assert_eq!(state.cuts()[&member].revoke_id, revoke.id);

        assert!(trust.apply(admin.grant(member, Role::Member, [2; 16])));
        assert!(state.drop_cut(&member, revoke.id));
        assert!(trust.is_authorized(&member) && trust.holds(&revoke.entry));
        assert!(state.prepare_revoke(revoke, &trust).is_err(), "a completed revoke cannot be prepared after re-grant");
        assert!(state.cuts().is_empty() && state.prepared_revoke().is_none());
    }

    #[test]
    fn recovery_journal_transitions() {
        let guard = ();
        let fence = ReadyFence::new(&guard);
        let (mut state, intent, p, stale, removed) = fixture();
        let device = state.device;
        let roundtrip = |s: &RecoveryState| RecoveryState::decode(&s.encode(), &TOPIC, &device).unwrap();
        state.plan(intent.clone()).unwrap();
        state = roundtrip(&state);
        assert_eq!(state.text_intents()[PATH], intent);
        assert!(state.plan(TextIntent { id: [5; 16], ..intent }).is_err());
        state.stage(PATH, ID, p.clone()).unwrap();
        state = roundtrip(&state);
        let before = observe_before(&state.text_intents()[PATH], &p, "x", &fence);
        assert!(state.ready(PATH, ID, REVISION, ReadyAck { record: &stale, native_parent: None, before }).is_err());
        let before = observe_before(&state.text_intents()[PATH], &p, "x", &fence);
        state
            .ready(
                PATH,
                ID,
                REVISION,
                ReadyAck { record: &p.candidate, native_parent: Some(NativeParent { dev: 1, ino: 2 }), before },
            )
            .unwrap();
        state = roundtrip(&state);
        let mut reset = state.clone();
        reset.reset_ready(PATH, ID, REVISION, ProjectionWitness::NotInstalled).unwrap();
        assert!(matches!(roundtrip(&reset).text_intents()[PATH].phase(),
            ProjectionPhase::Planned { previous: Some(previous) } if previous == &p));
        assert!(state.stage(PATH, ID, p.clone()).is_err());
        assert!(state.finish(PATH, ID, REVISION, &p.candidate).is_err());
        state
            .visible(PATH, ID, REVISION, VisibleAck { record: &p.candidate, witness: ProjectionWitness::Installed })
            .unwrap();
        state = roundtrip(&state);
        assert!(state.finish(PATH, ID, [7; 16], &p.candidate).is_err());
        assert!(state.finish(PATH, ID, REVISION, &stale).is_err());
        assert!(
            state.cuts()[&removed].cut.paths.is_empty(),
            "a second plan/old record cannot advance a committed cut before exact projection proof"
        );
        let revoked = state.cuts()[&removed].revoke_id;
        let mut regranted = state.clone();
        assert!(!regranted.drop_cut(&removed, [9; 32]));
        assert!(regranted.drop_cut(&removed, revoked));
        regranted.finish(PATH, ID, REVISION, &p.candidate).unwrap();
        assert!(regranted.cuts().is_empty());
        state.finish(PATH, ID, REVISION, &p.candidate).unwrap();
        assert!(state.text_intents().is_empty());
        assert_eq!(state.cuts()[&removed].cut.paths[PATH].ends.values().copied().collect::<Vec<_>>(), [2]);
        let encoded = state.encode();
        assert!(RecoveryState::decode(&encoded, &[0; 32], &device).is_err());
        assert!(RecoveryState::decode(&encoded, &TOPIC, &[0; 32]).is_err());
        let mut trailing = encoded;
        trailing.push(0);
        assert!(RecoveryState::decode(&trailing, &TOPIC, &device).is_err());
        let c = &state.cuts()[&removed];
        let duplicate_cut = postcard::to_allocvec(&(
            RECOVERY_MAGIC,
            (
                TOPIC,
                device,
                vec![(&removed, c), (&removed, c)],
                Option::<RevokeIntent>::None,
                &state.text,
                &state.trust,
            ),
        ))
        .unwrap();
        assert!(RecoveryState::decode(&duplicate_cut, &TOPIC, &device).is_err());
        // Phase 1 never shipped: the old envelope is unsupported even with an empty ledger.
        let legacy = postcard::to_allocvec(&("riftpipe-late-v1", Vec::<()>::new())).unwrap();
        assert!(RecoveryState::decode(&legacy, &TOPIC, &device).is_err());
    }
}

#[cfg(test)]
mod planning_tests {
    use super::*;
    use crate::security::identity::DeviceKey;
    use crate::security::provenance::device_agent;

    const PATH: &str = "card.md";
    const OLD: &str = "hello world\n";
    const TOPIC: [u8; 32] = [53; 32];
    const ID: IntentId = [1; 16];

    fn planned(draft: TextDraft) -> TextIntent {
        let TextDraft::Planned(intent) = draft else {
            panic!("expected a planned text transaction");
        };
        *intent
    }

    fn delta(syncer: &Syncer) -> SyncMsg {
        syncer.current_path_reply(PATH).into_iter().find(|m| matches!(m, SyncMsg::TextDelta { .. })).unwrap()
    }

    fn board() -> (Syncer, Syncer, Syncer, RecoveryState, DeviceId) {
        let admin = DeviceKey::from_seed(&[1; 32]);
        let removed = DeviceKey::from_seed(&[3; 32]).id();
        let mut r = Syncer::new(device_agent(&admin.id(), 1));
        let mut c = Syncer::new(device_agent(&removed, 3));
        let mut b = Syncer::new("teammate");
        r.local_text(PATH, OLD).unwrap();
        c.receive(delta(&r));
        b.receive(delta(&r));
        let mut state = RecoveryState::new(TOPIC, admin.id());
        let revoke = RevokeIntent::new(admin.revoke(removed, [1; 16]), r.snapshot_revoked(removed));
        let id = revoke.id;
        state.prepare_revoke(revoke, &TrustLog::new()).unwrap();
        state.finish_revoke(id).unwrap();
        (r, c, b, state, removed)
    }

    #[test]
    fn recovery_stage_uses_visible_frontier() {
        let (r, mut c, mut b, mut state, _) = board();
        c.local_text(PATH, "world\n").unwrap();
        b.local_text(PATH, "hello world\nteammate\n").unwrap();
        b.receive(delta(&c));
        let intent = planned(
            r.draft_text(
                PATH,
                r.committed_text_base(PATH),
                DraftTextInput::Admitted(delta(&b)),
                state.cuts(),
                true,
                ID,
                &mut RebirthCounter::default(),
            )
            .unwrap(),
        );
        assert!(!intent.undo.is_empty());
        state.plan(intent).unwrap();
        let save = "my work\nhello world\n";
        let p = stage_text(&state.text_intents()[PATH], Lookup::Found(save.into()), [2; 16], r.agent()).unwrap();
        assert_eq!(state.text_intents()[PATH].checkout(&p.before, &p.candidate).unwrap().as_deref(), Some(save));
        let first = record_history(&p.candidate, "").unwrap().unwrap();
        assert!(
            first.content().contains("teammate"),
            "save against old visible bytes must not delete unseen teammate text"
        );
        assert!(first.content().contains("my work"));
        let user = recovery_agent(r.agent(), 'r', [2; 16]);
        assert!(first.next_seq(&user) > 0);
        assert!(first.next_seq(b.agent()) > 0);
        state.stage(PATH, ID, p.clone()).unwrap();
        let state = RecoveryState::decode(&state.encode(), &TOPIC, &state.device).unwrap();
        let i = &state.text_intents()[PATH];
        assert_eq!(stage_text(i, Lookup::Found(save.into()), [3; 16], r.agent()).unwrap(), p);
        let save2 = "my work\nsecond save\nhello world\n";
        let next = stage_text(i, Lookup::Found(save2.into()), [3; 16], r.agent()).unwrap();
        let second = record_history(&next.candidate, "").unwrap().unwrap();
        assert!(second.contains_op_spans(&first.op_spans()));
        assert!(second.contains_op_spans(&i.undo));
        assert!(second.next_seq(&recovery_agent(r.agent(), 'r', [3; 16])) > 0);
        assert!(second.content().contains("teammate") && second.content().contains("second save"));
        assert_eq!(second.content().matches("hello").count(), 1);
        assert!(stage_text(i, Lookup::Unreadable("file read".into()), [4; 16], r.agent()).is_err());
        let mut no_checkout = i.clone();
        no_checkout.phase = ProjectionPhase::Planned { previous: None };
        no_checkout.initial_visible = VisibleBase::Missing;
        assert!(stage_text(&no_checkout, Lookup::Found(save.into()), [4; 16], r.agent()).is_err());
        let mut foreign = Syncer::new("z-foreign");
        foreign.local_text(PATH, OLD).unwrap();
        let foreign_intent = planned(
            r.draft_text(
                PATH,
                r.committed_text_base(PATH),
                DraftTextInput::Admitted(delta(&foreign)),
                state.cuts(),
                true,
                [6; 16],
                &mut RebirthCounter::default(),
            )
            .unwrap(),
        );
        assert!(foreign_intent.prior_visible.is_some());
        assert!(stage_text(&foreign_intent, Lookup::Found(OLD.into()), [8; 16], r.agent()).is_ok());
        assert!(stage_text(&foreign_intent, Lookup::Found(save.into()), [8; 16], r.agent())
            .unwrap_err()
            .contains("differs from candidate"));
    }

    #[test]
    fn recovery_draft_does_not_publish() {
        let guard = ();
        let fence = ReadyFence::new(&guard);
        let (mut r, mut c, _, mut state, removed) = board();
        r.local_text("other.md", "other").unwrap();
        r.local_lww("row.toml", b"x=2\n".to_vec(), 1);
        r.local_lww("keep.toml", b"other".to_vec(), 1);
        c.local_text(PATH, "hello world!\n").unwrap();
        c.local_text(PATH, OLD).unwrap();
        let hello = |r: &Syncer| postcard::to_allocvec(&r.hello()).unwrap();
        let before = hello(&r);
        let generation = r.generation();
        let old_record = r.durable(PATH).unwrap();
        let i = planned(
            r.draft_text(
                PATH,
                r.committed_text_base(PATH),
                DraftTextInput::Admitted(delta(&c)),
                state.cuts(),
                true,
                ID,
                &mut RebirthCounter::default(),
            )
            .unwrap(),
        );
        assert!(i.undo.is_empty(), "fixture generates no undo ops");
        assert!(!i.cut_updates[&removed].sources.is_empty());
        assert!(before == hello(&r), "draft source ops must not appear in the committed Hello vector");
        assert_eq!(r.generation(), generation);
        assert_eq!(r.durable(PATH).unwrap(), old_record);
        let gate = |path: &str| path == PATH || path == "row.toml";
        let Some(SyncMsg::Hello { versions, lww_versions }) = r.hello().without_blocked_paths(gate) else {
            panic!("filtered Hello");
        };
        assert_eq!(versions[0].0, "other.md");
        assert_eq!(lww_versions[0].0, "keep.toml");
        assert!(delta(&r).without_blocked_paths(gate).is_none());
        state.plan(i).unwrap();
        let i = &state.text_intents()[PATH];
        assert_eq!(next_text_effect(Some(i), Lookup::Missing, None, None), TextEffect::Stage);
        assert!(matches!(
            next_text_effect(Some(i), Lookup::Unreadable("read fault".into()), None, None),
            TextEffect::Blocked(_)
        ));
        let p = stage_text(i, Lookup::Found(OLD.into()), [2; 16], r.agent()).unwrap();
        assert_eq!(old_record.disk, p.candidate.disk);
        state.stage(PATH, ID, p.clone()).unwrap();
        let i = &state.text_intents()[PATH];
        assert_eq!(next_text_effect(Some(i), Lookup::Found(old_record.clone()), None, None), TextEffect::WriteRecord);
        assert_eq!(next_text_effect(Some(i), Lookup::Found(p.candidate.clone()), None, None), TextEffect::CheckBefore);
        let TextEffect::MarkReady(observed) = next_text_effect(
            Some(i),
            Lookup::Found(p.candidate.clone()),
            None,
            Some((&Lookup::Found(OLD.into()), &fence)),
        ) else {
            panic!("expected MarkReady after a fresh before match");
        };
        state.ready(PATH, ID, p.id, ReadyAck { record: &p.candidate, native_parent: None, before: observed }).unwrap();
        let i = &state.text_intents()[PATH];
        assert_eq!(next_text_effect(Some(i), Lookup::Missing, None, None), TextEffect::WriteRecord);
        assert!(matches!(
            next_text_effect(Some(i), Lookup::Found(old_record), Some(ProjectionWitness::Installed), None),
            TextEffect::Blocked(_)
        ));
        assert_eq!(
            next_text_effect(Some(i), Lookup::Found(p.candidate.clone()), Some(ProjectionWitness::NotInstalled), None),
            TextEffect::Project
        );
        assert_eq!(
            next_text_effect(Some(i), Lookup::Found(p.candidate.clone()), Some(ProjectionWitness::Installed), None),
            TextEffect::MarkVisible
        );
        state
            .visible(PATH, ID, p.id, VisibleAck { record: &p.candidate, witness: ProjectionWitness::Installed })
            .unwrap();
        assert!(state.cuts()[&removed].cut.paths.is_empty());
        let i = &state.text_intents()[PATH];
        assert_eq!(next_text_effect(Some(i), Lookup::Found(p.candidate.clone()), None, None), TextEffect::Finish);
        state.finish(PATH, ID, p.id, &p.candidate).unwrap();
        assert_eq!(state.cuts()[&removed].cut.paths[PATH].ends[c.agent()], 2);
        r.import_committed_text(&p.candidate).unwrap();
        assert_ne!(before, hello(&r));
        assert_eq!(next_text_effect(state.text_intents().get(PATH), Lookup::Missing, None, None), TextEffect::Done);
    }

    #[test]
    fn recovery_ready_producer_keeps_the_checkout_it_saw() {
        let (r, mut c, mut b, mut state, _) = board();
        c.local_text(PATH, "world\n").unwrap();
        b.local_text(PATH, "hello world\nteammate\n").unwrap();
        b.receive(delta(&c));
        let intent = planned(r.draft_text(PATH, r.committed_text_base(PATH),
            DraftTextInput::Admitted(delta(&b)), state.cuts(), true, ID, &mut RebirthCounter::default()).unwrap());
        state.plan(intent).unwrap();
        let before = Lookup::Found(OLD.into());
        let guard = ();
        let fence = ReadyFence::new(&guard);
        let p = stage_text(&state.text_intents()[PATH], before.clone(), [2; 16], r.agent()).unwrap();
        state.stage(PATH, ID, p.clone()).unwrap();
        let TextEffect::MarkReady(token) = next_text_effect(Some(&state.text_intents()[PATH]),
            Lookup::Found(p.candidate.clone()), None, Some((&before, &fence))) else { panic!("checked before") };
        state.ready(PATH, ID, p.id, ReadyAck { record: &p.candidate, native_parent: None, before: token }).unwrap();
        let ready = state.encode();
        for observation in [Lookup::Found("third state".into()), Lookup::Unreadable("read fault".into())] {
            assert!(state.normalize_for_producer(PATH, ID, p.id, &p.candidate, &observation).is_err());
            assert_eq!(state.encode(), ready);
        }
        let mut installed = state.clone();
        let after = state.text_intents()[PATH].checkout(&p.after, &p.candidate).unwrap().unwrap();
        assert_eq!(installed.normalize_for_producer(PATH, ID, p.id, &p.candidate, &Lookup::Found(after)).unwrap(), ProducerBase::After);
        assert!(matches!(installed.text_intents()[PATH].phase, ProjectionPhase::Visible(_)));
        assert_eq!(next_text_effect(Some(&state.text_intents()[PATH]), Lookup::Found(p.candidate.clone()),
            Some(ProjectionWitness::NotInstalled), None), TextEffect::Project);
        assert_eq!(state.normalize_for_producer(PATH, ID, p.id, &p.candidate, &before).unwrap(), ProducerBase::Before);
        // A crash before the app changes the file leaves the exact previous candidate available.
        let state = RecoveryState::decode(&state.encode(), &TOPIC, &state.device).unwrap();
        let i = &state.text_intents()[PATH];
        assert_eq!(i.phase.projection(), Some(&p));
        let revised = stage_text(i, Lookup::Found("hello world\nmy work\n".into()), [3; 16], r.agent()).unwrap();
        let doc = record_history(&revised.candidate, "").unwrap().unwrap();
        assert!(doc.contains_op_spans(&i.undo));
        assert!(doc.content().contains("teammate") && doc.content().contains("my work"));
        assert_eq!(doc.content().matches("hello").count(), 1);
    }

    #[test]
    fn recovery_ready_rechecks_staged_before() {
        let guard = ();
        let fence = ReadyFence::new(&guard);
        let mut receiver = Syncer::new("receiver");
        receiver.local_text(PATH, "x").unwrap();
        let mut sender = Syncer::new("sender");
        sender.receive(delta(&receiver));
        sender.local_text(PATH, "xy").unwrap();
        let mut state = RecoveryState::new(TOPIC, [1; 32]);
        let i = planned(
            receiver
                .draft_text(
                    PATH,
                    receiver.committed_text_base(PATH),
                    DraftTextInput::Admitted(delta(&sender)),
                    state.cuts(),
                    false,
                    ID,
                    &mut RebirthCounter::default(),
                )
                .unwrap(),
        );
        state.plan(i).unwrap();
        let p = stage_text(&state.text_intents()[PATH], Lookup::Found("x".into()), [2; 16], receiver.agent()).unwrap();
        state.stage(PATH, ID, p.clone()).unwrap();

        // The first record write fails. A producer independently saves the exact expected after.
        // On retry the record is installed, but Ready must not let a restart mistake the save for projection.
        let i = &state.text_intents()[PATH];
        assert_eq!(
            next_text_effect(Some(i), Lookup::Found(receiver.durable(PATH).unwrap()), None, None),
            TextEffect::WriteRecord
        );
        let TextEffect::MarkReady(stale_before) = next_text_effect(
            Some(i),
            Lookup::Found(p.candidate.clone()),
            None,
            Some((&Lookup::Found("x".into()), &fence)),
        ) else {
            panic!("expected token for the first revision");
        };
        let file = Lookup::Found("xy".into());
        assert_eq!(i.checkout(&p.after, &p.candidate).unwrap().as_deref(), Some("xy"));
        assert_eq!(
            next_text_effect(Some(i), Lookup::Found(p.candidate.clone()), None, Some((&file, &fence))),
            TextEffect::Stage,
            "must restage the user save before Ready, even when it matches after"
        );
        let restaged = stage_text(i, file, [3; 16], receiver.agent()).unwrap();
        let doc = record_history(&restaged.candidate, "").unwrap().unwrap();
        assert!(
            doc.next_seq(&recovery_agent(receiver.agent(), 'r', [3; 16])) > 0,
            "the user insert gets its own identity"
        );
        assert!(doc.next_seq(sender.agent()) > 0, "the sender's insert is still present");
        state.stage(PATH, ID, restaged.clone()).unwrap();
        let mut state = RecoveryState::decode(&state.encode(), &TOPIC, &[1; 32]).unwrap();
        assert!(state
            .ready(
                PATH,
                ID,
                restaged.id,
                ReadyAck { record: &restaged.candidate, native_parent: None, before: stale_before }
            )
            .is_err());
        let i = &state.text_intents()[PATH];
        assert_eq!(
            next_text_effect(Some(i), Lookup::Found(p.candidate), None, Some((&Lookup::Found("xy".into()), &fence))),
            TextEffect::WriteRecord
        );
        let record = Lookup::Found(restaged.candidate.clone());
        assert_eq!(
            next_text_effect(Some(i), record.clone(), None, Some((&Lookup::Unreadable("file read".into()), &fence))),
            TextEffect::Blocked("file read".into())
        );
        let TextEffect::MarkReady(before) =
            next_text_effect(Some(i), record, None, Some((&Lookup::Found("xy".into()), &fence)))
        else {
            panic!("expected re-staged before checkout to match the saved file");
        };
        state
            .ready(PATH, ID, restaged.id, ReadyAck { record: &restaged.candidate, native_parent: None, before })
            .unwrap();
    }

    #[test]
    fn recovery_untracked_empty_distinguishes_active_tomb_from_restore() {
        let mut r = Syncer::new("admin");
        r.local_text(PATH, "x").unwrap();
        let Some(SyncMsg::Delete { ids, .. }) = r.local_delete(PATH) else {
            panic!("expected a tomb");
        };
        let tomb = r.durable(PATH).unwrap();
        let cuts = BTreeMap::new();
        assert!(
            r.draft_text(
                PATH,
                VisibleBase::Missing,
                DraftTextInput::LocalSnapshot(""),
                &cuts,
                false,
                ID,
                &mut RebirthCounter::default()
            )
            .is_err(),
            "an active tombstone cannot be covered by a file-only empty create"
        );
        assert!(r
            .draft_text(
                PATH,
                VisibleBase::EmptyUntracked,
                DraftTextInput::StartupScan,
                &cuts,
                false,
                ID,
                &mut RebirthCounter::default()
            )
            .is_err());
        assert_eq!(r.durable(PATH).as_ref(), Some(&tomb));

        r.receive(SyncMsg::Restore { path: PATH.into(), ids });
        let restored = r.durable(PATH).unwrap();
        assert!(is_restore_metadata(&restored));
        assert!(matches!(
            r.draft_text(
                PATH,
                VisibleBase::Missing,
                DraftTextInput::LocalSnapshot(""),
                &cuts,
                false,
                ID,
                &mut RebirthCounter::default()
            )
            .unwrap(),
            TextDraft::CreateUntrackedEmpty
        ));
        assert_eq!(r.durable(PATH).as_ref(), Some(&restored));
        assert!(r.current_path_reply(PATH).is_empty());
    }

    #[test]
    fn recovery_untracked_empty_is_not_absence_or_a_guessed_checkout() {
        let mut r = Syncer::new("admin");
        let cuts = BTreeMap::new();
        assert!(matches!(
            r.draft_text(
                PATH,
                VisibleBase::Missing,
                DraftTextInput::LocalSnapshot(""),
                &cuts,
                true,
                ID,
                &mut RebirthCounter::default()
            )
            .unwrap(),
            TextDraft::CreateUntrackedEmpty
        ));
        assert!(matches!(
            r.draft_text(
                PATH,
                VisibleBase::EmptyUntracked,
                DraftTextInput::LocalDelete,
                &cuts,
                true,
                ID,
                &mut RebirthCounter::default()
            )
            .unwrap(),
            TextDraft::RemoveUntrackedEmpty
        ));
        assert!(matches!(
            r.draft_text(PATH, VisibleBase::EmptyUntracked, DraftTextInput::SavedDelete, &cuts, true, ID, &mut RebirthCounter::default()).unwrap(),
            TextDraft::Unchanged { replies } if replies.is_empty()
        ));
        assert!(r.durable(PATH).is_none());
        let typed = planned(
            r.draft_text(
                PATH,
                VisibleBase::EmptyUntracked,
                DraftTextInput::SavedSnapshot("my first edit"),
                &cuts,
                true,
                ID,
                &mut RebirthCounter::default(),
            )
            .unwrap(),
        );
        r.local_text(PATH, "my first edit").unwrap();
        assert_eq!(r.durable(PATH).as_ref(), Some(&typed.initial)); // exact ordinary ops, no synthetic genesis
        let mut member = Syncer::new("member");
        member.local_text(PATH, "teammate text").unwrap();
        let empty_local = Syncer::new("empty local");
        let remote = planned(
            empty_local
                .draft_text(
                    PATH,
                    VisibleBase::EmptyUntracked,
                    DraftTextInput::Admitted(delta(&member)),
                    &cuts,
                    true,
                    ID,
                    &mut RebirthCounter::default(),
                )
                .unwrap(),
        );
        assert!(stage_text(&remote, Lookup::Unreadable("permission error".into()), [2; 16], r.agent()).is_err());
        let p = stage_text(&remote, Lookup::Found("my first edit".into()), [2; 16], r.agent()).unwrap();
        let text = remote.checkout(&p.after, &p.candidate).unwrap().unwrap();
        assert!(text.contains("my first edit") && text.contains("teammate text"));
        let p = stage_text(&remote, Lookup::Found("".into()), [3; 16], r.agent()).unwrap();
        assert_eq!(remote.checkout(&p.after, &p.candidate).unwrap().as_deref(), Some("teammate text"));
    }
}
