//! Pure projection witness classification, `plan_text` decision trees,
//! empty-over-tomb & confirmed-delete drafting rules, finish reconciliation,
//! and publication-gate checks shared by native and browser executors.

use std::collections::{BTreeMap, BTreeSet};

use crate::security::identity::DeviceId;
use crate::sync::{is_text_path, Change, DurableKind, DurablePath, SyncMsg, Syncer};

use super::{
    record_proves_intent, ActiveCut, DraftTextInput, IntentId, Lookup, Projection,
    ProjectionPhase, ProjectionWitness, RebirthCounter, RecoveryState, TextDraft, TextIntent,
    VisibleBase,
};

/// Classification of an observed visible file against a `Ready` projection's
/// `before` and `after` checkouts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WitnessClass {
    /// Observed checkout matches `projection.after()`.
    Installed,
    /// Observed checkout matches `projection.before()`, or is an incomplete
    /// zero-byte create (`before == None && observed == Some("")`).
    NotInstalled,
    /// Observed checkout matches neither `before` nor `after`.
    Diverged,
}

impl WitnessClass {
    pub fn into_projection_witness(self) -> Option<ProjectionWitness> {
        match self {
            Self::Installed => Some(ProjectionWitness::Installed),
            Self::NotInstalled => Some(ProjectionWitness::NotInstalled),
            Self::Diverged => None,
        }
    }
}

/// Classify a browser visible-file observation against a `Ready` projection's
/// `before` and `after` checkouts.
pub fn classify_browser_witness(
    before: Option<&str>,
    after: Option<&str>,
    observed: Option<&str>,
) -> WitnessClass {
    if observed == after {
        WitnessClass::Installed
    } else if observed == before || (before.is_none() && observed == Some("")) {
        WitnessClass::NotInstalled
    } else {
        WitnessClass::Diverged
    }
}

/// Resolve `before`/`after` checkouts for `projection` and classify `observed`.
pub fn classify_ready_witness(
    intent: &TextIntent,
    projection: &Projection,
    observed: &Lookup<String>,
) -> Result<WitnessClass, String> {
    let actual = match observed {
        Lookup::Found(text) => Some(text.as_str()),
        Lookup::Missing => None,
        Lookup::Unreadable(err) => return Err(err.clone()),
    };
    let before = intent
        .checkout(projection.before(), projection.candidate())
        .map_err(str::to_owned)?;
    let after = intent
        .checkout(projection.after(), projection.candidate())
        .map_err(str::to_owned)?;
    Ok(classify_browser_witness(
        before.as_deref(),
        after.as_deref(),
        actual,
    ))
}

/// Classify a native atomic-rename stage witness.
///
/// For a delete projection, installation is proven if either the destination is
/// already absent or the stage-backup exists. For a write projection,
/// installation is proven once the staged temp file has been renamed away.
pub fn classify_native_stage_witness(
    is_delete: bool,
    destination_absent: bool,
    stage_exists: bool,
) -> ProjectionWitness {
    let installed = if is_delete {
        destination_absent || stage_exists
    } else {
        !stage_exists
    };
    if installed {
        ProjectionWitness::Installed
    } else {
        ProjectionWitness::NotInstalled
    }
}

/// Whether a fenced browser read of `path` must inspect the canonical record
/// to resolve an in-flight `Ready` projection.
pub fn needs_fenced_record_check(state: &RecoveryState, path: &str) -> bool {
    matches!(
        state.text_intents().get(path).map(TextIntent::phase),
        Some(ProjectionPhase::Ready {
            native_parent: None,
            ..
        })
    )
}

