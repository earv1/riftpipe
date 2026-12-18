use super::{contains_card, delta, fixture, Tab, CARD, OLD};
use crate::network::gossip::session::device_gossip_agent;
use crate::network::gossip::store::{hex32, LateLockGrant, TrustAction, LATE_LOCK_REQUESTED};
use crate::network::gossip::text_recovery::{
    fail_next_retry, DirectHello, LaneRequest, Publish, RetryReason,
};
use crate::storage::opfs::{self, inject_recovery_io, RecoveryIo};
use crate::sync::recovery::{
    self, stop_after, with_recovery_lock, SessionRebirths, TextBarrier, TextInput, TextOutcome,
};
use futures_util::StreamExt;
use riftpipe_core::{
    security::crypto::generate_secret,
    security::identity::DeviceKey,
    sync::outqueue::Scope,
    sync::recovery::Lookup,
    sync::{Change, DurableKind, MeshMsg, SyncMsg, Syncer},
};
use wasm_bindgen_test::wasm_bindgen_test;

#[wasm_bindgen_test]
async fn recovery_web_rebirth_order_survives_detached_drafts_in_one_tab() {
    let topic = generate_secret();
    let key = DeviceKey::generate();
    let writer = device_gossip_agent(&key);
    let tab = Tab::new(topic, key, Syncer::new(writer.as_str()));
    let mut missed_both = Syncer::new("missed both deletes");
    let mut missed_second = Syncer::new("missed the second delete");
    let contents = |peer: &Syncer| {
        let Some(Change::Write { bytes, .. }) = peer.current_path_write(CARD).change else {
            panic!("peer has no card");
        };
        String::from_utf8(bytes).unwrap()
    };
    let save = |text: &str| {
        tab.lane
            .clone()
            .produce(CARD.into(), TextInput::Save(text.to_owned()))
    };
    assert!(save("original").await.unwrap());
    for message in tab.drain() {
        missed_both.receive(message);
    }
    assert_eq!(contents(&missed_both), "original");

    for (generation, text) in [(1, "first recreation"), (2, "second recreation")] {
        assert!(tab
            .lane
            .clone()
            .produce(CARD.into(), TextInput::Remove)
            .await
            .unwrap());
        assert!(tab
            .drain()
            .iter()
            .any(|m| matches!(m, SyncMsg::Delete { path, .. } if path == CARD)));
        assert!(save(text).await.unwrap());
        let published = tab.drain();
        let root_prefix = format!("{writer}~z{generation:016x}-");
        assert!(
            published.iter().any(|m| matches!(m, SyncMsg::TextDelta {
            path, origin: Some((author, _)), ..
        } if path == CARD && author.starts_with(&root_prefix))),
            "the session generation must precede the random intent suffix"
        );
        for message in published {
            if generation == 2 {
                let wire = postcard::to_allocvec(&message).unwrap();
                missed_both.receive(postcard::from_bytes(&wire).unwrap());
            }
            missed_second.receive(message);
        }
        assert_eq!(contents(&missed_second), text);
    }
    assert_eq!(contents(&missed_both), "second recreation");
    assert_eq!(
        opfs::read_text_path_checked(&topic, CARD).await,
        Lookup::Found("second recreation".into())
    );
}

