//! Shared write-ahead protocol for native and browser drivers. The journal is board/device-bound;
//! only a checked `Lookup::Missing` permits initializing it. Persist each successful transition
//! before running its effect. Pending paths stay out of restore and publication until `finish`
//! is durable. Store only path IDs in retry queues; the journal owns replayable candidates.
//! A Ready projection's adapter witness must be resolved before it can be made Visible or reset.
//! The record proof is exact history, not the equality of two on-disk file snapshots.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::identity::{entry_id, valid_signed_revoke, DeviceId, TrustEntry};
use crate::provenance::{agent_tag, device_tag};
use crate::sync::{deletable_path, is_text_path, DurableKind, DurablePath};
use crate::text::EgWalkerText;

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
    Present { origin: OpId, frontier: Frontier },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Projection {
    pub id: ProjectionId,
    pub before: VisibleBase,
    pub after: VisibleBase,
    pub candidate: DurablePath,
    pub target_frontier: Frontier,
}

/// Native Ready also binds its witness to the exact destination parent. Browser Ready has no
/// native parent and uses the before/after file observation under its operation lock.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct NativeParent {
    pub dev: u64,
    pub ino: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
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

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct TextIntent {
    pub id: IntentId,
    pub path: String,
    pub initial_visible: VisibleBase,
    pub initial: DurablePath,
    pub target_frontier: Frontier,
    /// Needed only when `initial` cannot resolve `initial_visible` (e.g. an origin replacement).
    pub prior_visible: Option<DurablePath>,
    pub undo: Vec<OpSpan>,
    pub cut_updates: BTreeMap<DeviceId, CutUpdate>,
    pub phase: ProjectionPhase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectionWitness {
    NotInstalled,
    Installed,
}

/// Issued only after checking the canonical record and (native) preparing the stage witness.
pub struct ReadyAck<'a> {
    pub record: &'a DurablePath,
    pub native_parent: Option<NativeParent>,
}

/// Issued only after verifying a completed projection against its storage adapter.
pub struct VisibleAck<'a> {
    pub record: &'a DurablePath,
    pub witness: ProjectionWitness,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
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
        let (magic, state): (&str, Self) = postcard::from_bytes(bytes).map_err(|e| e.to_string())?;
        // Map deserialization alone accepts duplicate keys. Only our canonical encoding (including
        // nested ordered maps) is accepted, which also rejects trailing bytes.
        if magic != RECOVERY_MAGIC || &state.topic != topic || &state.device != device || state.encode() != bytes {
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

    pub fn prepare_revoke(&mut self, intent: RevokeIntent) -> Result<(), &'static str> {
        if self.revoke.is_some() || !valid_revoke(&intent, &self.device) {
            return Err("invalid revoke or another revoke is prepared");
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
        if p.id != revision || !record_proves_intent(ack.record, intent, p) {
            return Err("unproven Staged record");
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

    /// Cut advancement and path release are one journal mutation. Publish only after it persists.
    pub fn finish(
        &mut self,
        path: &str,
        id: IntentId,
        revision: ProjectionId,
        record: &DurablePath,
    ) -> Result<TextIntent, &'static str> {
        let intent = self.intent_mut(path, id)?;
        let ProjectionPhase::Visible(p) = &intent.phase else {
            return Err("projection is not Visible");
        };
        if p.id != revision || !record_proves_intent(record, intent, p) {
            return Err("unproven Visible record");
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
    if ops.is_empty() && tomb.is_some() {
        return Ok(None);
    }
    let doc = decode_history(ops, agent)?;
    if tomb.is_some_and(|t| t.origin != doc.origin()) {
        return Err("tombstone origin does not match its history");
    }
    Ok(Some(doc))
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

fn resolve_visible(base: &VisibleBase, doc: Option<&EgWalkerText>) -> Result<Option<String>, &'static str> {
    match base {
        VisibleBase::Missing => Ok(None),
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
            if prior.path != self.path || resolve_visible(&self.initial_visible, doc.as_ref()).is_ok() {
                return false;
            }
        }
        is_tip(doc.as_ref(), &self.target_frontier)
            && self.history_proves(doc.as_ref())
            && self.checkout(&self.initial_visible, &self.initial).is_ok()
            && self.phase.projection().is_none_or(|p| self.valid_projection(p))
    }

    fn valid_projection(&self, p: &Projection) -> bool {
        if p.candidate.path != self.path {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::DeviceKey;
    use crate::provenance::device_agent;
    use crate::sync::{fingerprint, Syncer};

    const PATH: &str = "card.md";
    const TOPIC: [u8; 32] = [42; 32];
    const ID: IntentId = [1; 16];
    const REVISION: ProjectionId = [2; 16];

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
        assert!(state.prepare_revoke(forged).is_err());
        state.prepare_revoke(revoke.clone()).unwrap();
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

    #[test]
    fn recovery_journal_transitions() {
        let (mut state, intent, p, stale, removed) = fixture();
        let device = state.device;
        let roundtrip = |s: &RecoveryState| RecoveryState::decode(&s.encode(), &TOPIC, &device).unwrap();
        state.plan(intent.clone()).unwrap();
        state = roundtrip(&state);
        assert_eq!(state.text_intents()[PATH], intent);
        assert!(state.plan(TextIntent { id: [5; 16], ..intent }).is_err());
        state.stage(PATH, ID, p.clone()).unwrap();
        state = roundtrip(&state);
        assert!(state.ready(PATH, ID, REVISION, ReadyAck { record: &stale, native_parent: None }).is_err());
        state
            .ready(
                PATH,
                ID,
                REVISION,
                ReadyAck { record: &p.candidate, native_parent: Some(NativeParent { dev: 1, ino: 2 }) },
            )
            .unwrap();
        state = roundtrip(&state);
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
        assert!(RecoveryState::decode(&crate::provenance::LateMarks::default().encode(), &TOPIC, &device).is_err());
    }
}