/// Resolve the visible text a browser app read should observe for `path`.
///
/// While a browser `Ready` projection is unresolved, an empty OPFS handle may
/// be an incomplete first create; only when the canonical record proves the
/// projection AND `raw == after` is `raw` exposed, otherwise the journal's
/// prior `before` checkout is returned.
pub fn resolve_fenced_visible_text(
    state: &RecoveryState,
    path: &str,
    raw: Option<String>,
    record: Option<&Lookup<DurablePath>>,
) -> Result<Option<String>, &'static str> {
    let Some(intent) = state.text_intents().get(path) else {
        return Ok(raw);
    };
    let ProjectionPhase::Ready {
        projection,
        native_parent: None,
    } = intent.phase()
    else {
        return Ok(raw);
    };
    let before = intent.checkout(projection.before(), projection.candidate())?;
    let after = intent.checkout(projection.after(), projection.candidate())?;
    if record.is_some_and(
        |rec| matches!(rec, Lookup::Found(r) if record_proves_intent(r, intent, projection)),
    ) && raw == after
    {
        return Ok(raw);
    }
    Ok(before)
}

/// Whether `record` is a standalone metadata-only `Restore` (`TextReborn` with
/// no live text operations).
pub fn is_standalone_restore(record: &DurablePath) -> bool {
    matches!(&record.kind, DurableKind::TextReborn { ops, .. } if ops.is_empty())
}

/// Whether `observed` is an empty file sitting over an active tomb for `path`.
pub fn is_empty_over_tomb(syncer: &Syncer, path: &str, observed: Option<&str>) -> bool {
    observed == Some("") && syncer.is_tombstoned(path)
}

/// Whether an incoming `Restore` may proceed directly over an empty file beside
/// an active tomb (without first drafting a saved snapshot).
pub fn is_restore_over_empty_tomb(
    syncer: &Syncer,
    path: &str,
    observed: Option<&str>,
    incoming_restore: bool,
) -> bool {
    incoming_restore && is_empty_over_tomb(syncer, path, observed)
}

/// Validate that a `TextDraft` produced for a `Restore` over an empty tomb is
/// an exact standalone metadata-only restore intent.
pub fn restore_over_empty_intent(draft: TextDraft) -> Result<TextIntent, &'static str> {
    if let TextDraft::Planned(intent) = draft {
        if is_standalone_restore(intent.initial()) {
            return Ok(*intent);
        }
    }
    Err("empty checkout over an active tomb; waiting for a Restore covering the tomb")
}

/// Pure summary of comparing the observed visible file for `path` against the
/// committed `Syncer` state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckoutObservation {
    pub base: VisibleBase,
    pub differs: bool,
    pub empty_over_tomb: bool,
}

/// Analyze an observed visible file against a `Syncer` hydrated with `record`.
pub fn analyze_checkout(
    syncer: &Syncer,
    path: &str,
    record: Option<&DurablePath>,
    observed: Option<&str>,
) -> Result<CheckoutObservation, String> {
    let mut base = syncer.committed_text_base(path);
    if base == VisibleBase::Missing
        && observed == Some("")
        && record.is_none_or(is_standalone_restore)
    {
        base = VisibleBase::EmptyUntracked;
    }
    let projected = match syncer.current_path_write(path).change {
        Some(Change::Write { bytes, .. }) => {
            Some(String::from_utf8(bytes).map_err(|e| e.to_string())?)
        }
        _ if base == VisibleBase::EmptyUntracked => Some(String::new()),
        _ => None,
    };
    let differs = observed != projected.as_deref();
    let empty_over_tomb = is_empty_over_tomb(syncer, path, observed);
    Ok(CheckoutObservation {
        base,
        differs,
        empty_over_tomb,
    })
}

/// Decision for the pre-admission / startup observation step on a text path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObserveDecision {
    /// An empty file sits beside a tomb and an incoming `Restore` can resolve
    /// the tomb metadata-only before reobserving the file.
    EmptyOverTomb,
    /// Observed non-empty (or changed) file differs from the committed checkout.
    DraftSavedSnapshot,
    /// Observed absence differs from the committed checkout and removal is confirmed.
    DraftSavedDelete,
    /// Observed absence differs, but native requires an explicit removal confirmation first.
    AwaitingConfirmedRemoval,
    /// Checkout matches committed state, and a startup/recovery scan is requested.
    StartupScan,
    /// Checkout matches committed state; proceed directly with the caller's input.
    Clean,
}

