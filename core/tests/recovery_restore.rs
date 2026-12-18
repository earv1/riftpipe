use riftpipe_core::sync::{DurableKind, SyncMsg, Syncer};
use riftpipe_core::EgWalkerText;

const PATH: &str = "card.md";

type Origin = Option<(String, usize)>;

fn text(syncer: &Syncer) -> Option<(Origin, String)> {
    let ops = match syncer.durable(PATH)?.kind {
        DurableKind::Text { ops } | DurableKind::TextReborn { ops, .. } if !ops.is_empty() => ops,
        _ => return None,
    };
    let mut doc = EgWalkerText::new("reader");
    assert!(doc.merge(&ops));
    Some((doc.origin(), doc.content()))
}

fn copy_msg(msg: &SyncMsg) -> SyncMsg {
    postcard::from_bytes(&postcard::to_allocvec(msg).unwrap()).unwrap()
}

fn full(syncer: &Syncer) -> SyncMsg {
    syncer.full_state().into_iter().find(|msg| matches!(msg, SyncMsg::TextDelta { .. })).unwrap()
}

fn restore(syncer: &Syncer) -> SyncMsg {
    let DurableKind::TextReborn { superseded, .. } = syncer.durable(PATH).unwrap().kind else {
        panic!("expected revived history");
    };
    SyncMsg::Restore { path: PATH.into(), ids: superseded }
}

fn deleted() -> (Syncer, Syncer, Syncer) {
    let mut rx = Syncer::new("origin");
    rx.local_text(PATH, "x").unwrap();
    let mut a = Syncer::new("z-restorer");
    let mut b = Syncer::new("relay");
    a.receive(full(&rx));
    b.receive(full(&rx));
    rx.local_delete(PATH).unwrap();
    (rx, a, b)
}

fn old_echo(peer: &mut Syncer) -> SyncMsg {
    peer.local_text(PATH, "x!").unwrap();
    peer.local_text(PATH, "x").unwrap();
    full(peer)
}

fn rebirth(rx: &Syncer, a: &mut Syncer) -> (SyncMsg, SyncMsg) {
    for msg in rx.full_state() {
        a.receive(msg);
    }
    assert!(a.is_tombstoned(PATH));
    a.local_text(PATH, "x").unwrap();
    (restore(a), full(a))
}

fn same_origin_revival(a: &mut Syncer) -> (SyncMsg, SyncMsg) {
    // Peer A honestly revived the origin before editing back to the deleted bytes.
    let (mut other, _, _) = deleted();
    a.local_text(PATH, "x!").unwrap();
    other.receive(full(a));
    assert!(!other.is_tombstoned(PATH));
    other.local_text(PATH, "x").unwrap();
    (restore(&other), full(&other))
}

#[test]
fn syncer_restore_reordering_reference() {
    let (mut rx, mut a, mut b) = deleted();
    let echo = old_echo(&mut b);
    let (restore, reborn) = rebirth(&rx, &mut a);
    rx.receive(restore);
    assert!(!rx.is_tombstoned(PATH) && text(&rx).is_none());
    rx.receive(echo);
    assert_eq!(text(&rx), text(&b), "ordinary Restore can expose an old-origin echo");
    rx.receive(reborn);
    assert_eq!(text(&rx), text(&a));

    let (mut rx, mut a, _) = deleted();
    let (restore, reborn) = same_origin_revival(&mut a);
    rx.receive(copy_msg(&reborn));
    assert!(rx.is_tombstoned(PATH));
    rx.receive(restore);
    rx.receive(reborn);
    assert!(
        !rx.is_tombstoned(PATH) && text(&rx).is_none(),
        "before Restore, main's reassertion can make the later same-origin state causally old"
    );
}

#[cfg(test)]
mod journal {
    use super::*;
    use riftpipe_core::sync::recovery::{
        next_text_effect, stage_text, DraftTextInput, Lookup, ProjectionWitness, ReadyAck, ReadyFence, RebirthCounter,
        RecoveryState, TextDraft, TextEffect, VisibleAck, VisibleBase,
    };
    use std::collections::BTreeMap;