#[wasm_bindgen_test]
async fn recovery_web_restore_keeps_empty_checkout_and_history() {
    let topic = generate_secret();
    let key = DeviceKey::generate();
    let device = key.id();
    let mut receiver = Syncer::new(device_gossip_agent(&key));
    receiver.local_text(CARD, OLD).unwrap();
    let mut peer = Syncer::new("peer");
    peer.receive(delta(&receiver));
    peer.receive(receiver.local_delete(CARD).unwrap());
    peer.local_text(CARD, "recreated\n").unwrap();
    let restore = peer
        .current_path_reply(CARD)
        .into_iter()
        .find(|m| matches!(m, SyncMsg::Restore { .. }))
        .unwrap();
    let tomb = receiver.durable(CARD).unwrap();
    with_recovery_lock(topic, move |lock| async move {
        assert!(lock.read_visible_text(device, CARD).await?.is_none());
        opfs::write_record_checked(&topic, &tomb).await
    })
    .await
    .unwrap();
    let tab = Tab::new(topic, key, receiver);
    stop_after(topic, CARD, TextBarrier::Record);
    tab.event(Some(restore), Publish::None).await;
    assert!(tab.lane.sy.borrow().is_tombstoned(CARD));
    with_recovery_lock(topic, move |lock| async move {
        assert!(lock
            .load_or_new(device)
            .await?
            .text_intents()
            .contains_key(CARD));
        opfs::write_text_path_checked(&topic, CARD, "").await
    })
    .await
    .unwrap();
    tab.lane.clone().retry(RetryReason::IdleSweep).await;
    assert!(!tab.lane.sy.borrow().is_tombstoned(CARD));
    assert!(
        tab.changes.borrow().is_empty(),
        "Restore did not install or remove a file"
    );
    let metadata = tab.lane.sy.borrow().durable(CARD).unwrap();
    assert!(
        matches!(&metadata.kind, DurableKind::TextReborn { ops, superseded, .. }
        if ops.is_empty() && !superseded.is_empty())
    );
    assert_eq!(
        opfs::read_text_path_checked(&topic, CARD).await,
        Lookup::Found(String::new())
    );

    assert!(tab
        .lane
        .clone()
        .produce(CARD.into(), TextInput::Remove)
        .await
        .unwrap());
    assert_eq!(
        opfs::read_text_path_checked(&topic, CARD).await,
        Lookup::Missing
    );
    assert!(tab
        .lane
        .clone()
        .produce(CARD.into(), TextInput::Save(String::new()))
        .await
        .unwrap());
    assert_eq!(
        opfs::read_text_path_checked(&topic, CARD).await,
        Lookup::Found(String::new())
    );
    assert_eq!(
        opfs::read_record_checked(&topic, CARD).await,
        Lookup::Found(metadata)
    );
    assert!(tab
        .drain()
        .into_iter()
        .all(|m| !matches!(m, SyncMsg::TextDelta { .. } | SyncMsg::Delete { .. })));
}

/// A batch lands its messages in order under one lock hold, and a direct Hello in it still
/// yields its comparison.
#[wasm_bindgen_test]
async fn recovery_web_batch_lands_messages_in_order() {
    let topic = generate_secret();
    let key = DeviceKey::generate();
    let writer = device_gossip_agent(&key);
    let tab = Tab::new(topic, key, Syncer::new(writer.as_str()));
    let mut teammate = Syncer::new("teammate");
    teammate.local_text(CARD, "one\n").unwrap();
    let first = delta(&teammate);
    teammate.local_text(CARD, "one\ntwo\n").unwrap();
    let second = delta(&teammate);
    let request = |message: SyncMsg| LaneRequest {
        action: TrustAction::Refresh,
        incoming: Some(MeshMsg::Sync(message)),
        direct: Some([19; 32]),
        publish: Publish::None,
    };
    let mut requests = vec![request(first), request(second), request(teammate.hello())];
    let mut results = Vec::new();
    while !requests.is_empty() {
        let (processed, rest) = tab.lane.clone().process_batch(requests).await;
        assert!(!processed.is_empty(), "a hold processes at least one request");
        results.extend(processed);
        requests = rest;
    }
    assert_eq!(results.len(), 3);
    assert!(results[..2].iter().all(|r| matches!(r, Ok(hellos) if hellos.is_empty())));
    assert!(matches!(
        results[2].as_deref(),
        Ok([DirectHello::Writer { comparison: Some(_), inventory_blocked: false, .. }])
    ));
    assert_eq!(
        opfs::read_text_path_checked(&topic, CARD).await,
        Lookup::Found("one\ntwo\n".to_owned())
    );
}

