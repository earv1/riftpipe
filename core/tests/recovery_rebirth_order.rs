use std::collections::BTreeMap;

use riftpipe_core::sync::recovery::{
    next_text_effect, stage_text, DraftTextInput, Lookup, ProjectionWitness, ReadyAck, ReadyFence, RebirthCounter,
    RecoveryState, TextDraft, TextEffect, VisibleAck, VisibleBase,
};
use riftpipe_core::sync::{Change, DurableKind, SyncMsg, Syncer};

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

fn save(
    writer: &mut Syncer,
    journal: &mut RecoveryState,
    rebirths: &mut RebirthCounter,
    observed: Option<&str>,
    id: u8,
) {
    let input = observed.map_or(DraftTextInput::SavedDelete, DraftTextInput::SavedSnapshot);
    apply_draft(writer, journal, rebirths, input, observed, id);
}

fn apply_draft(
    writer: &mut Syncer,
    journal: &mut RecoveryState,
    rebirths: &mut RebirthCounter,
    input: DraftTextInput<'_>,
    observed: Option<&str>,
    id: u8,
) {
    let TextDraft::Planned(intent) = writer
        .draft_text(PATH, writer.committed_text_base(PATH), input, &BTreeMap::new(), false, [id; 16], rebirths)
        .expect("ordinary Syncer can plan this mutation")
    else {
        panic!("expected a planned mutation")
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
        TextEffect::Finish => {}
        TextEffect::MarkReady(before) => {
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
    let mut rebirths = RebirthCounter::default();
    writer.local_text(PATH, "original").unwrap();
    save(&mut writer, &mut journal, &mut rebirths, None, 1);
    save(&mut writer, &mut journal, &mut rebirths, Some(FIRST), 250);
    let (mut peer, previous) = peer_that_misses_next_delete(&writer);
    save(&mut writer, &mut journal, &mut rebirths, None, 2);
    if reload {
        let mut fresh = Syncer::new(WRITER);
        fresh.import_committed_text(&writer.durable(PATH).unwrap()).unwrap();
        writer = fresh;
        journal = RecoveryState::decode(&journal.encode(), &TOPIC, &DEVICE).unwrap();
    }
    save(&mut writer, &mut journal, &mut rebirths, Some(SECOND), 3);
    second_rebirth_wins(&mut writer, &mut peer, previous);
}

#[test]
fn rebirth_order_does_not_follow_intent_id_order() {
    recovery_rebirth_order(false);
}

#[test]
fn rebirth_order_survives_detached_syncer_reload_in_same_session() {
    recovery_rebirth_order(true);
}

fn delete_identical_text_under_foreign_origin() -> SyncMsg {
    let mut foreign = Syncer::new("foreign");
    foreign.local_text(PATH, FIRST).unwrap();
    foreign.local_delete(PATH).unwrap()
}

#[test]
fn foreign_delete_does_not_reset_same_session_rebirth_order() {
    let mut plain = Syncer::new(WRITER);
    plain.local_text(PATH, "original").unwrap();
    plain.local_delete(PATH).unwrap();
    plain.local_text(PATH, FIRST).unwrap();
    let (mut peer, previous) = peer_that_misses_next_delete(&plain);
    assert!(matches!(plain.receive(delete_identical_text_under_foreign_origin()).change, Some(Change::Remove { .. })));
    plain.local_text(PATH, SECOND).unwrap();
    second_rebirth_wins(&mut plain, &mut peer, previous);

    let mut writer = Syncer::new(WRITER);
    let mut journal = RecoveryState::new(TOPIC, DEVICE);
    let mut rebirths = RebirthCounter::default();
    writer.local_text(PATH, "original").unwrap();
    save(&mut writer, &mut journal, &mut rebirths, None, 1);
    save(&mut writer, &mut journal, &mut rebirths, Some(FIRST), 250);
    let (mut peer, previous) = peer_that_misses_next_delete(&writer);
    apply_draft(
        &mut writer,
        &mut journal,
        &mut rebirths,
        DraftTextInput::Admitted(delete_identical_text_under_foreign_origin()),
        Some(FIRST),
        2,
    );
    assert!(writer.is_tombstoned(PATH));
    save(&mut writer, &mut journal, &mut rebirths, Some(SECOND), 3);
    second_rebirth_wins(&mut writer, &mut peer, previous);
}

#[test]
fn unbacked_delete_origin_cannot_exhaust_local_rebirth_order() {
    let delete = || SyncMsg::Delete {
        path: PATH.into(),
        ids: vec![17],
        seen: Vec::new(),
        origin: Some((format!("{WRITER}~zffffffffffffffff-{}~1", "00".repeat(16)), 0)),
        vv: Vec::new(),
        version: 0,
    };
    let mut plain = Syncer::new(WRITER);
    plain.receive(delete());
    plain.local_text(PATH, FIRST).unwrap();
    assert_eq!(contents(&plain), FIRST);

    let mut writer = Syncer::new(WRITER);
    let mut journal = RecoveryState::new(TOPIC, DEVICE);
    let mut rebirths = RebirthCounter::default();
    apply_draft(&mut writer, &mut journal, &mut rebirths, DraftTextInput::Admitted(delete()), None, 1);
    assert!(writer.is_tombstoned(PATH));
    save(&mut writer, &mut journal, &mut rebirths, Some(FIRST), 2);
    assert_eq!(contents(&writer), FIRST);
}

#[test]
fn admitted_history_does_not_advance_local_rebirth_counter() {
    let claimed_writer = format!("{WRITER}~zffffffffffffffff-{}~1", "00".repeat(16));
    let mut source = Syncer::new(claimed_writer);
    let forged_text = "history with an unproven author";
    let forged = source.local_text(PATH, forged_text).unwrap();
    let delete = source.local_delete(PATH).unwrap();

    let mut writer = Syncer::new(WRITER);
    let mut journal = RecoveryState::new(TOPIC, DEVICE);
    let mut rebirths = RebirthCounter::default();
    apply_draft(&mut writer, &mut journal, &mut rebirths, DraftTextInput::Admitted(forged), None, 1);
    assert_eq!(contents(&writer), forged_text);
    apply_draft(&mut writer, &mut journal, &mut rebirths, DraftTextInput::Admitted(delete), Some(forged_text), 2);
    let Some(DurableKind::Deleted { ops, .. }) = writer.durable(PATH).map(|r| r.kind) else {
        panic!("expected an active tomb for the admitted history");
    };
    assert!(!ops.is_empty(), "the tomb holds the claimed writer's actual oplog");

    save(&mut writer, &mut journal, &mut rebirths, Some(FIRST), 250);
    let (mut peer, previous) = peer_that_misses_next_delete(&writer);
    let first = writer.committed_text_base(PATH);
    save(&mut writer, &mut journal, &mut rebirths, None, 3);
    save(&mut writer, &mut journal, &mut rebirths, Some(SECOND), 4);
    second_rebirth_wins(&mut writer, &mut peer, previous);
    let latest = writer.committed_text_base(PATH);
    assert!(matches!((first, latest),
        (VisibleBase::Present { origin: first, .. }, VisibleBase::Present { origin: latest, .. }) if first < latest));
}
