use std::collections::BTreeMap;

use riftpipe_core::sync::recovery::{
    next_text_effect, stage_text, DraftTextInput, Lookup, ProjectionWitness, ReadyAck, ReadyFence, RebirthCounter,
    RecoveryState, TextDraft, TextEffect, TextIntent, VisibleAck, VisibleBase,
};
use riftpipe_core::sync::{DurableKind, SyncMsg, Syncer};

const PATH: &str = "card.md";
const ORIGINAL: &str = "deleted text";
const TOPIC: [u8; 32] = [4; 32];
const DEVICE: [u8; 32] = [5; 32];
const DELETE: [u8; 16] = [1; 16];
const RECREATE: [u8; 16] = [2; 16];

fn plan(syncer: &Syncer, input: DraftTextInput<'_>, id: [u8; 16]) -> TextIntent {
    let base = syncer.committed_text_base(PATH);
    let TextDraft::Planned(intent) =
        syncer.draft_text(PATH, base, input, &BTreeMap::new(), false, id, &mut RebirthCounter::default()).unwrap()
    else {
        panic!("expected planned text recovery")
    };
    *intent
}

fn saved_delete_then_recreate(content: &str) {
    let mut syncer = Syncer::new("writer");
    syncer.local_text(PATH, ORIGINAL).unwrap();
    let original = syncer.durable(PATH).unwrap();
    let VisibleBase::Present { origin: deleted_origin, .. } = syncer.committed_text_base(PATH) else {
        panic!("original text has no origin")
    };

    let mut journal = RecoveryState::new(TOPIC, DEVICE);
    journal.plan(plan(&syncer, DraftTextInput::SavedDelete, DELETE)).unwrap();
    let p = stage_text(&journal.text_intents()[PATH], Lookup::Missing, [7; 16], syncer.agent()).unwrap();
    let rev = p.id();
    let tomb = p.candidate().clone();
    let DurableKind::Deleted { tomb: deleted, .. } = &tomb.kind else { panic!("expected local tomb") };
    journal.stage(PATH, DELETE, p).unwrap();
    assert_eq!(
        next_text_effect(Some(&journal.text_intents()[PATH]), Lookup::Found(original.clone()), None, None),
        TextEffect::WriteRecord
    );
    // The record write fails, leaving the old record. The user recreates the file before redo.
    let mut journal = RecoveryState::decode(&journal.encode(), &TOPIC, &DEVICE).unwrap();
    let observed = Lookup::Found(content.into());
    let p = stage_text(&journal.text_intents()[PATH], observed.clone(), [8; 16], syncer.agent())
        .expect("confirmed local removal must not be blocked by the newly recreated file");
    assert_eq!(p.id(), rev, "redo must not absorb the new save into the tomb revision");
    assert_eq!(p.candidate(), &tomb);
    assert!(journal.finish(PATH, DELETE, rev, &original).is_err(), "the old record cannot prove the tomb");

    let guard = ();
    let fence = ReadyFence::new(&guard);
    assert_eq!(
        next_text_effect(
            Some(&journal.text_intents()[PATH]),
            Lookup::Found(tomb.clone()),
            None,
            Some((&observed, &fence))
        ),
        TextEffect::Finish,
        "the confirmed deletion must not project over the recreation"
    );
    journal.finish(PATH, DELETE, rev, &tomb).unwrap();
    assert!(journal.text_intents().is_empty());
    syncer.import_committed_text(&tomb).unwrap();
    assert!(syncer.is_tombstoned(PATH));
    assert!(matches!(syncer.current_path_reply(PATH).as_slice(), [SyncMsg::Delete { ids, .. }] if ids == &deleted.ids));

    // After the metadata commit the next checked read becomes a separate local intent.
    let intent = plan(&syncer, DraftTextInput::SavedSnapshot(content), RECREATE);
    journal.plan(intent).unwrap();
    let p = stage_text(&journal.text_intents()[PATH], observed.clone(), [9; 16], syncer.agent()).unwrap();
    let rev = p.id();
    let reborn = p.candidate().clone();
    assert!(matches!(&reborn.kind, DurableKind::TextReborn { superseded, .. } if superseded == &deleted.ids));
    assert!(matches!(p.after(), VisibleBase::Present { origin, .. } if origin != &deleted_origin));
    journal.stage(PATH, RECREATE, p).unwrap();
    let TextEffect::MarkReady(before) = next_text_effect(
        Some(&journal.text_intents()[PATH]),
        Lookup::Found(reborn.clone()),
        None,
        Some((&observed, &fence)),
    ) else {
        panic!("the recreation uses normal file proof")
    };
    journal.ready(PATH, RECREATE, rev, ReadyAck { record: &reborn, native_parent: None, before }).unwrap();
    journal
        .visible(PATH, RECREATE, rev, VisibleAck { record: &reborn, witness: ProjectionWitness::Installed })
        .unwrap();
    journal.finish(PATH, RECREATE, rev, &reborn).unwrap();
    syncer.import_committed_text(&reborn).unwrap();
    assert!(!syncer.is_tombstoned(PATH));
    assert!(matches!(syncer.current_path_write(PATH).change, Some(riftpipe_core::sync::Change::Write { bytes, .. })
        if bytes == content.as_bytes()));
    assert!(
        matches!(syncer.current_path_reply(PATH).as_slice(), [SyncMsg::Restore { ids, .. }, SyncMsg::TextDelta { .. }]
        if ids == &deleted.ids)
    );
}

#[test]
fn confirmed_saved_delete_does_not_project_over_recreated_file() {
    saved_delete_then_recreate("new contents");
}

#[test]
fn confirmed_saved_delete_keeps_identical_recreation_as_a_new_origin() {
    saved_delete_then_recreate(ORIGINAL);
}

#[test]
fn unrelated_live_candidate_still_rejects_file_found_over_missing_checkout() {
    let mut sender = Syncer::new("sender");
    let delta = sender.local_text(PATH, ORIGINAL).unwrap();
    let receiver = Syncer::new("receiver");
    let intent = plan(&receiver, DraftTextInput::Admitted(delta), RECREATE);
    let error = stage_text(&intent, Lookup::Found("user save".into()), [9; 16], receiver.agent()).unwrap_err();
    assert_eq!(error, "saved text has no proven visible base");
}

#[test]
fn admitted_delete_on_missing_checkout_still_needs_file_proof() {
    let mut sender = Syncer::new("sender");
    sender.local_text(PATH, ORIGINAL).unwrap();
    let delete = sender.local_delete(PATH).unwrap();
    let receiver = Syncer::new("receiver");
    let mut journal = RecoveryState::new(TOPIC, DEVICE);
    journal.plan(plan(&receiver, DraftTextInput::Admitted(delete), DELETE)).unwrap();
    let p = stage_text(&journal.text_intents()[PATH], Lookup::Missing, [7; 16], receiver.agent()).unwrap();
    let (rev, tomb) = (p.id(), p.candidate().clone());
    journal.stage(PATH, DELETE, p).unwrap();
    assert_eq!(
        next_text_effect(Some(&journal.text_intents()[PATH]), Lookup::Found(tomb.clone()), None, None),
        TextEffect::CheckBefore
    );
    assert!(journal.finish(PATH, DELETE, rev, &tomb).is_err());
}