/// An older build writes records without setting the record token, then wakes its siblings.
/// Until the wake, a known record still answers (the deploy window); after it, OPFS does.
#[wasm_bindgen_test]
async fn recovery_web_wake_forgets_records_an_older_build_wrote() {
    let topic = generate_secret();
    let key = DeviceKey::generate();
    let mut cache = Syncer::new(device_gossip_agent(&key));
    cache.local_text(CARD, "mine\n").unwrap();
    let mine = cache.durable(CARD).unwrap();
    let mut sibling = Syncer::new("sibling");
    sibling.local_text(CARD, "theirs\n").unwrap();
    let theirs = sibling.durable(CARD).unwrap();
    with_recovery_lock(topic, move |_| async move {
        opfs::write_record_checked(&topic, &mine).await?;
        opfs::write_text_path_checked(&topic, CARD, "mine\n").await
    })
    .await
    .unwrap();
    let tab = Tab::new(topic, key, cache);
    tab.event(None, Publish::Hello(Scope::Swarm)).await;
    assert!(tab.drain().iter().any(contains_card), "the canonical record publishes");
    with_recovery_lock(topic, move |_| async move {
        opfs::write_record_as_older_build(&topic, &theirs).await
    })
    .await
    .unwrap();
    tab.event(None, Publish::Hello(Scope::Swarm)).await;
    assert!(tab.drain().iter().any(contains_card), "no token change and no wake yet: the known record answers");
    let (send, wake) = futures_channel::oneshot::channel();
    let mut send = Some(send);
    let _listener = recovery::WakeListener::in_sibling_tab(topic, move || {
        if let Some(send) = send.take() {
            let _ = send.send(());
        }
    })
    .unwrap();
    recovery::wake_siblings(topic);
    wake.await.unwrap();
    tab.event(None, Publish::Hello(Scope::Swarm)).await;
    assert!(
        !tab.drain().iter().any(contains_card),
        "after the wake the check reads OPFS and holds the superseded record back"
    );
}

/// A tab's own text write must not wake its own recovery (tk_397eaa8f): `wake_siblings` is for the
/// other tabs, and a self-wake runs a full retry after every commit. `spawn_recovery` sends on
/// `released` after every wake, and with nothing pending it runs no retry before the idle sweep.
#[wasm_bindgen_test]
async fn recovery_web_own_write_does_not_wake_own_recovery() {
    let topic = generate_secret();
    let key = DeviceKey::generate();
    let writer = device_gossip_agent(&key);
    let tab = Tab::new(topic, key, Syncer::new(writer.as_str()));
    let (wake_tx, wake_rx) = futures_channel::mpsc::channel(1);
    let _listener = recovery::WakeListener::new(topic, {
        let mut wake = wake_tx.clone();
        move || {
            let _ = wake.try_send(RetryReason::SiblingWake);
        }
    })
    .unwrap();
    let (released_tx, mut released_rx) = futures_channel::mpsc::unbounded();
    crate::network::gossip::loop_driver::spawn_recovery(tab.lane.clone(), wake_rx, released_tx);
    assert!(tab
        .lane
        .clone()
        .produce(CARD.into(), TextInput::Save("mine\n".into()))
        .await
        .unwrap());
    let woke = futures_util::future::select(
        released_rx.next(),
        gloo_timers::future::TimeoutFuture::new(2_000),
    )
    .await;
    assert!(
        matches!(woke, futures_util::future::Either::Right(_)),
        "the tab's own write woke its own recovery and ran a retry"
    );
}

