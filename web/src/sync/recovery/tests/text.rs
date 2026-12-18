use futures_channel::oneshot;
use js_sys::{Function, Reflect};
use riftpipe_core::{
    security::{
        crypto::generate_secret,
        identity::{DeviceKey, TrustLog},
    },
    sync::{
        recovery::{Lookup, ProjectionPhase, RevokeIntent, TextIntent},
        Syncer,
    },
};
use wasm_bindgen::JsValue;
use wasm_bindgen_test::wasm_bindgen_test;

use crate::storage::opfs;

use super::{
    assert_waiting_for_recovery_lock, delta, run, CARD, OLD,
    super::{
        abort_next_write,
        idb::{TextActivity, TEXT_ACTIVITY_RING_CAP},
        locks::{error, with_recovery_lock_in},
        stop_after, with_recovery_lock, SessionRebirths, TextBarrier, TextInput, TextOutcome,
    },
};

/// A text check reads the record beside the text (tk_89ce1599), each from OPFS on every check:
/// a record a sibling tab wrote between two checks is the one the second check answers, even
/// when that tab is on a build from before the record token (no token change, so this tab's
/// known records still hold the old record).
#[wasm_bindgen_test]
async fn recovery_web_run_text_reads_the_record_a_sibling_wrote() {
    let topic = generate_secret();
    let device = DeviceKey::generate().id();
    let mut mine = Syncer::new("mine");
    mine.local_text(CARD, OLD).unwrap();
    let old = mine.durable(CARD).unwrap();
    let mut sibling = Syncer::new("sibling");
    sibling.local_text(CARD, "theirs\n").unwrap();
    let theirs = sibling.durable(CARD).unwrap();
    let written = old.clone();
    with_recovery_lock(topic, move |_| async move {
        opfs::write_record_checked(&topic, &written).await?;
        opfs::write_text_path_checked(&topic, CARD, OLD).await
    })
    .await
    .unwrap();

    let reads = opfs::record_reads(&topic);
    let scan = run(topic, device, "mine", TextInput::Scan, false).await;
    assert!(matches!(&scan, TextOutcome::NoChange { record: Some(r), .. } if *r == old));
    assert_eq!(opfs::record_reads(&topic), reads + 1);

    // A sibling tab on an older build writes the record and the text between the two checks.
    let written = theirs.clone();
    with_recovery_lock(topic, move |_| async move {
        opfs::write_record_as_older_build(&topic, &written).await?;
        opfs::write_text_path_checked(&topic, CARD, "theirs\n").await
    })
    .await
    .unwrap();
    let scan = run(topic, device, "mine", TextInput::Scan, false).await;
    assert!(
        matches!(&scan, TextOutcome::NoChange { record: Some(r), .. } if *r == theirs),
        "the sibling's record"
    );
    assert_eq!(opfs::record_reads(&topic), reads + 2);
}

/// A commit reads its record from OPFS once, in the text check that plans it, and carries it
/// through every transition (tk_89ce1599). An intent a sibling tab left after writing its record
/// (it stopped at Ready) resumes in a later hold from the record on disk.
#[wasm_bindgen_test]
async fn recovery_web_commit_carries_its_record_between_transitions() {
    let topic = generate_secret();
    let device = DeviceKey::generate().id();
    let mut mine = Syncer::new("mine");
    mine.local_text(CARD, OLD).unwrap();
    let old = mine.durable(CARD).unwrap();
    with_recovery_lock(topic, move |_| async move {
        opfs::write_record_checked(&topic, &old).await?;
        opfs::write_text_path_checked(&topic, CARD, OLD).await
    })
    .await
    .unwrap();

    for text in ["hello world\nfirst\n", "hello world\nsecond\n"] {
        let reads = opfs::record_reads(&topic);
        let TextOutcome::Committed { record, .. } =
            run(topic, device, "mine", TextInput::Save(text.into()), false).await
        else {
            panic!("the save did not commit");
        };
        assert_eq!(opfs::record_reads(&topic), reads + 1, "one OPFS record read per commit");
        assert_eq!(opfs::read_record_checked(&topic, CARD).await, Lookup::Found(record));
        assert_eq!(opfs::read_text_path_checked(&topic, CARD).await, Lookup::Found(text.into()));
    }

    // A sibling tab commits a save and stops after Ready, its record written.
    let theirs = "hello world\nsibling\n";
    stop_after(topic, CARD, TextBarrier::Ready);
    assert!(matches!(
        run(topic, device, "sibling", TextInput::Save(theirs.into()), false).await,
        TextOutcome::Blocked(_)
    ));
    let Lookup::Found(sibling_record) = opfs::read_record_checked(&topic, CARD).await else {
        panic!("the sibling's record");
    };
    let reads = opfs::record_reads(&topic);
    let resumed = run(topic, device, "mine", TextInput::Retry, false).await;
    assert!(
        matches!(&resumed, TextOutcome::Committed { record, .. } if *record == sibling_record),
        "resumes from the sibling's record"
    );
    assert_eq!(opfs::record_reads(&topic), reads + 1);
    assert_eq!(opfs::read_text_path_checked(&topic, CARD).await, Lookup::Found(theirs.into()));
}