/// Pure decision tree for observing a text checkout before admitting or
/// applying a local/remote change.
pub fn decide_observation(
    observed: Option<&str>,
    obs: &CheckoutObservation,
    incoming_restore: bool,
    require_confirmed_delete: bool,
    confirmed_missing: bool,
    scan_on_unchanged: bool,
) -> ObserveDecision {
    if incoming_restore && obs.empty_over_tomb {
        return ObserveDecision::EmptyOverTomb;
    }
    if obs.differs {
        return match observed {
            Some(_) => ObserveDecision::DraftSavedSnapshot,
            None if !require_confirmed_delete || confirmed_missing => {
                ObserveDecision::DraftSavedDelete
            }
            None => ObserveDecision::AwaitingConfirmedRemoval,
        };
    }
    if scan_on_unchanged {
        ObserveDecision::StartupScan
    } else {
        ObserveDecision::Clean
    }
}

/// Decision for reobserving a path during a post-commit follow-up (e.g. after a
/// metadata-only Restore or confirmed SavedDelete finished).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FollowUpDecision {
    /// Empty file still sits over an active tomb; keep the path blocked.
    BlockEmptyOverTomb,
    /// Observed file differs from committed checkout; draft a saved snapshot.
    DraftSavedSnapshot,
    /// Observed absence differs and removal is confirmed; draft a saved delete.
    DraftSavedDelete,
    /// Observed absence differs without confirmation; keep awaiting confirmation.
    AwaitingConfirmedRemoval,
    /// Checkout matches committed state; path can be released.
    Clean,
}

/// Pure decision tree for post-commit follow-up reobservation.
pub fn decide_follow_up(
    observed: Option<&str>,
    obs: &CheckoutObservation,
    confirmed_missing: bool,
) -> FollowUpDecision {
    if obs.empty_over_tomb {
        return FollowUpDecision::BlockEmptyOverTomb;
    }
    if obs.differs {
        return match observed {
            Some(_) => FollowUpDecision::DraftSavedSnapshot,
            None if confirmed_missing => FollowUpDecision::DraftSavedDelete,
            None => FollowUpDecision::AwaitingConfirmedRemoval,
        };
    }
    FollowUpDecision::Clean
}

/// Filter `state.cuts()` to exclude devices that have already been re-authorized
/// in live trust (pending durable `drop_cut`).
pub fn active_cuts_for_plan(
    state: &RecoveryState,
    is_authorized: impl Fn(&DeviceId) -> bool,
) -> BTreeMap<DeviceId, ActiveCut> {
    state
        .cuts()
        .iter()
        .filter(|(device, _)| !is_authorized(device))
        .map(|(device, cut)| (*device, cut.clone()))
        .collect()
}

/// Whether `draft` references any cut update whose revoke ID is no longer active
/// in `state.cuts()`.
pub fn draft_has_stale_cuts(draft: &TextIntent, state: &RecoveryState) -> bool {
    draft
        .cut_updates()
        .iter()
        .any(|(device, update)| {
            state
                .cuts()
                .get(device)
                .is_none_or(|active| active.revoke_id != update.revoke_id)
        })
}

/// Whether an inbound drafted intent is an ordinary merge with no compensation,
/// no cut advancement, and no delete-echo side effects.
pub fn is_ordinary_inbound_merge(inbound: bool, is_delete: bool, intent: &TextIntent) -> bool {
    let may_echo = is_delete && !matches!(intent.initial().kind, DurableKind::Deleted { .. });
    inbound && !may_echo && intent.undo().is_empty() && intent.cut_updates().is_empty()
}

/// Shared pure `plan_text` drafting helper. Copies ephemeral text-resync progress
/// from `resync_source` when its durable record matches `scratch`, then invokes
/// `draft_text_with_resync` or `draft_text`.
#[allow(clippy::too_many_arguments)]
pub fn plan_text_draft(
    scratch: &mut Syncer,
    path: &str,
    base: VisibleBase,
    input: DraftTextInput<'_>,
    cuts: &BTreeMap<DeviceId, ActiveCut>,
    can_plan_undo: bool,
    id: IntentId,
    rebirths: &mut RebirthCounter,
    with_resync: bool,
    resync_source: Option<&Syncer>,
) -> Result<TextDraft, String> {
    if let Some(source) = resync_source {
        if scratch.durable(path) == source.durable(path) {
            scratch.copy_text_resync(path, source);
        }
    }
    if with_resync {
        scratch.draft_text_with_resync(path, base, input, cuts, can_plan_undo, id, rebirths)
    } else {
        scratch.draft_text(path, base, input, cuts, can_plan_undo, id, rebirths)
    }
}