/// A sibling tab's commit still reaches this tab (tk_397eaa8f): its wake runs a full retry here, which reads the
/// sibling's record from OPFS and takes it in. `a` stands in for the other tab, so `b`'s wake (this page's tab id)
/// is a sibling's to it.
#[wasm_bindgen_test]
async fn recovery_web_sibling_write_wakes_a_full_retry() {
    let topic = generate_secret();
    let seed = generate_secret();
    let a = Tab::new(topic, DeviceKey::from_seed(&seed), Syncer::new("tab-a"));
    let (wake_tx, wake_rx) = futures_channel::mpsc::channel(1);
    let _listener = recovery::WakeListener::in_sibling_tab(topic, {
        let mut wake = wake_tx.clone();
        move || {
            let _ = wake.try_send(RetryReason::SiblingWake);
        }
    })
    .unwrap();
    let (released_tx, mut released_rx) = futures_channel::mpsc::unbounded();
    crate::network::gossip::loop_driver::spawn_recovery(a.lane.clone(), wake_rx, released_tx);
    let b = Tab::new(topic, DeviceKey::from_seed(&seed), Syncer::new("tab-b"));
    assert!(b
        .lane
        .clone()
        .produce(CARD.into(), TextInput::Save("theirs\n".into()))
        .await
        .unwrap());
    let woke = futures_util::future::select(
        released_rx.next(),
        gloo_timers::future::TimeoutFuture::new(5_000),
    )
    .await;
    assert!(
        matches!(woke, futures_util::future::Either::Left(_)),
        "the sibling's write must wake this tab's recovery"
    );
    assert!(b.lane.sy.borrow().durable(CARD).is_some());
    assert_eq!(
        a.lane.sy.borrow().durable(CARD),
        b.lane.sy.borrow().durable(CARD),
        "the woken retry takes in the sibling's committed record"
    );
    assert!(a.drain().iter().any(contains_card), "and publishes it");
}

/// An intent a crashed tab left in the journal still resumes on a pending tick: it skips clean paths, never the
/// journal's intents.
#[wasm_bindgen_test]
async fn recovery_web_pending_retry_resumes_an_intent_a_crashed_tab_left() {
    let (topic, seed, cache, incoming) = fixture(false, true).await;
    let crashed = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
    stop_after(topic, CARD, TextBarrier::Ready);
    crashed.event(Some(incoming), Publish::None).await;
    drop(crashed);
    let id = DeviceKey::from_seed(&seed).id();
    let intent = move || async move {
        with_recovery_lock(topic, move |lock| async move {
            Ok(lock.load_or_new(id).await?.text_intents().contains_key(CARD))
        })
        .await
        .unwrap()
    };
    assert!(intent().await, "the crash leaves the intent in the journal");
    let mut tab = Tab::new(topic, DeviceKey::from_seed(&seed), Syncer::new("restarted"));
    tab.hold_lease().await;
    tab.lane.clone().retry(RetryReason::Pending).await;
    assert!(!intent().await, "the pending tick resumed and finished the intent");
    with_recovery_lock(topic, move |lock| async move {
        assert!(lock
            .read_visible_text(id, CARD)
            .await?
            .is_some_and(|text| !text.is_empty()));
        Ok(())
    })
    .await
    .unwrap();
}

/// With nothing blocked, a pending tick checks no clean path; a sweep does, and so picks up a checkout edited
/// outside `produce`.
#[wasm_bindgen_test]
async fn recovery_web_pending_retry_skips_clean_paths_until_a_sweep() {
    let topic = generate_secret();
    let key = DeviceKey::generate();
    let writer = device_gossip_agent(&key);
    let tab = Tab::new(topic, key, Syncer::new(writer.as_str()));
    assert!(tab
        .lane
        .clone()
        .produce(CARD.into(), TextInput::Save("mine\n".into()))
        .await
        .unwrap());
    tab.drain();
    with_recovery_lock(topic, move |_| async move {
        opfs::write_text_path_checked(&topic, CARD, "mine\nedited outside\n").await
    })
    .await
    .unwrap();
    tab.lane.clone().retry(RetryReason::Pending).await;
    assert!(
        !tab.drain().iter().any(contains_card),
        "nothing blocked: the pending tick leaves clean paths alone"
    );
    tab.lane.clone().retry(RetryReason::IdleSweep).await;
    assert!(
        tab.drain().iter().any(contains_card),
        "the idle sweep checks the checkout and publishes the edit"
    );
}

