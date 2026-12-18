use std::{cell::RefCell, rc::Rc};

use futures_channel::oneshot;
use js_sys::{Function, Reflect, Uint8Array};
use riftpipe_core::{
    security::{
        crypto::generate_secret,
        identity::{DeviceKey, TrustLog},
    },
    sync::{
        recovery::{Lookup, RevokeIntent},
        Syncer,
    },
};
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::{future_to_promise, JsFuture};
use wasm_bindgen_test::wasm_bindgen_test;

use crate::storage::opfs;

use super::{
    assert_direct_writer_fallback, close_iframe, delta, run, seed_clean_card,
    spawn_lock_holder_iframe, CARD, OLD,
    super::{
        app_read_waiting,
        fenced_read::read_fenced_text_in,
        idb::{
            database_opens, put_as_sibling, record_token_key, text_activity_key, TextActivity,
            TEXT_ACTIVITY_RING_CAP,
        },
        in_flight_empty, late_lock_name,
        locks::{error, lock_name, navigator_locks, with_recovery_lock_in},
        older_build_present, older_build_present_in, put_ledger_as_sibling, read_fenced_text,
        read_fenced_text_with_hooks, stop_after, unlocked_read_fallbacks, unlocked_read_hits,
        with_recovery_lock, SessionRebirths, TextBarrier, TextInput, TextOutcome,
    },
};

/// A lock request that fails without ever running the read (it throws, or its promise rejects)
/// must not leave the read counted as waiting: the lane would keep handing the lock back.
#[wasm_bindgen_test]
async fn fenced_read_stops_waiting_when_the_lock_request_fails() {
    for request in [
        "throw new Error('no lock')",
        "return Promise.reject(new Error('no lock'))",
    ] {
        let locks = Function::new_no_args(&format!("return {{ request() {{ {request} }} }};"))
            .call0(&JsValue::NULL)
            .unwrap();
        let topic = generate_secret();
        assert_eq!(read_fenced_text_in(Ok(locks), topic, "card.md".into()).await, None);
        assert!(!app_read_waiting(&topic), "still waiting after `{request}`");
    }
}

#[wasm_bindgen_test]
async fn unlocked_read_falls_back_on_interleaved_plan_project_rollback_clear() {
    let topic = generate_secret();
    let key = crate::sync::tree_sync::load_or_create_device();
    let device = key.id();
    let writer = crate::network::gossip::device_gossip_agent(&key);
    let before_rec = seed_clean_card(topic, device, CARD, "before\n").await;
    let initial_state = with_recovery_lock(topic, move |lock| async move {
        lock.load_or_new(device).await
    })
    .await
    .unwrap();

    let r1_ran = Rc::new(RefCell::new(false));
    let opfs_ran = Rc::new(RefCell::new(false));
    let got = read_fenced_text_with_hooks(
        navigator_locks(),
        topic,
        CARD.into(),
        {
            let r1_ran = r1_ran.clone();
            let writer = writer.clone();
            async move {
                *r1_ran.borrow_mut() = true;
                with_recovery_lock(topic, move |lock| async move {
                    stop_after(topic, CARD, TextBarrier::Project);
                    assert!(matches!(
                        lock.resume_text_locked(
                            device,
                            &writer,
                            CARD,
                            TextInput::Save("projected\n".into()),
                            false,
                            &SessionRebirths::default(),
                        )
                        .await,
                        TextOutcome::Blocked(_)
                    ));
                    Ok(())
                })
                .await
                .unwrap();
                assert_eq!(
                    opfs::read_text_path_checked(&topic, CARD).await,
                    Lookup::Found("projected\n".into())
                );
            }
        },
        {
            let opfs_ran = opfs_ran.clone();
            let before_rec = before_rec.clone();
            let initial_state = initial_state.clone();
            async move {
                *opfs_ran.borrow_mut() = true;
                with_recovery_lock(topic, move |_| async move {
                    opfs::write_record_checked(&topic, &before_rec).await?;
                    opfs::write_text_path_checked(&topic, CARD, "before\n").await?;
                    put_ledger_as_sibling(&topic, &initial_state).await
                })
                .await
                .unwrap();
            }
        },
    )
    .await;

    assert!(*r1_ran.borrow());
    assert!(*opfs_ran.borrow());
    assert_eq!(got, Some("before\n".into()));
    assert_eq!(unlocked_read_fallbacks(&topic), 1);
    assert_eq!(unlocked_read_hits(&topic), 0);
    let after_activity = with_recovery_lock(topic, |lock| async move { lock.read_text_activity().await })
        .await
        .unwrap();
    assert!(!after_activity.unchanged_for_path(0, CARD));
}