/// Outcome of evaluating a finishing intent against the currently visible file.
#[derive(Clone, Debug, PartialEq)]
pub struct FinishCheckout {
    /// `Some(checkout)` when `intent` finished from `ProjectionPhase::Visible(_)`,
    /// or `None` for metadata-only finishes (`Staged`/`Ready`).
    pub installed: Option<Option<String>>,
    /// UI/app change notification for the installed checkout, if any.
    pub notify: Option<Change>,
    /// Whether the path must be reobserved after durable `finish` and import.
    pub observe_again: bool,
}

/// Evaluate checkout notification and post-finish reobservation for a `Finish`
/// transition.
pub fn evaluate_finish_checkout(
    path: &str,
    intent: &TextIntent,
    projection: &Projection,
    current_observed: Option<&str>,
) -> Result<FinishCheckout, &'static str> {
    if !matches!(intent.phase(), ProjectionPhase::Visible(_)) {
        return Ok(FinishCheckout {
            installed: None,
            notify: None,
            observe_again: true,
        });
    }
    let installed = intent.checkout(projection.after(), projection.candidate())?;
    let observe_again = current_observed != installed.as_deref();
    let notify = Some(match &installed {
        Some(text) => Change::Write {
            path: path.to_owned(),
            bytes: text.as_bytes().to_vec(),
        },
        None => Change::Remove {
            path: path.to_owned(),
        },
    });
    Ok(FinishCheckout {
        installed: Some(installed),
        notify,
        observe_again,
    })
}

/// Post-finish cut reconciliation result after `RecoveryState::finish` has
/// credited the completed intent's cut updates.
#[derive(Clone, Debug, PartialEq)]
pub enum FinishReconciliation {
    /// No further compensation is needed.
    Complete,
    /// A follow-up compensation intent must be planned atomically in the same
    /// journal update before releasing the path.
    Reconcile(Box<TextIntent>),
    /// Compensation is required, but this session does not hold the compensator
    /// lease; retain the old intent and cuts together until a lease holder runs.
    AwaitingCompensator,
}

/// Check active cuts against the newly committed `record` after `state.finish`.
pub fn plan_finish_reconciliation(
    state: &RecoveryState,
    path: &str,
    writer: &str,
    record: &DurablePath,
    can_plan_undo: bool,
    next_id: IntentId,
    rebirths: &mut RebirthCounter,
) -> Result<FinishReconciliation, String> {
    if state.cuts().is_empty() {
        return Ok(FinishReconciliation::Complete);
    }
    let mut committed = Syncer::new(writer);
    committed.import_committed_text(record)?;
    let draft = committed.draft_text(
        path,
        committed.committed_text_base(path),
        DraftTextInput::StartupScan,
        state.cuts(),
        true,
        next_id,
        rebirths,
    )?;
    match draft {
        TextDraft::Planned(next) => {
            if can_plan_undo {
                Ok(FinishReconciliation::Reconcile(next))
            } else {
                Ok(FinishReconciliation::AwaitingCompensator)
            }
        }
        _ => Ok(FinishReconciliation::Complete),
    }
}

/// Scope of canonical-record publication verification required before answering
/// or broadcasting a `SyncMsg`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublicationCheckScope<'a> {
    /// Verify every cached text path (required before publishing a `Hello`).
    AllCachedText,
    /// Verify a single text path (required before answering `Resync { path }`).
    SinglePath(&'a str),
    /// Only check the blocked set (no canonical record scan required).
    BlockedOnly,
}