/// A sweep that fails is not lost to the pending ticks, which skip clean paths: it stays pending, and the next
/// tick runs it again (tk_397eaa8f review).
#[wasm_bindgen_test]
async fn recovery_web_failed_sweep_runs_again_on_the_next_tick() {
    let topic = generate_secret();
    let key = DeviceKey::generate();
    let writer = device_gossip_agent(&key);
    let tab = Tab::new(topic, key, Syncer::new(writer.as_str()));
    assert!(tab
        .lane
        .clone()
        .produce(CARD.into(), TextInput::Save("mine\n".into()))
        .await
        .unwrap());
    tab.drain();
    with_recovery_lock(topic, move |_| async move {
        opfs::write_text_path_checked(&topic, CARD, "mine\nedited outside\n").await
    })
    .await
    .unwrap();
    fail_next_retry(topic);
    tab.lane.clone().retry(RetryReason::IdleSweep).await;
    assert!(!tab.drain().iter().any(contains_card), "the failed sweep published nothing");
    assert!(tab.lane.retry_pending(), "the failed sweep keeps the ticks running");
    tab.lane.clone().retry(RetryReason::Pending).await;
    assert!(
        tab.drain().iter().any(contains_card),
        "the next tick runs the sweep again and publishes the edit"
    );
    assert!(!tab.lane.retry_pending(), "the sweep finished");
}

/// A path that fails leaves the sweep all the same: the sweep finishes, and the path's own retry (if it holds one)
/// is what keeps ticking, so a path that always fails can't keep a sweep open (tk_397eaa8f review).
#[wasm_bindgen_test]
async fn recovery_web_failed_path_leaves_the_sweep() {
    let topic = generate_secret();
    let key = DeviceKey::generate();
    let writer = device_gossip_agent(&key);
    let tab = Tab::new(topic, key, Syncer::new(writer.as_str()));
    assert!(tab
        .lane
        .clone()
        .produce(CARD.into(), TextInput::Save("mine\n".into()))
        .await
        .unwrap());
    tab.drain();
    with_recovery_lock(topic, move |_| async move {
        opfs::write_text_path_checked(&topic, CARD, "mine\nedited outside\n").await
    })
    .await
    .unwrap();
    inject_recovery_io(topic, CARD, RecoveryIo::ReadText);
    tab.lane.clone().retry(RetryReason::IdleSweep).await;
    assert!(!tab.drain().iter().any(contains_card), "the path's read failed");
    assert!(tab.lane.work.borrow().sweep().is_none(), "the failed path still leaves the sweep");
}

/// A sweep retries a batch of paths per retry; the pending ticks carry it on until it has retried every path, so a
/// file a sibling tab added past the first batch waits seconds, not an idle sweep per batch (tk_397eaa8f review).
#[wasm_bindgen_test]
async fn recovery_web_sweep_carries_on_past_one_batch() {
    let topic = generate_secret();
    let key = DeviceKey::generate();
    let writer = device_gossip_agent(&key);
    let tab = Tab::new(topic, key, Syncer::new(writer.as_str()));
    let paths: Vec<String> = (0..12).map(|n| format!("sweep-{n:02}.md")).collect();
    let written = paths.clone();
    with_recovery_lock(topic, move |_| async move {
        for path in &written {
            opfs::write_text_path_checked(&topic, path, "from a sibling\n").await?;
        }
        Ok(())
    })
    .await
    .unwrap();
    let taken = |tab: &Tab| paths.iter().filter(|p| tab.lane.sy.borrow().durable(p).is_some()).count();
    tab.lane.clone().retry(RetryReason::IdleSweep).await;
    assert!(taken(&tab) < paths.len(), "one retry sweeps a batch, not all {} paths", paths.len());
    assert!(tab.lane.retry_pending(), "an unfinished sweep keeps the ticks running");
    tab.lane.clone().retry(RetryReason::Pending).await;
    assert_eq!(taken(&tab), paths.len(), "the next tick carries the sweep on to the rest");
    assert!(!tab.lane.retry_pending(), "the sweep finished");
}