    struct Receiver {
        syncer: Syncer,
        id: u8,
    }

    impl Receiver {
        fn new(syncer: Syncer) -> Self {
            Self { syncer, id: 0 }
        }

        fn receive(&mut self, msg: SyncMsg) {
            self.id += 1;
            let base = self.syncer.committed_text_base(PATH);
            let input = DraftTextInput::Admitted(msg);
            match self
                .syncer
                .draft_text(PATH, base, input, &BTreeMap::new(), false, [self.id; 16], &mut RebirthCounter::default())
                .unwrap()
            {
                TextDraft::Planned(intent) => {
                    let mut journal = RecoveryState::new([4; 32], [5; 32]);
                    let id = intent.id();
                    let observed = text(&self.syncer).map_or(Lookup::Missing, |(_, bytes)| Lookup::Found(bytes));
                    journal.plan(*intent).unwrap();
                    let p =
                        stage_text(&journal.text_intents()[PATH], observed.clone(), [self.id; 16], self.syncer.agent())
                            .unwrap();
                    journal.stage(PATH, id, p).unwrap();
                    // Restart at Staged. Redo does not rely on one transport or message batch.
                    let mut journal = RecoveryState::decode(&journal.encode(), &[4; 32], &[5; 32]).unwrap();
                    let intent = &journal.text_intents()[PATH];
                    let p = intent.phase().projection().unwrap();
                    let revision = p.id();
                    let record = p.candidate().clone();
                    if matches!(&record.kind, DurableKind::TextReborn { ops, .. } if ops.is_empty()) {
                        assert_eq!(p.before(), &VisibleBase::Missing);
                        assert_eq!(p.after(), &VisibleBase::Missing);
                        assert_eq!(intent.checkout(p.after(), &record).unwrap(), None);
                    }
                    if next_text_effect(Some(intent), Lookup::Found(record.clone()), None, None) != TextEffect::Finish {
                        let guard = ();
                        let fence = ReadyFence::new(&guard);
                        let TextEffect::MarkReady(before) = next_text_effect(
                            Some(intent),
                            Lookup::Found(record.clone()),
                            None,
                            Some((&observed, &fence)),
                        ) else {
                            panic!("expected the checked before checkout");
                        };
                        journal
                            .ready(PATH, id, revision, ReadyAck { record: &record, native_parent: None, before })
                            .unwrap();
                        journal
                            .visible(
                                PATH,
                                id,
                                revision,
                                VisibleAck { record: &record, witness: ProjectionWitness::Installed },
                            )
                            .unwrap();
                    }
                    journal.finish(PATH, id, revision, &record).unwrap();
                    let mut reopened = Syncer::new(self.syncer.agent());
                    reopened.import_committed_text(&record).unwrap();
                    assert_eq!(reopened.durable(PATH).as_ref(), Some(&record));
                    self.syncer = reopened;
                }
                TextDraft::Unchanged { .. } => {}
                _ => panic!("unexpected input outcome"),
            }
        }
    }

    fn plan_restore(syncer: &Syncer, restore: SyncMsg) -> RecoveryState {
        let TextDraft::Planned(intent) = syncer
            .draft_text(
                PATH,
                VisibleBase::Missing,
                DraftTextInput::Admitted(restore),
                &BTreeMap::new(),
                false,
                [6; 16],
                &mut RebirthCounter::default(),
            )
            .unwrap()
        else {
            panic!("expected a standalone Restore plan");
        };
        let mut journal = RecoveryState::new([4; 32], [5; 32]);
        journal.plan(*intent).unwrap();
        journal
    }