#[wasm_bindgen_test]
async fn unlocked_read_falls_back_on_interleaved_ring_with_unchanged_token() {
    let topic = generate_secret();
    let key = crate::sync::tree_sync::load_or_create_device();
    let device = key.id();
    let writer = crate::network::gossip::device_gossip_agent(&key);
    let before_rec = seed_clean_card(topic, device, CARD, "before\n").await;
    let (initial_state, saved_token) = with_recovery_lock(topic, move |lock| async move {
        Ok((lock.load_or_new(device).await?, lock.record_token().await?.unwrap()))
    })
    .await
    .unwrap();

    let r1_ran = Rc::new(RefCell::new(false));
    let opfs_ran = Rc::new(RefCell::new(false));
    let got = read_fenced_text_with_hooks(
        navigator_locks(),
        topic,
        CARD.into(),
        {
            let r1_ran = r1_ran.clone();
            let writer = writer.clone();
            async move {
                *r1_ran.borrow_mut() = true;
                with_recovery_lock(topic, move |lock| async move {
                    stop_after(topic, CARD, TextBarrier::Project);
                    assert!(matches!(
                        lock.resume_text_locked(
                            device,
                            &writer,
                            CARD,
                            TextInput::Save("projected\n".into()),
                            false,
                            &SessionRebirths::default(),
                        )
                        .await,
                        TextOutcome::Blocked(_)
                    ));
                    Ok(())
                })
                .await
                .unwrap();
            }
        },
        {
            let opfs_ran = opfs_ran.clone();
            let before_rec = before_rec.clone();
            let initial_state = initial_state.clone();
            let saved_token = saved_token.clone();
            async move {
                *opfs_ran.borrow_mut() = true;
                with_recovery_lock(topic, move |_| async move {
                    opfs::write_record_checked(&topic, &before_rec).await?;
                    opfs::write_text_path_checked(&topic, CARD, "before\n").await?;
                    put_ledger_as_sibling(&topic, &initial_state).await?;
                    // Restore R1's record token so R3 does not short-circuit on token1 != token2;
                    // only TextActivity::unchanged_for_path can trigger the fallback.
                    put_as_sibling(&record_token_key(&topic), &saved_token.into()).await
                })
                .await
                .unwrap();
            }
        },
    )
    .await;

    assert!(*r1_ran.borrow());
    assert!(*opfs_ran.borrow());
    assert_eq!(got, Some("before\n".into()));
    assert_eq!(unlocked_read_fallbacks(&topic), 1);
    assert_eq!(unlocked_read_hits(&topic), 0);
}