#[wasm_bindgen_test]
async fn recovery_web_batch_yields_to_a_waiting_app_read() {
    let topic = generate_secret();
    let key = DeviceKey::generate();
    let writer = device_gossip_agent(&key);
    let tab = Tab::new(topic, key, Syncer::new(writer.as_str()));
    let mut teammate = Syncer::new("teammate");
    let mut requests = Vec::new();
    for n in 1..=4 {
        teammate.local_text(CARD, &"line\n".repeat(n)).unwrap();
        requests.push(LaneRequest {
            action: TrustAction::Refresh,
            incoming: Some(MeshMsg::Sync(delta(&teammate))),
            direct: Some([19; 32]),
            publish: Publish::None,
        });
    }
    // `join` polls the lane first, so it requests the lock first; the read queues behind it.
    let lane = tab.lane.clone();
    let lane = async move {
        let (processed, rest) = lane.process_batch(requests).await;
        (processed.len(), rest.len())
    };
    let read = recovery::read_fenced_text(topic, CARD.to_owned());
    let ((processed, rest), text) = futures_util::future::join(lane, read).await;
    assert_eq!((processed, rest), (1, 3), "the batch hands the lock over after one request");
    assert_eq!(text.as_deref(), Some("line\n"), "the read sees only what the lane landed");
    assert!(!recovery::app_read_waiting(&topic));
}

#[wasm_bindgen_test]
async fn recovery_web_restore_can_clear_a_tomb_beside_an_empty_file() {
    let topic = generate_secret();
    let key = DeviceKey::generate();
    let mut receiver = Syncer::new(device_gossip_agent(&key));
    receiver.local_text(CARD, OLD).unwrap();
    let SyncMsg::Delete { ids, .. } = receiver.local_delete(CARD).unwrap() else {
        panic!("expected a text tomb");
    };
    let tomb = receiver.durable(CARD).unwrap();
    with_recovery_lock(topic, move |_| async move {
        opfs::write_record_checked(&topic, &tomb).await?;
        opfs::write_text_path_checked(&topic, CARD, "").await
    })
    .await
    .unwrap();
    let tab = Tab::new(topic, key, receiver);
    tab.event(
        Some(SyncMsg::Restore {
            path: CARD.into(),
            ids,
        }),
        Publish::None,
    )
    .await;
    assert!(
        !tab.lane.sy.borrow().is_tombstoned(CARD),
        "a checked empty checkout must not block a valid metadata-only Restore"
    );
    assert!(
        tab.changes.borrow().is_empty(),
        "Restore must not project the file"
    );
    assert!(matches!(opfs::read_record_checked(&topic, CARD).await,
        Lookup::Found(record) if matches!(&record.kind, DurableKind::TextReborn { ops, .. } if ops.is_empty())));
    assert_eq!(
        opfs::read_text_path_checked(&topic, CARD).await,
        Lookup::Found(String::new())
    );
}