    fn finish_restore_racing_checkout(initial_file: Option<&str>, final_file: Option<&str>) {
        let (mut plain, mut a, _) = deleted();
        let (restore, _) = rebirth(&plain, &mut a);
        let (mut journaled, _, _) = deleted();
        let mut journal = plan_restore(&journaled, copy_msg(&restore));
        let lookup = |file: Option<&str>| file.map_or(Lookup::Missing, |s| Lookup::Found(s.into()));
        let to_stage = |observed| {
            stage_text(&journal.text_intents()[PATH], observed, [7; 16], journaled.agent())
                .expect("standalone Restore stages without importing or rejecting the user's file")
        };
        let p = to_stage(lookup(initial_file));
        let (id, revision, record) = ([6; 16], p.id(), p.candidate().clone());
        journal.stage(PATH, id, p).unwrap();
        let mut journal = RecoveryState::decode(&journal.encode(), &[4; 32], &[5; 32]).unwrap();
        let intent = &journal.text_intents()[PATH];
        let (tomb, _, _) = deleted();
        assert_eq!(
            next_text_effect(Some(intent), Lookup::Found(tomb.durable(PATH).unwrap()), None, None),
            TextEffect::WriteRecord
        );
        assert!(journal.finish(PATH, id, revision, &tomb.durable(PATH).unwrap()).is_err());

        let ordinary = plain.receive(restore);
        assert!(ordinary.change.is_none() && ordinary.replies.is_empty());
        assert!(!plain.is_tombstoned(PATH));
        let guard = ();
        let fence = ReadyFence::new(&guard);
        let observed = lookup(final_file);
        let effect = next_text_effect(
            Some(&journal.text_intents()[PATH]),
            Lookup::Found(record.clone()),
            None,
            Some((&observed, &fence)),
        );
        assert_eq!(effect, TextEffect::Finish, "Restore must finish without touching the latest checkout");
        journal.finish(PATH, id, revision, &record).unwrap();
        assert!(journal.text_intents().is_empty(), "Restore no longer blocks this path");
        journaled.import_committed_text(&record).unwrap();
        assert!(!journaled.is_tombstoned(PATH));
        let applied = journaled.current_path_write(PATH);
        assert!(
            applied.change.is_none() && applied.replies.is_empty(),
            "Restore neither writes nor deletes the user's file"
        );
        assert!(journaled.current_path_reply(PATH).is_empty());

        // The latest observation now chooses the ordinary local edit, not part of Restore.
        if let Some(saved) = final_file {
            plain.local_text(PATH, saved).unwrap();
            let TextDraft::Planned(saved_intent) = journaled
                .draft_text(
                    PATH,
                    VisibleBase::Missing,
                    DraftTextInput::SavedSnapshot(saved),
                    &BTreeMap::new(),
                    false,
                    [8; 16],
                    &mut RebirthCounter::default(),
                )
                .unwrap()
            else {
                panic!("the later save should plan as a normal edit");
            };
            journaled.import_committed_text(saved_intent.initial()).unwrap();
            assert_eq!(text(&journaled), text(&plain));
        } else {
            assert!(plain.local_delete(PATH).is_none());
            assert!(matches!(journaled.draft_text(PATH, VisibleBase::Missing, DraftTextInput::SavedDelete,
                &BTreeMap::new(), false, [8; 16], &mut RebirthCounter::default()).unwrap(), TextDraft::Unchanged { replies } if replies.is_empty()));
        }
    }

    #[test]
    fn restore_finishes_when_a_user_creates_the_file_after_staging() {
        finish_restore_racing_checkout(None, Some("my new content"));
    }

    #[test]
    fn restore_finishes_when_a_user_deletes_the_file_while_pending() {
        finish_restore_racing_checkout(Some("transient local file"), None);
    }

