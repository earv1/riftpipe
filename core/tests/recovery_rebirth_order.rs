use std::collections::BTreeMap;

use riftpipe_core::recovery::{
    next_text_effect, stage_text, DraftTextInput, Lookup, ProjectionWitness, ReadyAck, ReadyFence, RecoveryState,
    TextDraft, TextEffect, VisibleAck,
};
use riftpipe_core::sync::{Change, SyncMsg, Syncer};

const PATH: &str = "card.md";
const WRITER: &str = "writer";
const FIRST: &str = "first recreation";
const SECOND: &str = "second recreation";
const TOPIC: [u8; 32] = [4; 32];
const DEVICE: [u8; 32] = [5; 32];

fn contents(syncer: &Syncer) -> String {
    let Some(Change::Write { bytes, .. }) = syncer.current_path_write(PATH).change else { panic!("missing text") };
    String::from_utf8(bytes).unwrap()
}

fn peer_that_misses_next_delete(writer: &Syncer) -> (Syncer, SyncMsg) {
    let mut peer = Syncer::new("peer");
    for msg in writer.current_path_reply(PATH) {
        peer.receive(msg);
    }
    assert_eq!(contents(&peer), FIRST);
    peer.local_text(PATH, "previous incarnation with an unseen edit").unwrap();
    let previous = peer.full_state().into_iter().find(|m| matches!(m, SyncMsg::TextDelta { .. })).unwrap();
    (peer, previous)
}

fn second_rebirth_wins(writer: &mut Syncer, peer: &mut Syncer, previous: SyncMsg) {
    let mut replies = writer.current_path_reply(PATH).into_iter();
    let restore = replies.next().unwrap();
    assert!(matches!(restore, SyncMsg::Restore { .. }));
    assert_eq!(peer.receive(restore).save, None, "the still-live peer ignores Restore");
    let full = replies.next().unwrap();
    assert!(matches!(full, SyncMsg::TextDelta { .. }));
    assert!(replies.next().is_none());
    peer.receive(full);
    assert_eq!(contents(peer), SECOND, "the peer that missed the Delete must adopt the later rebirth");
    writer.receive(previous);
    assert_eq!(contents(writer), SECOND, "the unseen edit of the earlier origin must not replace the recreation");
}

fn ordinary_rebirth_reference() {
    let mut writer = Syncer::new(WRITER);
    writer.local_text(PATH, "original").unwrap();
    writer.local_delete(PATH).unwrap();
    writer.local_text(PATH, FIRST).unwrap();
    let (mut peer, previous) = peer_that_misses_next_delete(&writer);
    writer.local_delete(PATH).unwrap();
    writer.local_text(PATH, SECOND).unwrap();
    second_rebirth_wins(&mut writer, &mut peer, previous);
}

fn save(writer: &mut Syncer, journal: &mut RecoveryState, observed: Option<&str>, id: u8) {
    let input = observed.map_or(DraftTextInput::SavedDelete, DraftTextInput::SavedSnapshot);
    let TextDraft::Planned(intent) =
        writer.draft_text(PATH, writer.committed_text_base(PATH), input, &BTreeMap::new(), false, [id; 16]).unwrap()
    else {
        panic!("expected a saved mutation")
    };
    journal.plan(*intent).unwrap();
    let checkout = observed.map_or(Lookup::Missing, |s| Lookup::Found(s.into()));
    let p = stage_text(&journal.text_intents()[PATH], checkout.clone(), [id; 16], writer.agent()).unwrap();
    let record = p.candidate().clone();
    let rev = p.id();
    let id = [id; 16];
    journal.stage(PATH, id, p).unwrap();
    let operation = ();
    let fence = ReadyFence::new(&operation);
    match next_text_effect(
        Some(&journal.text_intents()[PATH]),
        Lookup::Found(record.clone()),
        None,
        Some((&checkout, &fence)),
    ) {
        TextEffect::Finish if observed.is_none() => {}
        TextEffect::MarkReady(before) if observed.is_some() => {
            journal.ready(PATH, id, rev, ReadyAck { record: &record, native_parent: None, before }).unwrap();
            journal
                .visible(PATH, id, rev, VisibleAck { record: &record, witness: ProjectionWitness::Installed })
                .unwrap();
        }
        other => panic!("unexpected effect for saved mutation: {other:?}"),
    }
    journal.finish(PATH, id, rev, &record).unwrap();
    writer.import_committed_text(&record).unwrap();
}

fn recovery_rebirth_order(reload: bool) {
    ordinary_rebirth_reference();
    let mut writer = Syncer::new(WRITER);
    let mut journal = RecoveryState::new(TOPIC, DEVICE);
    writer.local_text(PATH, "original").unwrap();
    save(&mut writer, &mut journal, None, 1);
    save(&mut writer, &mut journal, Some(FIRST), 250);
    let (mut peer, previous) = peer_that_misses_next_delete(&writer);
    save(&mut writer, &mut journal, None, 2);
    if reload {
        let mut fresh = Syncer::new(WRITER);
        fresh.import_committed_text(&writer.durable(PATH).unwrap()).unwrap();
        writer = fresh;
        journal = RecoveryState::decode(&journal.encode(), &TOPIC, &DEVICE).unwrap();
    }
    save(&mut writer, &mut journal, Some(SECOND), 3);
    second_rebirth_wins(&mut writer, &mut peer, previous);
}

#[test]
fn rebirth_order_does_not_follow_intent_id_order() {
    recovery_rebirth_order(false);
}

#[test]
fn rebirth_order_uses_committed_tomb_after_reload() {
    recovery_rebirth_order(true);
}