#[wasm_bindgen_test]
async fn recovery_web_takeover_missing_vs_error() {
    for fault in [false, true] {
        let (topic, seed, cache, incoming) = fixture(false, true).await;
        let mut original = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
        original.hold_lease().await;
        stop_after(topic, CARD, TextBarrier::Planned);
        original.event(Some(incoming), Publish::None).await;
        assert!(original.drain().is_empty() && original.changes.borrow().is_empty());
        assert_eq!(
            opfs::read_record_checked(&topic, CARD).await,
            Lookup::Missing
        );
        let device = DeviceKey::from_seed(&seed).id();
        let expected = with_recovery_lock(topic, move |lock| async move {
            let state = lock.load_or_new(device).await?;
            let intent = &state.text_intents()[CARD];
            assert!(!intent.undo().is_empty());
            Ok(intent.initial().clone())
        })
        .await
        .unwrap();
        drop(original);
        let waiter = Tab::new(topic, DeviceKey::from_seed(&seed), Syncer::new("waiting"));
        if fault {
            inject_recovery_io(topic, CARD, RecoveryIo::ReadRecord);
            waiter.lane.clone().retry(RetryReason::IdleSweep).await;
            assert_eq!(
                opfs::read_record_checked(&topic, CARD).await,
                Lookup::Missing
            );
            assert_eq!(
                opfs::read_text_path_checked(&topic, CARD).await,
                Lookup::Missing
            );
            assert!(!waiter.drain().iter().any(contains_card));
        }
        waiter.lane.clone().retry(RetryReason::IdleSweep).await;
        assert_eq!(
            opfs::read_record_checked(&topic, CARD).await,
            Lookup::Found(expected.clone())
        );
        assert_eq!(waiter.lane.sy.borrow().durable(CARD), Some(expected));
        assert!(waiter.drain().iter().any(contains_card));
    }
}

#[wasm_bindgen_test]
async fn recovery_web_takes_over_when_lifetime_lock_holder_closes() {
    use js_sys::{Array, Function, Promise};
    use wasm_bindgen::{JsCast, JsValue};
    use wasm_bindgen_futures::JsFuture;
    let (topic, seed, cache, incoming) = fixture(false, true).await;
    let device = DeviceKey::from_seed(&seed).id();
    let name = format!("riftpipe-late-{}", hex32(&topic));
    let make_holder = Function::new_with_args(
        "name",
        r#"
        const frame = document.createElement('iframe');
        document.body.append(frame);
        const acquire = frame.contentWindow.eval(`name => new Promise(held => {
            navigator.locks.request(name, () => {
                held();
                return new Promise(() => {});
            }).catch(() => {});
        })`);
        return [frame, acquire(name)];
    "#,
    );
    let holder: Array = make_holder
        .call1(&JsValue::NULL, &name.clone().into())
        .unwrap()
        .dyn_into()
        .unwrap();
    JsFuture::from(Promise::resolve(&holder.get(1)))
        .await
        .unwrap();
    let frame = holder.get(0);

    let writer = cache.agent().to_owned();
    stop_after(topic, CARD, TextBarrier::Planned);
    let expected = with_recovery_lock(topic, move |lock| async move {
        assert!(matches!(
            lock.resume_text_locked(
                device,
                &writer,
                CARD,
                TextInput::Admitted {
                    message: incoming,
                    defer_conflicts: false,
                    resync_cache: None,
                },
                true,
                &SessionRebirths::default(),
            )
            .await,
            TextOutcome::Blocked(_)
        ));
        let pending = lock.load_or_new(device).await?;
        assert!(!pending.text_intents()[CARD].undo().is_empty());
        Ok(pending.text_intents()[CARD].initial().clone())
    })
    .await
    .unwrap();
    assert_eq!(
        opfs::read_record_checked(&topic, CARD).await,
        Lookup::Missing
    );

    let (requested, queued) = futures_channel::oneshot::channel();
    LATE_LOCK_REQUESTED.with(|listener| listener.replace(Some((name, requested))));
    let close = async {
        queued.await.unwrap();
        // No release callback: tearing down the browsing context releases its lifetime lock.
        Function::new_with_args("frame", "frame.remove()")
            .call1(&JsValue::NULL, &frame)
            .unwrap();
    };
    let mut waiter = Tab::new(topic, DeviceKey::from_seed(&seed), Syncer::new("waiting"));
    let (grant, ()) = futures_util::join!(waiter.start_lease(), close);
    assert_eq!(grant, Some(LateLockGrant::AfterWait));
    waiter.lane.clone().retry(RetryReason::IdleSweep).await;
    assert_eq!(
        opfs::read_record_checked(&topic, CARD).await,
        Lookup::Found(expected)
    );
    assert!(waiter.drain().iter().any(contains_card));
}