    #[test]
    fn replayed_delete_leaves_checked_empty_file_after_restore() {
        let (mut plain, mut a, _) = deleted();
        let old_delete = plain.full_state().into_iter().find(|m| matches!(m, SyncMsg::Delete { .. })).unwrap();
        let (restore, _) = rebirth(&plain, &mut a);
        plain.receive(copy_msg(&restore));
        assert!(plain.local_text(PATH, "").is_none());
        let ordinary = plain.receive(copy_msg(&old_delete));
        assert!(ordinary.change.is_none() && ordinary.save.is_none() && !plain.is_tombstoned(PATH));
        let (syncer, _, _) = deleted();
        let mut journaled = Receiver::new(syncer);
        journaled.receive(restore);
        let record = journaled.syncer.durable(PATH).unwrap();
        let draft = |base, msg| {
            journaled
                .syncer
                .draft_text(
                    PATH,
                    base,
                    DraftTextInput::Admitted(msg),
                    &BTreeMap::new(),
                    false,
                    [11; 16],
                    &mut RebirthCounter::default(),
                )
                .unwrap()
        };
        let TextDraft::Unchanged { replies } = draft(VisibleBase::EmptyUntracked, copy_msg(&old_delete)) else {
            panic!("replayed Delete must not reserve or remove the checked empty file");
        };
        assert!(matches!(replies.as_slice(), [SyncMsg::Restore { .. }]), "only metadata is sent, no text ops");
        assert_eq!(journaled.syncer.durable(PATH).as_ref(), Some(&record));
        assert!(
            matches!(draft(VisibleBase::Missing, copy_msg(&old_delete)), TextDraft::Planned(_)),
            "without a file the ordinary Syncer keeps the Delete"
        );
        let SyncMsg::Delete { path, mut ids, seen, origin, vv, version } = old_delete else { unreachable!() };
        ids.push(ids[0].wrapping_add(1));
        assert!(
            matches!(
                draft(VisibleBase::EmptyUntracked, SyncMsg::Delete { path, ids, seen, origin, vv, version }),
                TextDraft::Planned(_)
            ),
            "a Delete with a new ID is not an old replay"
        );
    }
    #[test]
    fn committed_restore_allows_file_only_empty_create() {
        let (mut plain, mut a, _) = deleted();
        let (restore, _) = rebirth(&plain, &mut a);
        let (journaled, _, _) = deleted();
        let mut journaled = Receiver::new(journaled);
        journaled.receive(copy_msg(&restore));
        assert!(plain.receive(restore).change.is_none());
        assert!(plain.local_text(PATH, "").is_none() && !plain.is_tombstoned(PATH));
        let record = journaled.syncer.durable(PATH).unwrap();
        let draft = journaled.syncer.draft_text(
            PATH,
            VisibleBase::Missing,
            DraftTextInput::LocalSnapshot(""),
            &BTreeMap::new(),
            false,
            [8; 16],
            &mut RebirthCounter::default(),
        );
        assert!(matches!(draft, Ok(TextDraft::CreateUntrackedEmpty)), "zero-byte create after Restore is file-only");
        assert_eq!(journaled.syncer.durable(PATH), Some(record));
        assert!(journaled.syncer.current_path_reply(PATH).is_empty());
    }