#[wasm_bindgen_test]
async fn unlocked_read_falls_back_on_interleaved_finish_followup_plan() {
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

    with_recovery_lock(topic, move |lock| async move {
        opfs::write_record_checked(&topic, &old_record).await?;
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

    let r1_ran = Rc::new(RefCell::new(false));
    let opfs_ran = Rc::new(RefCell::new(false));
    let got = read_fenced_text_with_hooks(
        navigator_locks(),
        topic,
        CARD.into(),
        {
            let r1_ran = r1_ran.clone();
            let writer = writer.clone();
            let incoming = delta(&b);
            async move {
                *r1_ran.borrow_mut() = true;
                stop_after(topic, CARD, TextBarrier::Visible);
                assert!(matches!(
                    run(
                        topic,
                        device,
                        &writer,
                        TextInput::Admitted {
                            message: incoming,
                            defer_conflicts: false,
                            resync_cache: None,
                        },
                        false,
                    )
                    .await,
                    TextOutcome::Blocked(_)
                ));
                // Execute TextEffect::Finish + s.plan(*next) in one tx.
                stop_after(topic, CARD, TextBarrier::Finish);
                assert!(matches!(
                    run(topic, device, &writer, TextInput::Retry, true).await,
                    TextOutcome::Blocked(_)
                ));
            }
        },
        {
            let opfs_ran = opfs_ran.clone();
            let writer = writer.clone();
            async move {
                *opfs_ran.borrow_mut() = true;
                // Complete the planned compensation so R3 sees a clean ledger again.
                let outcome = run(topic, device, &writer, TextInput::Retry, true).await;
                assert!(matches!(outcome, TextOutcome::Committed { .. }));
            }
        },
    )
    .await;

    assert!(*r1_ran.borrow());
    assert!(*opfs_ran.borrow());
    let settled = with_recovery_lock(topic, move |lock| async move {
        lock.read_visible_text(device, CARD).await
    })
    .await
    .unwrap();
    assert_eq!(got, settled);
    assert!(!got.as_deref().unwrap_or("").contains("cut-removed"));
    assert_eq!(unlocked_read_fallbacks(&topic), 1);
    assert_eq!(unlocked_read_hits(&topic), 0);
}

#[wasm_bindgen_test]
async fn unlocked_read_skips_recovery_lock_when_clean_and_reuses_idb_connection() {
    let topic = generate_secret();
    let device = crate::sync::tree_sync::load_or_create_device().id();
    seed_clean_card(topic, device, CARD, "clean\n").await;

    let frame = Function::new_no_args(
        "const f = document.createElement('iframe'); document.body.append(f); return f;",
    )
    .call0(&JsValue::NULL)
    .unwrap();
    let other = Reflect::get(&frame, &"contentWindow".into()).unwrap();
    let nav = Reflect::get(&other, &"navigator".into()).unwrap();
    let sibling_locks = Reflect::get(&nav, &"locks".into()).unwrap();

    let (held_tx, held_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let hold_done = future_to_promise(async move {
        with_recovery_lock_in(sibling_locks, topic, move |_| async move {
            let _ = held_tx.send(());
            let _ = release_rx.await;
            Ok(())
        })
        .await?;
        Ok(JsValue::UNDEFINED)
    });
    held_rx.await.unwrap();

    let first = read_fenced_text(topic, CARD.into()).await;
    assert_eq!(first, Some("clean\n".into()));
    assert_eq!(unlocked_read_hits(&topic), 1);
    let opens = database_opens();
    for i in 2..=5 {
        assert_eq!(read_fenced_text(topic, CARD.into()).await, Some("clean\n".into()));
        assert_eq!(unlocked_read_hits(&topic), i);
        assert_eq!(database_opens(), opens, "must reuse long-lived IDB connection");
    }
    assert_eq!(unlocked_read_fallbacks(&topic), 0);

    let _ = release_tx.send(());
    JsFuture::from(hold_done).await.unwrap();
    close_iframe(&frame);
}

#[wasm_bindgen_test]
async fn unlocked_read_accepts_unrelated_path_plan_and_falls_back_on_ring_gap() {
    let topic = generate_secret();
    let key = crate::sync::tree_sync::load_or_create_device();
    let device = key.id();
    let writer = crate::network::gossip::device_gossip_agent(&key);
    seed_clean_card(topic, device, CARD, "clean\n").await;

    let r1_ran = Rc::new(RefCell::new(false));
    let got = read_fenced_text_with_hooks(
        navigator_locks(),
        topic,
        CARD.into(),
        {
            let r1_ran = r1_ran.clone();
            let writer = writer.clone();
            async move {
                *r1_ran.borrow_mut() = true;
                stop_after(topic, "other.md", TextBarrier::Staged);
                let blocked = with_recovery_lock(topic, move |lock| async move {
                    Ok(lock
                        .resume_text_locked(
                            device,
                            &writer,
                            "other.md",
                            TextInput::Save("other\n".into()),
                            false,
                            &SessionRebirths::default(),
                        )
                        .await)
                })
                .await
                .unwrap();
                assert!(matches!(blocked, TextOutcome::Blocked(_)));
            }
        },
        std::future::ready(()),
    )
    .await;
    assert!(*r1_ran.borrow());
    assert_eq!(got, Some("clean\n".into()));
    assert_eq!(unlocked_read_hits(&topic), 1);
    assert_eq!(unlocked_read_fallbacks(&topic), 0);

    // Ring overflow (> TEXT_ACTIVITY_RING_CAP events for another path) forces fallback.
    let r1_ran2 = Rc::new(RefCell::new(false));
    let got2 = read_fenced_text_with_hooks(
        navigator_locks(),
        topic,
        CARD.into(),
        {
            let r1_ran2 = r1_ran2.clone();
            async move {
                *r1_ran2.borrow_mut() = true;
                with_recovery_lock(topic, move |lock| async move {
                    lock.mutate_text_activity(|a| {
                        for i in 0..(TEXT_ACTIVITY_RING_CAP + 5) {
                            a.record_event(&format!("other-{i}.md"))?;
                        }
                        Ok(())
                    })
                    .await
                })
                .await
                .unwrap();
            }
        },
        std::future::ready(()),
    )
    .await;
    assert!(*r1_ran2.borrow());
    assert_eq!(got2, Some("clean\n".into()));
    assert_eq!(unlocked_read_hits(&topic), 1);
    assert_eq!(unlocked_read_fallbacks(&topic), 1);
}

#[wasm_bindgen_test]
async fn unlocked_read_falls_back_on_empty_file_not_readable_missing_ledger_corrupt_activity_and_alias() {
    let device = crate::sync::tree_sync::load_or_create_device().id();

    // (a) 0-byte file falls back to lock and returns Some("").
    let t_empty = generate_secret();
    with_recovery_lock(t_empty, move |lock| async move {
        lock.update(device, |_| Ok(())).await?;
        opfs::write_text_path_checked(&t_empty, CARD, "").await
    })
    .await
    .unwrap();
    assert_eq!(read_fenced_text(t_empty, CARD.into()).await, Some(String::new()));
    assert_eq!(unlocked_read_fallbacks(&t_empty), 1);
    assert_eq!(unlocked_read_hits(&t_empty), 0);

    // (b) NotReadableError on OPFS byte read falls back immediately without retries.
    let t_err = generate_secret();
    seed_clean_card(t_err, device, CARD, "clean\n").await;
    opfs::inject_recovery_io(t_err, CARD, opfs::RecoveryIo::ReadText);
    assert_eq!(read_fenced_text(t_err, CARD.into()).await, Some("clean\n".into()));
    assert_eq!(unlocked_read_fallbacks(&t_err), 1);
    assert_eq!(unlocked_read_hits(&t_err), 0);

    // (c) Missing RecoveryState ledger falls back to lock.
    let t_missing = generate_secret();
    opfs::write_path_in(&t_missing, CARD, b"raw\n").await.unwrap();
    assert_eq!(read_fenced_text(t_missing, CARD.into()).await, Some("raw\n".into()));
    assert_eq!(unlocked_read_fallbacks(&t_missing), 1);
    assert_eq!(unlocked_read_hits(&t_missing), 0);

    // (d) Corrupt TextActivity bytes in IDB fall back to lock.
    let t_corrupt = generate_secret();
    seed_clean_card(t_corrupt, device, CARD, "clean\n").await;
    put_as_sibling(&text_activity_key(&t_corrupt), &Uint8Array::from(&b"corrupt"[..]))
        .await
        .unwrap();
    assert_eq!(read_fenced_text(t_corrupt, CARD.into()).await, Some("clean\n".into()));
    assert_eq!(unlocked_read_fallbacks(&t_corrupt), 1);
    assert_eq!(unlocked_read_hits(&t_corrupt), 0);

    // (e) Non-canonical path ("card.md/") falls back to lock.
    let t_alias = generate_secret();
    seed_clean_card(t_alias, device, CARD, "clean\n").await;
    assert_eq!(read_fenced_text(t_alias, "card.md/".into()).await, None);
    assert_eq!(unlocked_read_fallbacks(&t_alias), 1);
    assert_eq!(unlocked_read_hits(&t_alias), 0);

    // (f) locks.query() throwing or rejecting fails closed and forces fallback.
    for bad_query in [
        "throw new Error('query boom')",
        "return Promise.reject(new Error('query rejected'))",
    ] {
        let t_query = generate_secret();
        seed_clean_card(t_query, device, CARD, "clean\n").await;
        let locks = Function::new_no_args(&format!(
            "return {{ request: (...a) => navigator.locks.request(...a), query() {{ {bad_query} }} }};"
        ))
        .call0(&JsValue::NULL)
        .unwrap();
        assert!(older_build_present_in(&locks, &t_query).await);
        assert_eq!(
            read_fenced_text_in(Ok(locks), t_query, CARD.into()).await,
            Some("clean\n".into())
        );
        assert_eq!(unlocked_read_fallbacks(&t_query), 1);
        assert_eq!(unlocked_read_hits(&t_query), 0);
    }
}

#[wasm_bindgen_test]
async fn unlocked_read_heals_stale_in_flight_marker_after_crash() {
    let topic = generate_secret();
    let device = crate::sync::tree_sync::load_or_create_device().id();
    seed_clean_card(topic, device, CARD, "clean\n").await;
    let stale = TextActivity {
        seq: 1,
        ring: vec![(1, CARD.into())],
        in_flight: [CARD.into()].into_iter().collect(),
    };
    put_as_sibling(
        &text_activity_key(&topic),
        &Uint8Array::from(stale.encode().as_slice()),
    )
    .await
    .unwrap();

    assert_eq!(read_fenced_text(topic, CARD.into()).await, Some("clean\n".into()));
    assert_eq!(unlocked_read_fallbacks(&topic), 1);
    assert_eq!(unlocked_read_hits(&topic), 0);

    let healed = with_recovery_lock(topic, |lock| async move { lock.read_text_activity().await })
        .await
        .unwrap();
    assert!(healed.in_flight.is_empty());

    assert_eq!(read_fenced_text(topic, CARD.into()).await, Some("clean\n".into()));
    assert_eq!(unlocked_read_hits(&topic), 1);
}

#[wasm_bindgen_test]
async fn writer_untracked_empty_create_and_remove_forces_lock_fallback() {
    let topic = generate_secret();
    let key = crate::sync::tree_sync::load_or_create_device();
    let device = key.id();
    let writer = crate::network::gossip::device_gossip_agent(&key);
    with_recovery_lock(topic, move |lock| async move { lock.update(device, |_| Ok(())).await })
        .await
        .unwrap();

    let before = with_recovery_lock(topic, |lock| async move { lock.read_text_activity().await })
        .await
        .unwrap();
    assert_direct_writer_fallback(topic, CARD, Some(""), false, {
        let writer = writer.clone();
        move || async move {
            assert!(matches!(
                run(topic, device, &writer, TextInput::Save(String::new()), false).await,
                TextOutcome::NoChange { saved: true, .. }
            ));
        }
    })
    .await;
    let after_create =
        with_recovery_lock(topic, |lock| async move { lock.read_text_activity().await })
            .await
            .unwrap();
    assert_eq!(after_create.seq, before.seq + 2);
    assert_eq!(
        after_create.ring.last(),
        Some(&(after_create.seq, CARD.to_owned()))
    );

    assert_direct_writer_fallback(topic, CARD, None, true, {
        let writer = writer.clone();
        move || async move {
            assert!(matches!(
                run(topic, device, &writer, TextInput::Remove, false).await,
                TextOutcome::NoChange { saved: true, .. }
            ));
        }
    })
    .await;

    // Also execute CreateUntrackedEmpty inside after_opfs so R2 reads None (not 0-byte)
    // and R3 must fall back purely via TextActivity::unchanged_for_path.
    let r1_ran = Rc::new(RefCell::new(false));
    let opfs_ran = Rc::new(RefCell::new(false));
    let before_fallbacks = unlocked_read_fallbacks(&topic);
    let before_hits = unlocked_read_hits(&topic);
    let got = read_fenced_text_with_hooks(
        navigator_locks(),
        topic,
        CARD.into(),
        {
            let r1_ran = r1_ran.clone();
            async move {
                *r1_ran.borrow_mut() = true;
            }
        },
        {
            let opfs_ran = opfs_ran.clone();
            let writer = writer.clone();
            async move {
                *opfs_ran.borrow_mut() = true;
                assert!(matches!(
                    run(topic, device, &writer, TextInput::Save(String::new()), false).await,
                    TextOutcome::NoChange { saved: true, .. }
                ));
            }
        },
    )
    .await;
    assert!(*r1_ran.borrow());
    assert!(*opfs_ran.borrow());
    assert_eq!(got, Some(String::new()));
    assert_eq!(unlocked_read_fallbacks(&topic), before_fallbacks + 1);
    assert_eq!(unlocked_read_hits(&topic), before_hits);
    assert!(in_flight_empty(topic).await);
}

#[wasm_bindgen_test]
async fn writer_install_pair_text_forces_lock_fallback() {
    let topic = generate_secret();
    let device = crate::sync::tree_sync::load_or_create_device().id();
    seed_clean_card(topic, device, CARD, "before\n").await;

    assert_direct_writer_fallback(topic, CARD, Some("pair\n"), true, move || async move {
        with_recovery_lock(topic, move |lock| async move {
            let before = opfs::read_text_path_checked(&topic, CARD).await;
            let change = riftpipe_core::sync::Change::Write {
                path: CARD.into(),
                bytes: b"pair\n".to_vec(),
            };
            opfs::install_pair_text(&lock, topic, &change, &before).await
        })
        .await
        .unwrap();
    })
    .await;
}

#[wasm_bindgen_test]
async fn writer_restore_quarantined_text_forces_lock_fallback() {
    let topic = generate_secret();
    let device = crate::sync::tree_sync::load_or_create_device().id();
    let q_path = "qwriter/card.md";
    opfs::set_active_board(topic);
    with_recovery_lock(topic, move |lock| async move { lock.update(device, |_| Ok(())).await })
        .await
        .unwrap();
    let root = opfs::opfs_root().await.unwrap();
    let q = opfs::subdir(&root, opfs::LEGACY_QUARANTINE_DIR, true).await.unwrap();
    let dir = opfs::subdir(&q, "qwriter", true).await.unwrap();
    opfs::write_text(&dir, "card.md", "quarantined\n").await.unwrap();

    assert_direct_writer_fallback(topic, q_path, Some("quarantined\n"), true, move || async move {
        assert_eq!(
            opfs::restore_quarantined(&topic, q_path).await.unwrap(),
            Some("quarantined\n".into())
        );
    })
    .await;
}

#[wasm_bindgen_test]
async fn writer_adopt_legacy_root_text_forces_lock_fallback() {
    let topic = generate_secret();
    let device = crate::sync::tree_sync::load_or_create_device().id();
    let legacy_path = "lwriter/card.md";
    with_recovery_lock(topic, move |lock| async move { lock.update(device, |_| Ok(())).await })
        .await
        .unwrap();
    let root = opfs::opfs_root().await.unwrap();
    let dir = opfs::subdir(&root, "lwriter", true).await.unwrap();
    opfs::write_text(&dir, "card.md", "adopted\n").await.unwrap();

    assert_direct_writer_fallback(topic, legacy_path, Some("adopted\n"), true, move || async move {
        assert!(opfs::adopt_legacy_root(&topic).await);
    })
    .await;
}

#[wasm_bindgen_test]
async fn writer_drain_writes_text_forces_lock_fallback() {
    let topic = generate_secret();
    let device = crate::sync::tree_sync::load_or_create_device().id();
    seed_clean_card(topic, device, CARD, "v1\n").await;

    let mut s_v2 = Syncer::new("drain-v2");
    s_v2.local_text(CARD, "v2\n").unwrap();
    let v2_rec = s_v2.durable(CARD).unwrap();

    let mut s_del = Syncer::new("drain-del");
    s_del.local_text(CARD, "v2\n").unwrap();
    s_del.local_delete(CARD).expect("a delete");
    let del_rec = s_del.durable(CARD).unwrap();

    assert_direct_writer_fallback(topic, CARD, Some("v2\n"), true, move || async move {
        opfs::queue_merged_file(topic, CARD.into(), b"v2\n".to_vec(), || {});
        opfs::queue_record(topic, &v2_rec);
        opfs::writes_settled(topic, Some(CARD)).await;
    })
    .await;

    assert_direct_writer_fallback(topic, CARD, None, true, move || async move {
        opfs::queue_removed_file(topic, CARD.into(), || {});
        opfs::queue_record(topic, &del_rec);
        opfs::writes_settled(topic, Some(CARD)).await;
    })
    .await;
}

#[wasm_bindgen_test]
async fn older_build_tab_forces_lock_for_app_reads_and_resumes_when_closed() {
    let topic = generate_secret();
    let device = crate::sync::tree_sync::load_or_create_device().id();
    seed_clean_card(topic, device, CARD, "clean\n").await;

    // (a) An iframe holding only riftpipe-late-<hex> triggers older_build_present == true.
    let late_frame = spawn_lock_holder_iframe(&late_lock_name(&topic), "exclusive").await;
    assert!(older_build_present(&topic).await);
    assert_eq!(read_fenced_text(topic, CARD.into()).await, Some("clean\n".into()));
    assert_eq!(unlocked_read_fallbacks(&topic), 1);
    assert_eq!(unlocked_read_hits(&topic), 0);

    close_iframe(&late_frame);
    for _ in 0..50 {
        if !older_build_present(&topic).await {
            break;
        }
        gloo_timers::future::TimeoutFuture::new(10).await;
    }
    assert!(!older_build_present(&topic).await);
    assert_eq!(read_fenced_text(topic, CARD.into()).await, Some("clean\n".into()));
    assert_eq!(unlocked_read_hits(&topic), 1);

    // (b) An iframe holding only riftpipe-recovery-v2-<hex> (without riftpipe-v2-<hex>)
    // also counts as an older build and forces the read onto the recovery lock.
    let rec_frame = spawn_lock_holder_iframe(&lock_name(&topic), "exclusive").await;
    assert!(older_build_present(&topic).await);
    let read_fut = future_to_promise(async move {
        Ok(read_fenced_text(topic, CARD.into())
            .await
            .map_or(JsValue::NULL, |s| JsValue::from_str(&s)))
    });
    for _ in 0..50 {
        if app_read_waiting(&topic) {
            break;
        }
        gloo_timers::future::TimeoutFuture::new(10).await;
    }
    assert!(app_read_waiting(&topic), "read must fall back to waiting on recovery lock");
    close_iframe(&rec_frame);
    let val = JsFuture::from(read_fut).await.unwrap();
    assert_eq!(val.as_string().as_deref(), Some("clean\n"));
    assert_eq!(unlocked_read_fallbacks(&topic), 2);
    for _ in 0..50 {
        if !older_build_present(&topic).await {
            break;
        }
        gloo_timers::future::TimeoutFuture::new(10).await;
    }
    assert!(!older_build_present(&topic).await);

    // (c) An older-build iframe appearing inside after_opfs (between R2 and R3)
    // forces fallback on the second older_build_present_in check.
    let appeared = Rc::new(RefCell::new(None));
    let r1_ran = Rc::new(RefCell::new(false));
    let opfs_ran = Rc::new(RefCell::new(false));
    let got = read_fenced_text_with_hooks(
        navigator_locks(),
        topic,
        CARD.into(),
        {
            let r1_ran = r1_ran.clone();
            async move {
                *r1_ran.borrow_mut() = true;
            }
        },
        {
            let opfs_ran = opfs_ran.clone();
            let appeared = appeared.clone();
            async move {
                *opfs_ran.borrow_mut() = true;
                let f = spawn_lock_holder_iframe(&late_lock_name(&topic), "exclusive").await;
                *appeared.borrow_mut() = Some(f);
            }
        },
    )
    .await;
    assert!(*r1_ran.borrow());
    assert!(*opfs_ran.borrow());
    assert_eq!(got, Some("clean\n".into()));
    assert_eq!(unlocked_read_fallbacks(&topic), 3);
    if let Some(f) = appeared.borrow_mut().take() {
        close_iframe(&f);
    }
    for _ in 0..50 {
        if !older_build_present(&topic).await {
            break;
        }
        gloo_timers::future::TimeoutFuture::new(10).await;
    }
    assert!(!older_build_present(&topic).await);
    assert_eq!(read_fenced_text(topic, CARD.into()).await, Some("clean\n".into()));
    assert_eq!(unlocked_read_hits(&topic), 2);
}