#[wasm_bindgen_test]
async fn recovery_web_two_revisions_reuse_undo() {
    use riftpipe_core::{security::provenance::device_agent, sync::DurableKind, file_types::text::EgWalkerText};
    for fault in [opfs::RecoveryIo::WriteRecord, opfs::RecoveryIo::WriteText] {
        let topic = generate_secret();
        let key = DeviceKey::generate();
        let device = key.id();
        let removed = DeviceKey::generate().id();
        let writer = device_agent(&device, 1);
        let mut r = Syncer::new(&writer);
        let mut c = Syncer::new(device_agent(&removed, 2));
        let mut b = Syncer::new("teammate");
        r.local_text(CARD, OLD).unwrap();
        b.receive(delta(&r));
        c.receive(delta(&r));
        c.local_text(CARD, "world\n").unwrap();
        b.local_text(CARD, "hello world\nteammate\n").unwrap();
        b.receive(delta(&c));
        let old = r.durable(CARD).unwrap();
        let intent =
            RevokeIntent::new(key.revoke(removed, [1; 16]), r.snapshot_revoked(removed));
        with_recovery_lock(topic, move |lock| async move {
            opfs::write_record_checked(&topic, &old).await?;
            opfs::write_text_path_checked(&topic, CARD, OLD).await?;
            lock.update(device, move |s| {
                let id = intent.id;
                s.prepare_revoke(intent, &TrustLog::new()).map_err(error)?;
                s.finish_revoke(id).map_err(error)
            })
            .await
        })
        .await
        .unwrap();
        opfs::inject_recovery_io(topic, CARD, fault);
        let first = run(
            topic,
            device,
            &writer,
            TextInput::Admitted {
                message: delta(&b),
                defer_conflicts: false,
                resync_cache: None,
            },
            true,
        )
        .await;
        assert!(matches!(first, TextOutcome::Blocked(_)));
        let original = with_recovery_lock(topic, move |lock| async move {
            assert_eq!(
                opfs::read_text_path_checked(&topic, CARD).await,
                Lookup::Found(OLD.into())
            );
            let s = lock.load_or_new(device).await?;
            assert!(!s.text_intents()[CARD].undo().is_empty());
            Ok(s.text_intents()[CARD].undo().to_vec())
        })
        .await
        .unwrap();

        if fault == opfs::RecoveryIo::WriteText {
            stop_after(topic, CARD, TextBarrier::ProducerFence);
            assert!(matches!(
                run(
                    topic,
                    device,
                    &writer,
                    TextInput::Save("not saved".into()),
                    false
                )
                .await,
                TextOutcome::Blocked(_)
            ));
            assert_eq!(
                opfs::read_text_path_checked(&topic, CARD).await,
                Lookup::Found(OLD.into())
            );
        }
        let save = run(
            topic,
            device,
            &writer,
            TextInput::Save("hello world\nmy work\n".into()),
            false,
        )
        .await;
        assert!(matches!(
            save,
            TextOutcome::NoChange {
                saved: true,
                pending: true,
                ..
            }
        ));
        stop_after(topic, CARD, TextBarrier::Visible);
        let new_writer = device_agent(&device, 9);
        let frame = Function::new_no_args(
            "const f = document.createElement('iframe'); document.body.append(f); return f;",
        )
        .call0(&JsValue::NULL)
        .unwrap();
        let other = Reflect::get(&frame, &"contentWindow".into()).unwrap();
        let nav = Reflect::get(&other, &"navigator".into()).unwrap();
        let locks = Reflect::get(&nav, &"locks".into()).unwrap();
        let (visible_tx, visible_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let projection = with_recovery_lock(topic, {
            let writer = new_writer.clone();
            move |lock| async move {
                assert!(matches!(
                    lock.resume_text_locked(
                        device,
                        &writer,
                        CARD,
                        TextInput::Retry,
                        false,
                        &SessionRebirths::default()
                    )
                    .await,
                    TextOutcome::Blocked(_)
                ));
                let visible = lock
                    .read_visible_text(device, CARD)
                    .await?
                    .expect("installed checkout");
                assert!(visible.contains("teammate") && visible.contains("my work"));
                visible_tx.send(visible).unwrap();
                release_rx.await.unwrap();
                Ok(())
            }
        });
        let second_save = async {
            let visible = visible_rx.await.unwrap();
            let writer = new_writer.clone();
            let mut save = Box::pin(with_recovery_lock_in(
                locks.clone(),
                topic,
                move |lock| async move {
                    Ok(lock
                        .resume_text_locked(
                            device,
                            &writer,
                            CARD,
                            TextInput::Save(format!("{visible}second save\n")),
                            false,
                            &SessionRebirths::default(),
                        )
                        .await)
                },
            ));
            assert!(
                futures_util::poll!(&mut save).is_pending(),
                "sibling cannot save while the projection owns the lane"
            );
            assert_waiting_for_recovery_lock(&locks, &topic).await;
            release_tx.send(()).unwrap();
            save.await.unwrap()
        };
        let (projection, saved_again) = futures_util::join!(projection, second_save);
        projection.unwrap();
        Function::new_with_args("frame", "frame.remove()")
            .call1(&JsValue::NULL, &frame)
            .unwrap();
        assert!(matches!(
            saved_again,
            TextOutcome::NoChange {
                saved: true,
                pending: true,
                ..
            }
        ));
        let first_commit = run(topic, device, &new_writer, TextInput::Retry, false).await;
        assert!(matches!(
            first_commit,
            TextOutcome::Committed {
                observe_again: true,
                ..
            }
        ));
        let outcome = run(topic, device, &new_writer, TextInput::Scan, false).await;
        let TextOutcome::Committed { record, .. } = outcome else {
            panic!("save after Visible was not committed")
        };
        let DurableKind::Text { ops } = &record.kind else {
            panic!("text record")
        };
        let mut decoded = EgWalkerText::new("proof");
        assert!(decoded.merge(ops));
        assert!(decoded.contains_op_spans(&original));
        let text = decoded.content();
        assert!(
            text.contains("teammate")
                && text.contains("my work")
                && text.contains("second save")
        );
        assert_eq!(text.matches("hello").count(), 1);
    }
}

#[wasm_bindgen_test]
async fn recovery_web_failed_record_write_cleans_its_temp() {
    let topic = generate_secret();
    let path = "card.md";
    let mut syncer = Syncer::new("temp-cleanup");
    syncer.local_text(path, "old");
    let old = syncer.durable(path).unwrap();
    syncer.local_text(path, "new");
    let new = syncer.durable(path).unwrap();
    with_recovery_lock(topic, move |_| async move {
        opfs::write_record_checked(&topic, &old).await?;
        opfs::inject_recovery_io(topic, path, opfs::RecoveryIo::WriteRecord);
        assert!(opfs::write_record_checked(&topic, &new).await.is_err());
        let dir =
            opfs::subdir(&opfs::board_root(&topic).await?, ".riftpipe-sync", false).await?;
        assert_eq!(
            opfs::list(&dir).await.len(),
            1,
            "rejected record install must reclaim its own temp"
        );
        assert_eq!(
            opfs::read_record_checked(&topic, path).await,
            Lookup::Found(old)
        );
        Ok(())
    })
    .await
    .unwrap();
}

#[wasm_bindgen_test]
async fn recovery_web_atomic_record_move() {
    let topic = generate_secret();
    let path = "card.md";
    let mut s = riftpipe_core::sync::Syncer::new("record-move");
    s.local_text(path, "old");
    let old = s.durable(path).unwrap();
    s.local_text(path, "new");
    let new = s.durable(path).unwrap();

    // Assert outside the lock callbacks: a panic there can strand their JS promises.
    let (interrupted, before_move, with_temp) = with_recovery_lock(topic, {
        let (old, new) = (old.clone(), new.clone());
        move |_| async move {
            opfs::write_record_checked(&topic, &old).await?;
            opfs::inject_recovery_io(topic, path, opfs::RecoveryIo::MoveRecord);
            let interrupted = opfs::write_record_checked(&topic, &new).await.is_err();
            let before_move = opfs::read_record_checked(&topic, path).await;
            let dir =
                opfs::subdir(&opfs::board_root(&topic).await?, ".riftpipe-sync", false).await?;
            Ok((interrupted, before_move, opfs::list(&dir).await.len()))
        }
    })
    .await
    .unwrap();
    assert!(interrupted, "injected interruption must fail the move");
    assert_eq!(before_move, Lookup::Found(old.clone()));
    assert_eq!(
        with_temp, 2,
        "interrupted move left only a noncanonical temp"
    );

    let (after_cleanup, overlapping, after_move) = with_recovery_lock(topic, {
        let new = new.clone();
        move |_| async move {
            opfs::clear_recovery_record_temps(&topic).await?;
            let dir =
                opfs::subdir(&opfs::board_root(&topic).await?, ".riftpipe-sync", false).await?;
            let after_cleanup = opfs::list(&dir).await.len();
            let move_finished = std::cell::Cell::new(false);
            let writer = async {
                let result = opfs::write_record_checked(&topic, &new).await;
                move_finished.set(true);
                result
            };
            let reader = async {
                let mut overlapping = Vec::new();
                for _ in 0..12 {
                    if move_finished.get() {
                        break;
                    }
                    overlapping.push(opfs::read_record_checked(&topic, path).await);
                }
                overlapping
            };
            let (result, overlapping) = futures_util::join!(writer, reader);
            result?;
            let after_move = opfs::read_record_checked(&topic, path).await;
            Ok((after_cleanup, overlapping, after_move))
        }
    })
    .await
    .unwrap();
    assert_eq!(after_cleanup, 1, "stale temp cleaned under takeover lock");
    assert!(!overlapping.is_empty(), "no read overlapped the move");
    for read in overlapping {
        match read {
            Lookup::Found(record) if record == old || record == new => {}
            // Chromium can invalidate a File snapshot before arrayBuffer() reads it, or report
            // the entry gone (`NotFoundError`) for a handle it had just found, once the move
            // replaced it (a name that isn't there reads as `Missing`, not this). Only an
            // overlapping read may return these errors; they are not absence. Reads overlap the
            // move more often since a record token bump reuses the tab's connection.
            Lookup::Unreadable(reason)
                if reason.starts_with("NotReadableError: ") || reason.starts_with("NotFoundError: ") =>
            {
                web_sys::console::log_1(
                    &format!("overlapping OPFS record read: {reason}").into(),
                );
            }
            other => panic!("unexpected canonical record during move: {other:?}"),
        }
    }
    assert_eq!(after_move, Lookup::Found(new));
}

#[wasm_bindgen_test]
async fn text_activity_roundtrip_and_unchanged_for_path() {
    let empty = TextActivity::default();
    assert_eq!(TextActivity::decode(&empty.encode()).unwrap(), empty);
    assert!(empty.unchanged_for_path(0, CARD));

    let mut activity = TextActivity::default();
    activity.record_event("other.md").unwrap();
    activity.record_event("another.md").unwrap();
    activity.in_flight.insert("other.md".into());
    let decoded = TextActivity::decode(&activity.encode()).unwrap();
    assert_eq!(decoded, activity);

    assert!(decoded.unchanged_for_path(2, CARD));
    assert!(decoded.unchanged_for_path(0, CARD));
    assert!(!decoded.unchanged_for_path(0, "other.md"));
    assert!(!decoded.unchanged_for_path(1, "another.md"));
    assert!(decoded.unchanged_for_path(1, "other.md"));
    assert!(!decoded.unchanged_for_path(3, CARD), "counter reset fails closed");

    // Ring overflow / gap detection.
    let mut overflow = TextActivity::default();
    for i in 0..=TEXT_ACTIVITY_RING_CAP {
        overflow.record_event(&format!("other-{i}.md")).unwrap();
    }
    assert_eq!(overflow.ring.len(), TEXT_ACTIVITY_RING_CAP);
    assert!(!overflow.unchanged_for_path(0, CARD), "gap > ring cap fails closed");
    assert!(overflow.unchanged_for_path(1, CARD));

    // Corrupt / malformed decode rejections.
    assert!(TextActivity::decode(b"garbage").is_err());
    let bad_magic = postcard::to_allocvec(&("wrong-magic", &activity)).unwrap();
    assert!(TextActivity::decode(&bad_magic).is_err());
    let mut trailing = activity.encode();
    trailing.push(0);
    assert!(TextActivity::decode(&trailing).is_err());
    let over_cap = TextActivity {
        seq: (TEXT_ACTIVITY_RING_CAP + 1) as u64,
        ring: (1..=(TEXT_ACTIVITY_RING_CAP + 1) as u64)
            .map(|s| (s, "a.md".into()))
            .collect(),
        in_flight: Default::default(),
    };
    assert!(TextActivity::decode(&over_cap.encode()).is_err());
    let empty_ring_nonzero_seq = TextActivity {
        seq: 1,
        ring: Vec::new(),
        in_flight: Default::default(),
    };
    assert!(TextActivity::decode(&empty_ring_nonzero_seq.encode()).is_err());
    let zero_ring_seq = TextActivity {
        seq: 1,
        ring: vec![(0, "a.md".into()), (1, "b.md".into())],
        in_flight: Default::default(),
    };
    assert!(TextActivity::decode(&zero_ring_seq.encode()).is_err());
    let non_contiguous = TextActivity {
        seq: 3,
        ring: vec![(1, "a.md".into()), (3, "b.md".into())],
        in_flight: Default::default(),
    };
    assert!(TextActivity::decode(&non_contiguous.encode()).is_err());
    let wrong_tail = TextActivity {
        seq: 2,
        ring: vec![(1, "a.md".into())],
        in_flight: Default::default(),
    };
    assert!(TextActivity::decode(&wrong_tail.encode()).is_err());
    let wrapped_max = TextActivity {
        seq: 1,
        ring: vec![(u64::MAX, "a.md".into()), (0, "b.md".into()), (1, "c.md".into())],
        in_flight: Default::default(),
    };
    assert!(TextActivity::decode(&wrapped_max.encode()).is_err());
    let at_max = TextActivity {
        seq: u64::MAX,
        ring: vec![(u64::MAX, "other.md".into())],
        in_flight: Default::default(),
    };
    assert!(at_max.unchanged_for_path(u64::MAX - 1, CARD));
    assert!(!at_max.unchanged_for_path(u64::MAX - 1, "other.md"));
}

#[wasm_bindgen_test]
async fn text_activity_bumps_atomically_on_plan_and_stage_and_rolls_back_on_abort() {
    use riftpipe_core::security::provenance::device_agent;

    let topic = generate_secret();
    let key = crate::sync::tree_sync::load_or_create_device();
    let device = key.id();
    let removed = DeviceKey::generate().id();
    let writer = device_agent(&device, 1);

    let mut base = Syncer::new(&writer);
    base.local_text(CARD, OLD).unwrap();
    let old_record = base.durable(CARD).unwrap();

    let mut c = Syncer::new(device_agent(&removed, 2));
    c.receive(delta(&base));
    c.local_text(CARD, "cut-removed\n").unwrap();
    let mut b = Syncer::new("teammate");
    b.receive(delta(&base));
    b.local_text(CARD, "hello world\nteammate\n").unwrap();
    b.receive(delta(&c));
    let intent =
        RevokeIntent::new(key.revoke(removed, [7; 16]), base.snapshot_revoked(removed));

    // Seed OPFS and run a trust/cut-only update: must NOT bump TextActivity.
    let initial_activity = with_recovery_lock(topic, {
        let old_record = old_record.clone();
        move |lock| async move {
            opfs::write_record_checked(&topic, &old_record).await?;
            opfs::write_text_path_checked(&topic, CARD, OLD).await?;
            lock.update(device, move |s| {
                s.set_accepted_trust(vec![]).map_err(error)?;
                let id = intent.id;
                s.prepare_revoke(intent, &TrustLog::new()).map_err(error)?;
                s.finish_revoke(id).map_err(error)
            })
            .await?;
            lock.read_text_activity().await
        }
    })
    .await
    .unwrap();
    assert_eq!(initial_activity, TextActivity::default());

    // Aborted write on plan must roll back BOTH RecoveryState and TextActivity.
    abort_next_write(topic);
    let aborted = run(
        topic,
        device,
        &writer,
        TextInput::Save("hello world\naborted\n".into()),
        false,
    )
    .await;
    assert!(matches!(aborted, TextOutcome::Blocked(_)));
    let (after_abort_state, after_abort_activity) = with_recovery_lock(topic, move |lock| async move {
        let state = lock.load_or_new(device).await?;
        let activity = lock.read_text_activity().await?;
        Ok((state, activity))
    })
    .await
    .unwrap();
    assert!(after_abort_state.text_intents().is_empty());
    assert_eq!(after_abort_activity, TextActivity::default());

    // Plan bumps seq to 1.
    stop_after(topic, CARD, TextBarrier::Planned);
    assert!(matches!(
        run(
            topic,
            device,
            &writer,
            TextInput::Save("hello world\nfirst\n".into()),
            true,
        )
        .await,
        TextOutcome::Blocked(_)
    ));
    let after_plan = with_recovery_lock(topic, move |lock| async move {
        lock.read_text_activity().await
    })
    .await
    .unwrap();
    assert_eq!(after_plan.seq, 1);
    assert_eq!(after_plan.ring, vec![(1, CARD.to_owned())]);

    // Stage bumps seq to 2.
    stop_after(topic, CARD, TextBarrier::Staged);
    assert!(matches!(
        run(topic, device, &writer, TextInput::Retry, true).await,
        TextOutcome::Blocked(_)
    ));
    let after_stage = with_recovery_lock(topic, move |lock| async move {
        lock.read_text_activity().await
    })
    .await
    .unwrap();
    assert_eq!(after_stage.seq, 2);
    assert_eq!(
        after_stage.ring,
        vec![(1, CARD.to_owned()), (2, CARD.to_owned())]
    );

    // Ready/Project/Visible do not bump, while Finish + follow-up s.plan(*next) in one tx
    // bumps seq to 3. First complete up to Finish with an admitted uncompensated edit under
    // the active cut so Finish plans the follow-up compensation in the same tx.
    stop_after(topic, CARD, TextBarrier::Finish);
    assert!(matches!(
        run(topic, device, &writer, TextInput::Retry, true).await,
        TextOutcome::Blocked(_)
    ));
    let after_finish_without_cut_plan = with_recovery_lock(topic, move |lock| async move {
        lock.read_text_activity().await
    })
    .await
    .unwrap();
    assert_eq!(after_finish_without_cut_plan.seq, 2);

    // Now admit `b` (which carries revoked device `removed`'s late op) with `lease = false`
    // (non-compensator) stopping at Visible, then resume as lease holder (`lease = true`) at
    // Finish so the Finish tx executes `s.finish(...)` + `s.plan(*next)` in one IDB update.
    stop_after(topic, CARD, TextBarrier::Visible);
    let at_visible = run(
        topic,
        device,
        &writer,
        TextInput::Admitted {
            message: delta(&b),
            defer_conflicts: false,
            resync_cache: None,
        },
        false,
    )
    .await;
    assert!(matches!(at_visible, TextOutcome::Blocked(_)));
    let seq_at_visible = with_recovery_lock(topic, move |lock| async move {
        Ok(lock.read_text_activity().await?.seq)
    })
    .await
    .unwrap();

    stop_after(topic, CARD, TextBarrier::Finish);
    assert!(matches!(
        run(topic, device, &writer, TextInput::Retry, true).await,
        TextOutcome::Blocked(_)
    ));
    let (post_finish_state, post_finish_activity) =
        with_recovery_lock(topic, move |lock| async move {
            Ok((
                lock.load_or_new(device).await?,
                lock.read_text_activity().await?,
            ))
        })
        .await
        .unwrap();
    assert!(
        matches!(
            post_finish_state.text_intents().get(CARD).map(TextIntent::phase),
            Some(ProjectionPhase::Planned { previous: None })
        ),
        "Finish with active cut must have planned follow-up intent in the same tx"
    );
    assert_eq!(post_finish_activity.seq, seq_at_visible + 1);
    assert_eq!(
        post_finish_activity.ring.last(),
        Some(&(post_finish_activity.seq, CARD.to_owned()))
    );
}