/// Classify what canonical-record verification `msg` requires under the
/// publication gate.
pub fn publication_check_scope(msg: &SyncMsg) -> PublicationCheckScope<'_> {
    match msg {
        SyncMsg::Hello { .. } | SyncMsg::ScopedHello { .. } => PublicationCheckScope::AllCachedText,
        SyncMsg::Resync { path } if is_text_path(path) => PublicationCheckScope::SinglePath(path),
        _ => PublicationCheckScope::BlockedOnly,
    }
}

/// Whether a cached in-memory text record matches the canonical durable record.
pub fn cached_record_matches_canonical(
    cached: &DurablePath,
    canonical: &Lookup<DurablePath>,
) -> bool {
    matches!(canonical, Lookup::Found(record) if record == cached)
}

/// Shared publication gate predicate: `path` may only be published if it is not
/// blocked, has no active journal intent in `state`, and its cached record
/// matches canonical storage.
pub fn can_publish_path(
    path: &str,
    blocked: &BTreeSet<String>,
    state: Option<&RecoveryState>,
    cached_matches_canonical: bool,
) -> bool {
    cached_matches_canonical
        && !blocked.contains(path)
        && state.is_none_or(|s| !s.text_intents().contains_key(path))
}

/// Filter `msg` through `blocked`, dropping the message if it targets a blocked
/// path or stripping blocked entries from `Hello` inventories.
pub fn checked_publication(msg: SyncMsg, blocked: &BTreeSet<String>) -> Option<SyncMsg> {
    msg.without_blocked_paths(|p| blocked.contains(p))
}

/// Whether a `Hello` inventory names any path in `paths`.
pub fn hello_names_any(hello: &SyncMsg, paths: &BTreeSet<String>) -> bool {
    let (SyncMsg::Hello {
        versions,
        lww_versions,
    }
    | SyncMsg::ScopedHello {
        versions,
        lww_versions,
        ..
    }) = hello
    else {
        return false;
    };
    versions
        .iter()
        .map(|(path, _)| path)
        .chain(lww_versions.iter().map(|(path, _)| path))
        .any(|path| paths.contains(path))
}

