use crate::sync::recovery::{DraftTextInput, TextDraft};
use crate::sync::*;
use crate::security::identity::{DeviceId, DeviceKey, TrustLog};
use crate::security::provenance::device_agent;
use crate::sync::recovery::{
    Lookup, ProjectionWitness, ReadyAck, ReadyFence, RebirthCounter, RecoveryState, RevokeIntent, TextEffect,
    VisibleAck,
};

const P: &str = "card.md";
const OLD: &str = "hello world\n";

fn dev(n: u8) -> DeviceId {
    DeviceKey::from_seed(&[n; 32]).id()
}
fn peer(n: u8, session: u64) -> Syncer {
    Syncer::new(device_agent(&dev(n), session))
}
fn text(s: &Syncer) -> String {
    s.docs[P].content()
}
fn full(s: &Syncer) -> SyncMsg {
    s.current_path_reply(P).into_iter().find(|m| matches!(m, SyncMsg::TextDelta { .. })).unwrap()
}
fn board() -> (Syncer, Syncer, Syncer) {
    let (mut r, mut b, mut c) = (peer(1, 1), peer(2, 2), peer(3, 3));
    r.local_text(P, OLD).unwrap();
    b.receive(full(&r));
    c.receive(full(&r));
    (r, b, c)
}
fn revoke(r: &Syncer) -> RecoveryState {
    let admin = DeviceKey::from_seed(&[1; 32]);
    let mut state = RecoveryState::new([1; 32], admin.id());
    let intent = RevokeIntent::new(admin.revoke(dev(3), [1; 16]), r.snapshot_revoked(dev(3)));
    let id = intent.id;
    state.prepare_revoke(intent, &TrustLog::new()).unwrap();
    state.finish_revoke(id).unwrap();
    state
}

/// Commit one draft as a driver would, releasing text only after the exact record and
/// projection are confirmed. Report whether it generated any compensating ops.
fn commit(
    r: &mut Syncer,
    state: &mut RecoveryState,
    input: DraftTextInput<'_>,
    can_plan_undo: bool,
    n: u8,
) -> bool {
    let id = [n; 16];
    let observed = Lookup::Found(text(r));
    let draft = r
        .draft_text(
            P,
            r.committed_text_base(P),
            input,
            state.cuts(),
            can_plan_undo,
            id,
            &mut RebirthCounter::default(),
        )
        .unwrap();
    let TextDraft::Planned(i) = draft else { return false };
    let compensated = !i.undo().is_empty();
    let old = r.durable(P).unwrap();
    state.plan(*i).unwrap();
    let p = recovery::stage_text(&state.text_intents()[P], observed.clone(), id, r.agent()).unwrap();
    state.stage(P, id, p.clone()).unwrap();
    assert_eq!(
        recovery::next_text_effect(state.text_intents().get(P), Lookup::Found(old), None, None),
        TextEffect::WriteRecord
    );
    let record = p.candidate();
    let fence = ReadyFence::new(&());
    let TextEffect::MarkReady(before) = recovery::next_text_effect(
        state.text_intents().get(P),
        Lookup::Found(record.clone()),
        None,
        Some((&observed, &fence)),
    ) else {
        panic!("expected Ready")
    };
    state.ready(P, id, p.id(), ReadyAck { record, native_parent: None, before }).unwrap();
    state.visible(P, id, p.id(), VisibleAck { record, witness: ProjectionWitness::Installed }).unwrap();
    state.finish(P, id, p.id(), record).unwrap();
    r.import_committed_text(record).unwrap();
    compensated
}

#[test]
fn snapshot_revoked_captures_held_live_and_tomb_ops() {
    let (mut r, _, mut c) = board();
    r.receive(c.local_text(P, "hello there world\n").unwrap());
    let cut = r.snapshot_revoked(dev(3));
    assert_eq!(cut.paths[P].ends[c.agent()], c.docs[P].next_seq(c.agent()));
    assert_eq!(cut.paths[P].ends.len(), 1);
    r.local_delete(P).unwrap();
    assert_eq!(r.snapshot_revoked(dev(3)), cut);
}

#[test]
fn an_adopted_doc_is_not_covered_by_the_replaced_docs_snapshot() {
    let (mut r, mut b, mut c) = (peer(1, 1), peer(2, 2), peer(3, 3));
    c.local_text(P, "c\n").unwrap();
    r.receive(full(&c));
    let mut state = revoke(&r);
    let cut = &state.cuts()[&dev(3)].cut.paths[P];
    assert_eq!(cut.ends[c.agent()], 2);
    let old_origin = cut.origin.clone();
    b.local_text(P, "b\n").unwrap();
    c.set_defer_conflicts(true);
    c.receive(full(&b));
    assert_eq!(text(&c), "b\n");
    c.local_text(P, "b\nevil\n").unwrap();
    b.receive(full(&c));
    assert_eq!(text(&b), "b\nevil\n");
    r.set_defer_conflicts(true);
    assert!(commit(&mut r, &mut state, DraftTextInput::Admitted(full(&b)), true, 1));
    assert_eq!(text(&r), "b\n");
    assert_ne!(state.cuts()[&dev(3)].cut.paths[P].origin, old_origin);
}

