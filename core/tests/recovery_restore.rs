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
    use riftpipe_core::recovery::{
        next_text_effect, stage_text, DraftTextInput, Lookup, ProjectionWitness, ReadyAck, ReadyFence, RecoveryState,
        TextDraft, TextEffect, VisibleAck, VisibleBase,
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
            match self.syncer.draft_text(PATH, base, input, &BTreeMap::new(), false, [self.id; 16]).unwrap() {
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
                    let guard = ();
                    let fence = ReadyFence::new(&guard);
                    let TextEffect::MarkReady(before) =
                        next_text_effect(Some(intent), Lookup::Found(record.clone()), None, Some((&observed, &fence)))
                    else {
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