/// If `msg` is a text-path mutation routed through the text recovery lane,
/// return its canonical path.
pub fn text_mutation_path(msg: &SyncMsg) -> Option<&str> {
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

/// Whether `msg` attempts to mutate a text path (or text-aliasing path) over a
/// disallowed non-text channel (or sends a `TextDelta` for a non-text path).
pub fn is_disallowed_text_channel(msg: &SyncMsg, addresses_text: impl Fn(&str) -> bool) -> bool {
    if !msg.is_read_request()
        && msg.path().is_some_and(addresses_text)
        && text_mutation_path(msg).is_none()
    {
        return true;
    }
    matches!(msg, SyncMsg::TextDelta { path, .. } if !is_text_path(path))
}

/// Collect all cached text paths currently tracked by `syncer` (both live
/// documents and tombstoned text paths).
pub fn cached_text_paths(syncer: &Syncer) -> BTreeSet<String> {
    let SyncMsg::Hello { versions, .. } = syncer.hello() else {
        unreachable!("Hello inventory")
    };
    versions
        .into_iter()
        .map(|(path, _)| path)
        .chain(syncer.tombstoned_paths())
        .filter(|path| is_text_path(path))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::identity::{DeviceKey, TrustLog};
    use crate::security::provenance::device_agent;
    use crate::sync::recovery::{
        next_text_effect, stage_text, LateCut, ReadyAck, ReadyFence, RevokeIntent, TextEffect,
    };

    const PATH: &str = "card.md";

    fn planned_local_intent(
        syncer: &Syncer,
        base: VisibleBase,
        input: DraftTextInput<'_>,
        id: IntentId,
    ) -> TextIntent {
        match syncer
            .draft_text(
                PATH,
                base,
                input,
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

    fn ready_state_for_create(text: &str) -> (RecoveryState, DurablePath) {
        let mut syncer = Syncer::new("writer");
        let intent = planned_local_intent(
            &syncer,
            VisibleBase::Missing,
            DraftTextInput::LocalSnapshot(text),
            [1; 16],
        );
        let mut state = RecoveryState::new([7; 32], [2; 32]);
        state.plan(intent).unwrap();
        let staged = stage_text(
            &state.text_intents()[PATH],
            Lookup::Missing,
            [3; 16],
            "writer",
        )
        .unwrap();
        let record = staged.candidate().clone();
        state.stage(PATH, [1; 16], staged).unwrap();
        let fence = ReadyFence::new(&syncer);
        let TextEffect::MarkReady(before) = next_text_effect(
            state.text_intents().get(PATH),
            Lookup::Found(record.clone()),
            None,
            Some((&Lookup::Missing, &fence)),
        ) else {
            panic!("expected MarkReady");
        };
        state
            .ready(
                PATH,
                [1; 16],
                [3; 16],
                ReadyAck {
                    record: &record,
                    native_parent: None,
                    before,
                },
            )
            .unwrap();
        syncer.import_committed_text(&record).unwrap();
        (state, record)
    }

    #[test]
    fn witness_classification_covers_installed_not_installed_incomplete_create_and_diverged() {
        assert_eq!(
            classify_browser_witness(Some("old"), Some("new"), Some("new")),
            WitnessClass::Installed
        );
        assert_eq!(
            classify_browser_witness(Some("old"), Some("new"), Some("old")),
            WitnessClass::NotInstalled
        );
        assert_eq!(
            classify_browser_witness(None, Some("new"), Some("")),
            WitnessClass::NotInstalled
        );
        assert_eq!(
            classify_browser_witness(None, Some("new"), None),
            WitnessClass::NotInstalled
        );
        assert_eq!(
            classify_browser_witness(Some("old"), Some("new"), Some("other")),
            WitnessClass::Diverged
        );
        assert_eq!(
            WitnessClass::Installed.into_projection_witness(),
            Some(ProjectionWitness::Installed)
        );
        assert_eq!(
            WitnessClass::NotInstalled.into_projection_witness(),
            Some(ProjectionWitness::NotInstalled)
        );
        assert_eq!(WitnessClass::Diverged.into_projection_witness(), None);

        // Native write vs delete stage witnesses.
        assert_eq!(
            classify_native_stage_witness(false, false, false),
            ProjectionWitness::Installed
        );
        assert_eq!(
            classify_native_stage_witness(false, false, true),
            ProjectionWitness::NotInstalled
        );
        assert_eq!(
            classify_native_stage_witness(true, true, false),
            ProjectionWitness::Installed
        );
        assert_eq!(
            classify_native_stage_witness(true, false, true),
            ProjectionWitness::Installed
        );
        assert_eq!(
            classify_native_stage_witness(true, false, false),
            ProjectionWitness::NotInstalled
        );
    }

    #[test]
    fn ready_witness_and_fenced_visible_text_gate_on_canonical_record() {
        let (state, record) = ready_state_for_create("hello");
        assert!(needs_fenced_record_check(&state, PATH));
        assert!(!needs_fenced_record_check(&state, "other.md"));

        let intent = &state.text_intents()[PATH];
        let proj = intent.phase().projection().unwrap();
        assert_eq!(
            classify_ready_witness(intent, proj, &Lookup::Found("hello".into())).unwrap(),
            WitnessClass::Installed
        );
        assert_eq!(
            classify_ready_witness(intent, proj, &Lookup::Found(String::new())).unwrap(),
            WitnessClass::NotInstalled
        );
        assert_eq!(
            classify_ready_witness(intent, proj, &Lookup::Found("corrupt".into())).unwrap(),
            WitnessClass::Diverged
        );
        assert!(
            classify_ready_witness(intent, proj, &Lookup::Unreadable("io".into())).is_err()
        );

        // Proven record + matching after exposes installed text.
        assert_eq!(
            resolve_fenced_visible_text(
                &state,
                PATH,
                Some("hello".into()),
                Some(&Lookup::Found(record.clone())),
            )
            .unwrap(),
            Some("hello".into())
        );
        // Incomplete zero-byte create is masked back to `before` (None).
        assert_eq!(
            resolve_fenced_visible_text(
                &state,
                PATH,
                Some(String::new()),
                Some(&Lookup::Found(record)),
            )
            .unwrap(),
            None
        );
        // Missing record refuses to expose `after`, falling back to `before`.
        assert_eq!(
            resolve_fenced_visible_text(
                &state,
                PATH,
                Some("hello".into()),
                Some(&Lookup::Missing),
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn empty_over_tomb_and_confirmed_delete_observation_rules() {
        let mut writer = Syncer::new("writer");
        writer.local_text(PATH, "hello").unwrap();
        writer.local_delete(PATH).unwrap();
        assert!(writer.is_tombstoned(PATH));

        // Empty file over active tomb: detected as empty_over_tomb and differs.
        let obs = analyze_checkout(&writer, PATH, writer.durable(PATH).as_ref(), Some("")).unwrap();
        assert!(obs.empty_over_tomb);
        assert!(obs.differs);
        assert_eq!(
            decide_observation(Some(""), &obs, true, true, false, false),
            ObserveDecision::EmptyOverTomb
        );
        assert_eq!(
            decide_observation(Some(""), &obs, false, true, false, false),
            ObserveDecision::DraftSavedSnapshot
        );
        assert_eq!(
            decide_follow_up(Some(""), &obs, false),
            FollowUpDecision::BlockEmptyOverTomb
        );

        // Missing file against a live text checkout requires confirmation on native.
        let mut live = Syncer::new("live");
        live.local_text(PATH, "present").unwrap();
        let missing_obs =
            analyze_checkout(&live, PATH, live.durable(PATH).as_ref(), None).unwrap();
        assert!(missing_obs.differs);
        assert!(!missing_obs.empty_over_tomb);
        assert_eq!(
            decide_observation(None, &missing_obs, false, true, false, false),
            ObserveDecision::AwaitingConfirmedRemoval
        );
        assert_eq!(
            decide_observation(None, &missing_obs, false, true, true, false),
            ObserveDecision::DraftSavedDelete
        );
        assert_eq!(
            decide_observation(None, &missing_obs, false, false, false, false),
            ObserveDecision::DraftSavedDelete
        );
        assert_eq!(
            decide_follow_up(None, &missing_obs, false),
            FollowUpDecision::AwaitingConfirmedRemoval
        );
        assert_eq!(
            decide_follow_up(None, &missing_obs, true),
            FollowUpDecision::DraftSavedDelete
        );

        // Empty file beside no record or standalone restore is EmptyUntracked (clean).
        let empty_syncer = Syncer::new("empty");
        let untracked = analyze_checkout(&empty_syncer, PATH, None, Some("")).unwrap();
        assert_eq!(untracked.base, VisibleBase::EmptyUntracked);
        assert!(!untracked.differs);
        assert_eq!(
            decide_observation(Some(""), &untracked, false, true, false, false),
            ObserveDecision::Clean
        );
        assert_eq!(
            decide_observation(Some(""), &untracked, false, true, false, true),
            ObserveDecision::StartupScan
        );
    }

    #[test]
    fn restore_over_empty_intent_requires_standalone_restore() {
        let mut syncer = Syncer::new("writer");
        let del = {
            syncer.local_text(PATH, "hello").unwrap();
            syncer.local_delete(PATH).unwrap()
        };
        let SyncMsg::Delete { ids, .. } = del else {
            panic!("expected delete");
        };
        let restore = SyncMsg::Restore {
            path: PATH.into(),
            ids,
        };
        let draft = syncer
            .draft_text(
                PATH,
                VisibleBase::Missing,
                DraftTextInput::Admitted(restore),
                &BTreeMap::new(),
                true,
                [9; 16],
                &mut RebirthCounter::default(),
            )
            .unwrap();
        let intent = restore_over_empty_intent(draft).unwrap();
        assert!(is_standalone_restore(intent.initial()));

        // Non-standalone draft is rejected.
        let non_restore = TextDraft::Unchanged { replies: vec![] };
        assert!(restore_over_empty_intent(non_restore).is_err());
    }

    #[test]
    fn finish_reconciliation_enforces_compensator_lease_on_active_cuts() {
        let founder = DeviceKey::generate();
        let revokee = DeviceKey::generate();
        let topic = [5; 32];
        use crate::security::identity::Role;
        let mut trust = TrustLog::new();
        trust.set_board(crate::security::identity::BoardBinding::legacy(topic));
        assert!(trust.apply(founder.genesis()));
        assert!(trust.apply(founder.grant(revokee.id(), Role::Member, [10; 16])));
        let revoke = founder.revoke(revokee.id(), [11; 16]);
        let mut state = RecoveryState::new(topic, founder.id());
        let cut = LateCut {
            device: revokee.id(),
            paths: BTreeMap::new(),
        };
        let revoke_intent = RevokeIntent::new(revoke, cut);
        let revoke_id = revoke_intent.id;
        state.prepare_revoke(revoke_intent, &trust).unwrap();
        state.finish_revoke(revoke_id).unwrap();

        let revokee_agent = device_agent(&revokee.id(), 1);
        let mut bad_peer = Syncer::new(revokee_agent);
        bad_peer.local_text(PATH, "late evil edit").unwrap();
        let record = bad_peer.durable(PATH).unwrap();

        // Without lease -> AwaitingCompensator.
        let rec = plan_finish_reconciliation(
            &state,
            PATH,
            "founder",
            &record,
            false,
            [20; 16],
            &mut RebirthCounter::default(),
        )
        .unwrap();
        assert_eq!(rec, FinishReconciliation::AwaitingCompensator);

        // With lease -> Reconcile with undo spans.
        let rec = plan_finish_reconciliation(
            &state,
            PATH,
            "founder",
            &record,
            true,
            [21; 16],
            &mut RebirthCounter::default(),
        )
        .unwrap();
        assert!(matches!(rec, FinishReconciliation::Reconcile(intent) if !intent.undo().is_empty()));

        // Active-cuts filter drops re-authorized devices.
        let filtered = active_cuts_for_plan(&state, |d| d == &revokee.id());
        assert!(filtered.is_empty());
    }

    #[test]
    fn publication_gate_and_channel_checks() {
        let mut syncer = Syncer::new("writer");
        let delta = syncer.local_text(PATH, "hello").unwrap();
        let record = syncer.durable(PATH).unwrap();
        let hello = syncer.hello();

        assert_eq!(
            publication_check_scope(&hello),
            PublicationCheckScope::AllCachedText
        );
        assert_eq!(
            publication_check_scope(&SyncMsg::Resync { path: PATH.into() }),
            PublicationCheckScope::SinglePath(PATH)
        );
        assert_eq!(
            publication_check_scope(&SyncMsg::Resync {
                path: "meta.json".into()
            }),
            PublicationCheckScope::BlockedOnly
        );
        assert_eq!(text_mutation_path(&delta), Some(PATH));
        assert!(is_disallowed_text_channel(
            &SyncMsg::TextDelta {
                path: "meta.json".into(),
                ops: vec![],
                vv: vec![],
                origin: None,
            },
            |_| false
        ));
        assert!(is_disallowed_text_channel(
            &SyncMsg::Lww {
                path: "CARD.MD".into(),
                version: 1,
                bytes: vec![],
            },
            |p| p.eq_ignore_ascii_case(PATH)
        ));

        let mut blocked = BTreeSet::new();
        assert!(cached_record_matches_canonical(
            &record,
            &Lookup::Found(record.clone())
        ));
        assert!(!cached_record_matches_canonical(&record, &Lookup::Missing));
        assert!(can_publish_path(PATH, &blocked, None, true));
        assert!(!can_publish_path(PATH, &blocked, None, false));

        blocked.insert(PATH.into());
        assert!(!can_publish_path(PATH, &blocked, None, true));
        assert!(hello_names_any(&hello, &blocked));
        let filtered = checked_publication(hello, &blocked).unwrap();
        assert!(!hello_names_any(&filtered, &blocked));
        assert!(cached_text_paths(&syncer).contains(PATH));
    }
}