fn first_wave() -> (Syncer, Syncer, Syncer, RecoveryState) {
    let (mut r, mut b, mut c) = board();
    let mut d = peer(4, 4);
    d.receive(full(&r));
    b.receive(c.local_text(P, "hello evil world\n").unwrap());
    d.receive(full(&b));
    assert_eq!(text(&d), "hello evil world\n");
    let mut state = revoke(&r);
    assert!(commit(&mut r, &mut state, DraftTextInput::Admitted(full(&b)), true, 1));
    assert_eq!(state.cuts()[&dev(3)].cut.paths[P].ends[c.agent()], c.docs[P].next_seq(c.agent()));
    b.receive(full(&r));
    d.receive(full(&r));
    for s in [&r, &b, &d] {
        assert_eq!(text(s), OLD);
    }
    (r, b, c, state)
}

#[test]
fn late_insert_relayed_by_a_member_is_compensated_everywhere() {
    first_wave();
}

#[test]
fn late_delete_is_restored_exactly_once() {
    let (mut r, mut b, mut c) = board();
    let mut state = revoke(&r);
    b.receive(c.local_text(P, "world\n").unwrap());
    assert!(commit(&mut r, &mut state, DraftTextInput::Admitted(full(&b)), true, 1));
    let record = r.durable(P);
    assert!(!commit(&mut r, &mut state, DraftTextInput::Admitted(full(&b)), true, 2));
    assert_eq!(r.durable(P), record);
    assert_eq!(text(&r), OLD);
    b.receive(full(&r));
    assert_eq!(text(&b), OLD);
}

#[test]
fn ops_the_revoker_held_are_kept() {
    let (mut r, mut b, mut c) = board();
    c.local_text(P, "hello kept world\n").unwrap();
    r.receive(full(&c));
    b.receive(full(&c));
    let mut state = revoke(&r);
    assert!(!commit(&mut r, &mut state, DraftTextInput::Admitted(full(&b)), true, 1));
    assert_eq!(text(&r), "hello kept world\n");
}

#[test]
fn a_second_wave_of_late_ops_is_compensated_too() {
    let (mut r, mut b, mut c, mut state) = first_wave();
    b.receive(c.local_text(P, "hello evil world again\n").unwrap());
    assert!(commit(&mut r, &mut state, DraftTextInput::Admitted(full(&b)), true, 2));
    b.receive(full(&r));
    assert_eq!(text(&r), OLD);
    assert_eq!(text(&b), OLD);
    assert_eq!(state.cuts()[&dev(3)].cut.paths[P].ends[c.agent()], c.docs[P].next_seq(c.agent()));
}

#[test]
fn the_revoker_offline_compensates_when_it_next_syncs() {
    let (mut r, mut b, mut c) = board();
    let mut d = peer(4, 4);
    d.receive(full(&r));
    b.receive(c.local_text(P, "hello evil world\n").unwrap());
    d.receive(full(&b));
    let mut state = revoke(&r);
    let replies = b.receive(r.hello()).replies;
    let late = replies.into_iter().find(|m| matches!(m, SyncMsg::TextDelta { .. })).unwrap();
    assert!(commit(&mut r, &mut state, DraftTextInput::Admitted(late), true, 1));
    b.receive(full(&r));
    d.receive(full(&r));
    assert_eq!(text(&b), OLD);
    assert_eq!(text(&d), OLD);
}

#[test]
fn a_non_compensator_commits_the_late_ops_without_advancing_the_cut() {
    let (mut r, mut b, mut c) = board();
    let mut state = revoke(&r);
    b.receive(c.local_text(P, "world\n").unwrap());
    assert!(!commit(&mut r, &mut state, DraftTextInput::Admitted(full(&b)), false, 1));
    assert_eq!(text(&r), "world\n");
    assert!(state.cuts()[&dev(3)].cut.paths.is_empty());
    // A holder can scan the already committed record, without a relay resend.
    assert!(commit(&mut r, &mut state, DraftTextInput::StartupScan, true, 2));
    assert_eq!(text(&r), OLD);
}

#[test]
fn a_regranted_devices_new_writes_are_untouched() {
    let (mut r, mut b, mut c) = board();
    let mut state = revoke(&r);
    let id = state.cuts()[&dev(3)].revoke_id;
    assert!(state.drop_cut(&dev(3), id));
    b.receive(c.local_text(P, "hello new world\n").unwrap());
    assert!(!commit(&mut r, &mut state, DraftTextInput::Admitted(full(&b)), true, 1));
    assert_eq!(text(&r), "hello new world\n");
}

#[test]
fn legacy_agents_are_never_compensated() {
    let (mut r, mut b, _) = board();
    let mut c = Syncer::new("n00000000000000cc");
    c.receive(full(&r));
    b.receive(c.local_text(P, "hello evil world\n").unwrap());
    let mut state = revoke(&r);
    assert!(!commit(&mut r, &mut state, DraftTextInput::Admitted(full(&b)), true, 1));
    assert_eq!(text(&r), "hello evil world\n");
    assert!(state.cuts()[&dev(3)].cut.paths.is_empty());
}

#[test]
fn an_overlapping_honest_delete_can_be_restored_with_the_late_delete() {
    let (mut r, mut b, mut c) = board();
    let mut state = revoke(&r);
    let late = c.local_text(P, "world\n").unwrap();
    let concurrent = b.local_text(P, "world\n").unwrap();
    // The late op deletes those characters first in the revoker's history.
    assert!(!commit(&mut r, &mut state, DraftTextInput::Admitted(late), false, 1));
    assert!(commit(&mut r, &mut state, DraftTextInput::Admitted(concurrent), true, 2));
    assert_eq!(text(&r), OLD);
}