    #[test]
    fn committed_restore_accepts_checked_empty_file_and_retains_history() {
        let (rx, mut a, _) = deleted();
        let (restore, _) = rebirth(&rx, &mut a);
        let mut rx = Receiver::new(rx);
        rx.receive(restore);
        let record = rx.syncer.durable(PATH).unwrap();
        for input in [DraftTextInput::StartupScan, DraftTextInput::SavedSnapshot("")] {
            let draft = rx.syncer.draft_text(
                PATH,
                VisibleBase::EmptyUntracked,
                input,
                &BTreeMap::new(),
                false,
                [8; 16],
                &mut RebirthCounter::default(),
            );
            assert!(
                matches!(draft, Ok(TextDraft::Unchanged { replies }) if replies.is_empty()),
                "a checked zero-byte file neither blocks nor produces ops after Restore"
            );
        }
        assert!(matches!(
            rx.syncer.draft_text(
                PATH,
                VisibleBase::EmptyUntracked,
                DraftTextInput::LocalDelete,
                &BTreeMap::new(),
                false,
                [8; 16],
                &mut RebirthCounter::default(),
            ),
            Ok(TextDraft::RemoveUntrackedEmpty)
        ));
        assert_eq!(rx.syncer.durable(PATH).as_ref(), Some(&record));
        assert!(rx.syncer.current_path_reply(PATH).is_empty());
        let TextDraft::Planned(intent) = rx
            .syncer
            .draft_text(
                PATH,
                VisibleBase::EmptyUntracked,
                DraftTextInput::LocalSnapshot("first insert"),
                &BTreeMap::new(),
                false,
                [8; 16],
                &mut RebirthCounter::default(),
            )
            .unwrap()
        else {
            panic!("typing into a checked empty file after Restore should plan an insert");
        };
        let p = stage_text(&intent, Lookup::Found(String::new()), [9; 16], rx.syncer.agent()).unwrap();
        assert!(matches!((&record.kind, &p.candidate().kind),
            (DurableKind::TextReborn { superseded, past, .. }, DurableKind::TextReborn { ops, superseded: kept, past: kept_past })
                if !ops.is_empty() && superseded == kept && past == kept_past));
        assert_eq!(intent.checkout(p.after(), p.candidate()).unwrap().as_deref(), Some("first insert"));
    }
    #[test]
    fn restore_stands_alone_before_same_signer_echo() {
        let (rx, mut a, _) = deleted();
        let echo = old_echo(&mut a);
        let (restore, reborn) = rebirth(&rx, &mut a);
        let mut rx = Receiver::new(rx);
        rx.receive(restore);
        assert!(
            !rx.syncer.is_tombstoned(PATH) && text(&rx.syncer).is_none(),
            "Restore alone clears the tomb without creating a file"
        );
        assert!(
            rx.syncer.current_path_reply(PATH).is_empty(),
            "a standalone Restore supplies neither text nor a live tomb"
        );
        let mut startup = Syncer::new("startup");
        let record = rx.syncer.durable(PATH).unwrap();
        assert!(matches!(startup.restore(record.clone(), None, 0), riftpipe_core::sync::Restored::Clean));
        assert_eq!(startup.durable(PATH).as_ref(), Some(&record));
        rx.receive(echo);
        assert_eq!(text(&rx.syncer).unwrap().0.unwrap().0, "origin");
        rx.receive(reborn);
        assert_eq!(text(&rx.syncer), text(&a));
    }

    #[test]
    fn restore_relayed_rebirth_needs_no_attribution() {
        let (rx, mut a, _) = deleted();
        let (restore, reborn) = rebirth(&rx, &mut a);
        let mut rx = Receiver::new(rx);
        rx.receive(restore);
        rx.receive(reborn);
        assert_eq!(text(&rx.syncer), text(&a), "unsigned relayed Restore/full revives the equal-byte rebirth");
    }

    #[test]
    fn restore_same_origin_revival_accepts_relay_first_after_restore() {
        let (rx, mut a, _) = deleted();
        let (restore, reborn) = same_origin_revival(&mut a);
        let expected = {
            let (mut plain, _, _) = deleted();
            plain.receive(copy_msg(&restore));
            plain.receive(copy_msg(&reborn));
            text(&plain).expect("main's ordinary Syncer accepted the full state after Restore")
        };
        let mut rx = Receiver::new(rx);
        rx.receive(copy_msg(&restore));
        rx.receive(copy_msg(&reborn));
        rx.receive(restore);
        rx.receive(reborn);
        assert_eq!(
            text(&rx.syncer),
            Some(expected),
            "the relay-first state is live after Restore, not a reassertion that advances a tomb"
        );
    }

    #[test]
    fn restore_after_reassertion_keeps_ordinary_causal_coverage() {
        let (rx, mut a, _) = deleted();
        let (restore, reborn) = same_origin_revival(&mut a);
        let mut rx = Receiver::new(rx);
        rx.receive(copy_msg(&reborn));
        assert!(rx.syncer.is_tombstoned(PATH));
        rx.receive(restore);
        rx.receive(reborn);
        assert!(!rx.syncer.is_tombstoned(PATH) && text(&rx.syncer).is_none());
    }

    #[test]
    fn restore_interleaved_sender_matches_ordinary_syncer() {
        let (rx, mut a, mut b) = deleted();
        let (restore, reborn) = rebirth(&rx, &mut a);
        let echo = old_echo(&mut b);
        let mut rx = Receiver::new(rx);
        rx.receive(restore);
        rx.receive(echo);
        assert_eq!(
            text(&rx.syncer),
            text(&b),
            "after a standalone Restore, even an interleaved old echo is live on main"
        );
        rx.receive(reborn);
        assert_eq!(text(&rx.syncer), text(&a));
    }
}
