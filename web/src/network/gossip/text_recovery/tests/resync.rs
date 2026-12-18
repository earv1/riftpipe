use super::{contains_card, fixture, fixture_on, Tab, CARD, OLD};
use crate::network::gossip::auth::{storage_error, Accepted, Auth};
use crate::network::gossip::loop_driver::WindowListener;
use crate::network::gossip::node::Node;
use crate::network::gossip::session::{clear_active, set_active, GossipTreeSync};
use crate::network::gossip::store::{
    hex32, LateLockGrant, TrustAction, LATE_LOCK_GRANTED, LATE_LOCK_REQUESTED,
};
use crate::network::gossip::text_recovery::{
    CatchUp, Delivery, DirectHello, MeshText, PathOutcome, Publish, RetryReason,
};
use crate::storage::opfs::{self, inject_recovery_io, RecoveryIo};
use crate::sync::recovery::{self, stop_after, with_recovery_lock, TextBarrier, TextInput};
use iroh::SecretKey;
use riftpipe_core::{
    file_types::text::EgWalkerText,
    security::crypto::generate_secret,
    security::identity::{BoardBinding, DeviceKey, TrustLog},
    sync::outqueue::Scope,
    sync::recovery::{Lookup, RevokeIntent},
    sync::{DurableKind, DurablePath, SyncMsg, Syncer},
};
use std::rc::Rc;
use wasm_bindgen::JsCast;
use wasm_bindgen_test::wasm_bindgen_test;

#[wasm_bindgen_test]
async fn recovery_web_read_masks_an_uninstalled_empty_create() {
    let (topic, seed, cache, incoming) = fixture(false, true).await;
    let old = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
    stop_after(topic, CARD, TextBarrier::Ready);
    old.event(Some(incoming), Publish::None).await;
    let id = DeviceKey::from_seed(&seed).id();
    with_recovery_lock(topic, move |lock| async move {
        // Simulate createWritable's file handle surviving without close().
        opfs::write_text_path_checked(&topic, CARD, "").await?;
        assert_eq!(lock.read_visible_text(id, CARD).await?, None);
        Ok(())
    })
    .await
    .unwrap();
    old.lane.clone().retry(RetryReason::IdleSweep).await;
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

#[wasm_bindgen_test]
async fn recovery_web_file_failure_keeps_teammate_text() {
    let (topic, seed, cache, incoming) = fixture(false, false).await;
    let mut original = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
    original.hold_lease().await;
    inject_recovery_io(topic, CARD, RecoveryIo::WriteText);
    original.event(Some(incoming), Publish::None).await;
    assert_eq!(
        opfs::read_text_path_checked(&topic, CARD).await,
        Lookup::Found(OLD.into())
    );
    assert!(!original.drain().iter().any(contains_card));
    assert!(original.changes.borrow().is_empty());
    let other = Tab::new(topic, DeviceKey::from_seed(&seed), Syncer::new("sibling"));
    assert!(other
        .lane
        .clone()
        .produce(
            CARD.into(),
            TextInput::Save("hello world\nmy work\n".into())
        )
        .await
        .unwrap());
    assert!(!other.drain().iter().any(contains_card));
    drop(original);
    other.lane.clone().retry(RetryReason::IdleSweep).await;
    let Lookup::Found(text) = opfs::read_text_path_checked(&topic, CARD).await else {
        panic!("installed file")
    };
    assert!(text.contains("teammate") && text.contains("my work"));
    assert_eq!(text.matches("hello").count(), 1);
    assert!(other.drain().iter().any(contains_card));
}

#[wasm_bindgen_test]
async fn recovery_web_save_precedes_released_content() {
    let (topic, seed, cache, incoming) = fixture(false, false).await;
    let mut tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
    tab.hold_lease().await;
    stop_after(topic, CARD, TextBarrier::Ready);
    let replay = postcard::from_bytes(&postcard::to_allocvec(&incoming).unwrap()).unwrap();
    tab.event(Some(replay), Publish::None).await;
    assert_eq!(
        opfs::read_text_path_checked(&topic, CARD).await,
        Lookup::Found(OLD.into())
    );
    let lane = tab.lane.clone();
    with_recovery_lock(topic, move |lock| async move {
        let released = Accepted {
            apply: vec![incoming],
            ..Accepted::default()
        };
        assert_eq!(
            lane.produce_locked(
                &lock,
                CARD,
                TextInput::Save(format!("{OLD}my work\n")),
                released,
                &mut Vec::new()
            )
            .await?,
            PathOutcome::Saved(true),
        );
        Ok(())
    })
    .await
    .unwrap();
    tab.lane.clone().retry(RetryReason::IdleSweep).await;
    let Lookup::Found(text) = opfs::read_text_path_checked(&topic, CARD).await else {
        panic!("installed file")
    };
    assert!(
        text.contains("teammate") && text.contains("my work"),
        "a save must keep the text released after the checkout the user saw: {text}"
    );
}

#[wasm_bindgen_test]
async fn recovery_web_redo_reconciles_new_revoke_cut() {
    let (topic, seed, cache, incoming) = fixture(false, false).await;
    let device = DeviceKey::from_seed(&seed).id();
    let cut = with_recovery_lock(topic, move |lock| async move {
        lock.update(device, move |s| {
            let (&target, active) = s.cuts().first_key_value().unwrap();
            let cut = active.cut.clone();
            assert!(s.drop_cut(&target, active.revoke_id));
            Ok(cut)
        })
        .await
    })
    .await
    .unwrap();
    let mut tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
    tab.hold_lease().await;
    stop_after(topic, CARD, TextBarrier::Ready);
    tab.event(Some(incoming), Publish::None).await;
    assert!(!tab.drain().iter().any(contains_card));
    with_recovery_lock(topic, move |lock| async move {
        lock.update(device, move |s| {
            let revoke =
                RevokeIntent::new(DeviceKey::from_seed(&seed).revoke(cut.device, [3; 16]), cut);
            let id = revoke.id;
            s.prepare_revoke(revoke, &TrustLog::new())
                .map_err(storage_error)?;
            s.finish_revoke(id).map_err(storage_error)
        })
        .await
    })
    .await
    .unwrap();
    let other = Tab::new(topic, DeviceKey::from_seed(&seed), Syncer::new("sibling"));
    let (result, deliveries, pending, repeated, repeated_deliveries) = with_recovery_lock(topic, {
        let lane = other.lane.clone();
        move |lock| async move {
            let mut deliveries = Vec::new();
            let result = lane.path_locked(&lock, CARD, TextInput::Retry, &mut deliveries).await;
            let pending = lock.load_or_new(device).await?.text_intents().contains_key(CARD);
            let mut repeated_deliveries = Vec::new();
            let repeated = lane.path_locked(&lock, CARD, TextInput::Retry, &mut repeated_deliveries).await;
            Ok((result, deliveries, pending, repeated, repeated_deliveries))
        }
    }).await.unwrap();
    assert!(matches!(deliveries.as_slice(), [Delivery::WakeCompensator]),
        "blocked redo must schedule a sibling wake");
    assert_eq!(result.unwrap(), PathOutcome::AwaitingCompensator);
    assert!(pending, "waiting must preserve the original journal intent");
    assert_eq!(repeated.unwrap(), PathOutcome::AwaitingCompensator);
    assert!(repeated_deliveries.is_empty(), "waiting tabs must not wake each other in a loop");
    let (send, wake) = futures_channel::oneshot::channel();
    let mut send = Some(send);
    let _listener = recovery::WakeListener::in_sibling_tab(topic, move || {
        if let Some(send) = send.take() { let _ = send.send(()); }
    }).unwrap();
    other.lane.notify(deliveries);
    wake.await.unwrap();
    assert!(!other.drain().iter().any(contains_card));
    tab.lane.clone().retry(RetryReason::IdleSweep).await;
    let mut sent_text = false;
    for msg in tab.drain() {
        if let SyncMsg::TextDelta { ops, .. } = msg {
            let mut doc = EgWalkerText::new("reader");
            assert!(doc.merge(&ops));
            assert!(
                doc.content().contains("hello"),
                "redo published text beyond the newly active revoke cutoff"
            );
            sent_text = true;
        }
    }
    assert!(sent_text, "corrected text must eventually publish");
}

#[wasm_bindgen_test]
async fn recovery_web_visible_remove_finishes_before_deleting() {
    let (topic, seed, cache, incoming) = fixture(false, false).await;
    let mut tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
    tab.hold_lease().await;
    stop_after(topic, CARD, TextBarrier::Visible);
    tab.event(Some(incoming), Publish::None).await;
    let installed = opfs::read_text_path_checked(&topic, CARD).await;
    assert!(matches!(installed, Lookup::Found(_)));
    let lane = tab.lane.clone();
    let result = with_recovery_lock(topic, move |lock| async move {
        crate::sync::recovery::abort_next_write(topic);
        Ok(lane.path_locked(&lock, CARD, TextInput::Remove, &mut Vec::new()).await)
    }).await.unwrap();
    assert!(result.is_err());
    assert_eq!(opfs::read_text_path_checked(&topic, CARD).await, installed,
        "a failed Visible finish must not delete the installed file");
    assert!(!tab.drain().iter().any(contains_card));
    inject_recovery_io(topic, CARD, RecoveryIo::RemoveText);
    assert!(tab.lane.clone().produce(CARD.into(), TextInput::Remove).await.is_err());
    assert_eq!(opfs::read_text_path_checked(&topic, CARD).await, installed);
    assert!(matches!(opfs::read_record_checked(&topic, CARD).await,
        Lookup::Found(DurablePath { kind: DurableKind::Deleted { .. }, .. })),
        "the removal must write a tombstone before trying to delete the checkout");
    tab.lane.clone().retry(RetryReason::IdleSweep).await;
    assert_eq!(opfs::read_text_path_checked(&topic, CARD).await, Lookup::Missing);
    assert!(tab.lane.sy.borrow().is_tombstoned(CARD));
}

#[wasm_bindgen_test]
async fn recovery_web_visible_finish_rescans_saved_text_before_publish() {
    let (topic, seed, cache, incoming) = fixture(false, false).await;
    let mut tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
    tab.hold_lease().await;
    stop_after(topic, CARD, TextBarrier::Visible);
    tab.event(Some(incoming), Publish::None).await;
    let Lookup::Found(installed) = opfs::read_text_path_checked(&topic, CARD).await else {
        panic!("installed checkout");
    };
    let saved = format!("{installed}my work\n");
    assert!(tab.lane.clone().produce(CARD.into(), TextInput::Save(saved.clone())).await.unwrap());
    assert!(!tab.drain().iter().any(contains_card));
    tab.lane.clone().retry(RetryReason::IdleSweep).await;
    let mut sent = false;
    for msg in tab.drain() {
        if let SyncMsg::TextDelta { ops, .. } = msg {
            let mut doc = EgWalkerText::new("reader");
            assert!(doc.merge(&ops));
            assert_eq!(doc.content(), saved, "the first published record must include the Visible save");
            sent = true;
        }
    }
    assert!(sent, "recovery must publish without waiting for another tick");
}

#[wasm_bindgen_test]
async fn recovery_web_pending_remove_blocks_incomplete_recreate() {
    let (topic, seed, cache, incoming) = fixture(false, false).await;
    let tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
    stop_after(topic, CARD, TextBarrier::Staged);
    tab.event(Some(incoming), Publish::None).await;
    assert!(tab
        .lane
        .clone()
        .produce(CARD.into(), TextInput::Remove)
        .await
        .unwrap());
    inject_recovery_io(topic, CARD, RecoveryIo::WriteText);
    assert!(tab
        .lane
        .clone()
        .produce(CARD.into(), TextInput::Save(OLD.into()))
        .await
        .is_err());
    assert_eq!(
        opfs::read_text_path_checked(&topic, CARD).await,
        Lookup::Missing,
        "a failed recreate must not turn acknowledged absence into an empty checkout"
    );
    // The failed save never opened a writable stream.
    assert!(opfs::write_text_path_checked(&topic, CARD, OLD)
        .await
        .is_err());
}

#[wasm_bindgen_test]
async fn recovery_web_catchup_checks_current_record() {
    let (topic, seed, cache, _) = fixture(false, false).await;
    let next = "fresh sibling state\n";
    let key = DeviceKey::from_seed(&seed);
    let mut changed = Syncer::new(cache.agent());
    changed
        .import_committed_text(&cache.durable(CARD).unwrap())
        .unwrap();
    changed.local_text(CARD, next);
    let fresh = changed.durable(CARD).unwrap();
    let tab = Tab::new(topic, key, cache);
    with_recovery_lock(topic, move |_| async move {
        opfs::write_record_checked(&topic, &fresh).await?;
        opfs::write_text_path_checked(&topic, CARD, next).await
    })
    .await
    .unwrap();
    tab.event(
        Some(SyncMsg::Resync { path: CARD.into() }),
        Publish::Hello(Scope::Swarm),
    )
    .await;
    assert!(
        !tab.drain().iter().any(contains_card),
        "catch-up must not sign stale cached text after a sibling commit"
    );
    tab.lane.clone().retry(RetryReason::IdleSweep).await;
    assert!(
        tab.drain().iter().any(contains_card),
        "fresh checked state must become publishable"
    );
}

#[wasm_bindgen_test]
async fn recovery_web_detached_resync_budget_parks_path() {
    let topic = generate_secret();
    let tab = Tab::new(topic, DeviceKey::generate(), Syncer::new("receiver"));
    let mut source = EgWalkerText::new("source");
    source.edit_to("first\n");
    let before = source.version();
    source.edit_to("first\nsecond\n");
    let gap = SyncMsg::TextDelta {
        path: CARD.into(),
        ops: source.encode_delta(&before),
        vv: source.version_vector(),
        origin: source.origin(),
    };
    let gap = postcard::to_allocvec(&gap).unwrap();
    let mut requests = 0;
    for _ in 0..12 {
        tab.event(Some(postcard::from_bytes(&gap).unwrap()), Publish::None)
            .await;
        requests += tab
            .drain()
            .into_iter()
            .filter(|msg| matches!(msg, SyncMsg::Resync { path } if path == CARD))
            .count();
    }
    assert_eq!(
        requests, 3,
        "detached retries must not renew a path's resync budget"
    );
    assert_eq!(tab.lane.sy.borrow().parked_paths(), vec![CARD]);
    assert!(tab.lane.sy.borrow().durable(CARD).is_none());
}

#[wasm_bindgen_test]
async fn recovery_web_review_board_switch_releases_compensator() {
    let secret = generate_secret();
    let topic = riftpipe_core::security::crypto::topic_from_secret(&secret);
    let (_, seed, cache, incoming) = fixture_on(topic, false, false).await;
    let key = DeviceKey::from_seed(&seed);
    let device = key.id();
    let target = with_recovery_lock(topic, move |lock| async move {
        lock.update(device, move |state| {
            let (&target, cut) = state.cuts().first_key_value().unwrap();
            assert!(state.drop_cut(&target, cut.revoke_id));
            Ok(target)
        })
        .await
    })
    .await
    .unwrap();
    let node = Node::bind(SecretKey::generate()).await.unwrap();
    let mesh = node.join(riftpipe_core::security::crypto::BoardSecret::Legacy(secret), None, &[]).await.unwrap();
    let (granted, held) = futures_channel::oneshot::channel();
    let name = format!("riftpipe-late-{}", hex32(&topic));
    LATE_LOCK_GRANTED.with(|hook| hook.replace(Some((name.clone(), granted))));
    let a = GossipTreeSync::new(mesh, cache, Rc::new(|_| {}), Auth::new(key, BoardBinding::legacy(topic)));
    let lane = a.text.clone();
    set_active(a);
    held.await.unwrap();

    let mut b = Tab::new(topic, DeviceKey::from_seed(&seed), Syncer::new("waiting"));
    let (requested, queued) = futures_channel::oneshot::channel();
    LATE_LOCK_REQUESTED.with(|hook| hook.replace(Some((name, requested))));
    let (ready, prepared) = futures_channel::oneshot::channel();
    let (switched, finish) = futures_channel::oneshot::channel();
    let prepare = with_recovery_lock(topic, move |lock| async move {
        stop_after(topic, CARD, TextBarrier::Ready);
        let stopped = lane
            .path_locked(
                &lock,
                CARD,
                TextInput::Admitted {
                    message: incoming,
                    defer_conflicts: false,
                    resync_cache: Some(lane.sy.clone()),
                },
                &mut Vec::new(),
            )
            .await
            .is_err();
        let pending = lock
            .load_or_new(device)
            .await?
            .text_intents()
            .contains_key(CARD);
        let _ = ready.send(stopped && pending);
        // Keep A's periodic retry out until the test has switched boards.
        // This waits on test teardown, not on B's compensator acquisition.
        let _ = finish.await;
        Ok(())
    });
    let switch = async {
        queued.await.unwrap();
        let pending = prepared.await;
        clear_active(); // Switch boards without closing the page.
        opfs::set_active_board(generate_secret());
        let _ = switched.send(());
        pending
    };
    let (grant, pending, prepared) = futures_util::join!(b.start_lease(), switch, prepare);
    prepared.unwrap();
    assert_eq!(
        pending,
        Ok(true),
        "A must leave a journaled transaction behind"
    );
    assert_eq!(
        grant,
        Some(LateLockGrant::AfterWait),
        "a live waiter must be able to compensate the departed board"
    );
    for action in [
        TrustAction::Claim,
        TrustAction::Grant(target),
        TrustAction::Revoke(target),
    ] {
        assert!(
            b.lane
                .clone()
                .process(action, None, None, Publish::None)
                .await
                .unwrap()
                .0
        );
    }
    b.lane.clone().retry(RetryReason::IdleSweep).await;
    let Lookup::Found(text) = opfs::read_text_path_checked(&topic, CARD).await else {
        panic!("redo never installed")
    };
    assert!(
        text.contains("hello") && text.contains("teammate"),
        "B's redo must compensate the new cut: {text}"
    );
    with_recovery_lock(topic, move |lock| async move {
        let state = lock.load_or_new(device).await?;
        assert!(state.cuts().contains_key(&target));
        assert!(!state.text_intents().contains_key(CARD));
        Ok(())
    })
    .await
    .unwrap();
}

#[wasm_bindgen_test]
async fn recovery_web_review_resync_budget_follows_checked_record() {
    let (topic, seed, cache, _) = fixture(false, false).await;
    let old = cache.durable(CARD).unwrap();
    let DurableKind::Text { ops } = &old.kind else {
        panic!("live text fixture")
    };
    let mut source = EgWalkerText::new("sibling");
    assert!(source.merge(ops));
    source.edit_to("checked sibling\n");
    let mut sibling = Syncer::new("sibling");
    sibling.receive(SyncMsg::TextDelta {
        path: CARD.into(),
        ops: source.encode_full(),
        vv: source.version_vector(),
        origin: source.origin(),
    });
    let newer = sibling.durable(CARD).unwrap();
    with_recovery_lock(topic, move |_| async move {
        opfs::write_record_checked(&topic, &newer).await?;
        opfs::write_text_path_checked(&topic, CARD, "checked sibling\n").await
    })
    .await
    .unwrap();
    source.edit_to("unseen dependency\n");
    let before = source.version();
    source.edit_to("dependent delta\n");
    let gap = postcard::to_allocvec(&SyncMsg::TextDelta {
        path: CARD.into(),
        ops: source.encode_delta(&before),
        vv: source.version_vector(),
        origin: source.origin(),
    })
    .unwrap();
    let tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
    for expected in [1, 0] {
        tab.event(Some(postcard::from_bytes(&gap).unwrap()), Publish::None)
            .await;
        assert_eq!(
            tab.drain()
                .iter()
                .filter(|msg| matches!(msg, SyncMsg::Resync { path } if path == CARD))
                .count(),
            expected,
            "refreshing the checked record must not renew the first Resync"
        );
    }
}

#[wasm_bindgen_test]
async fn recovery_web_review_resync_checks_only_its_path() {
    const OTHER: &str = "other.md";
    let (topic, seed, mut cache, _) = fixture(false, false).await;
    cache.local_text(OTHER, "unrelated\n").unwrap();
    let unrelated = cache.durable(OTHER).unwrap();
    with_recovery_lock(topic, move |_| async move {
        opfs::write_record_checked(&topic, &unrelated).await
    })
    .await
    .unwrap();
    let tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
    inject_recovery_io(topic, OTHER, RecoveryIo::ReadRecord);
    tab.event(Some(SyncMsg::Resync { path: CARD.into() }), Publish::None)
        .await;
    assert!(tab.drain().iter().any(contains_card));
    assert!(
        matches!(
            opfs::read_record_checked(&topic, OTHER).await,
            Lookup::Unreadable(_)
        ),
        "one-path Resync must not read an unrelated canonical record"
    );
    inject_recovery_io(topic, OTHER, RecoveryIo::ReadRecord);
    tab.event(None, Publish::Hello(Scope::Swarm)).await;
    assert!(
        matches!(
            opfs::read_record_checked(&topic, OTHER).await,
            Lookup::Found(_)
        ),
        "full Hello must still check unrelated canonical records"
    );
}

#[wasm_bindgen_test]
async fn recovery_web_host_catch_up_refuses_a_path_held_after_comparison() {
    async fn writer_hello(lane: Rc<MeshText>) -> Vec<DirectHello> {
        with_recovery_lock(lane.topic, move |lock| async move {
            let hello = lane.sy.borrow().hello();
            let writer = Accepted { apply: vec![hello], ..Default::default() };
            lane.apply_locked(&lock, writer, Some([22; 32]), &mut Vec::new()).await
        }).await.unwrap()
    }

    let (topic, seed, cache, incoming) = fixture(true, false).await;
    let mut tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
    tab.hold_lease().await;
    let mut hellos = writer_hello(tab.lane.clone()).await;
    let Some(DirectHello::Writer { comparison: Some(_), inventory, inventory_blocked: false }) = hellos.pop() else {
        panic!("a committed checkout can confirm the direct host digest");
    };
    let inventory = Rc::new(inventory);
    let generation = tab.lane.sy.borrow().generation();
    tab.lane.catch_up_hello.replace(Some(inventory.clone()));

    inject_recovery_io(topic, CARD, RecoveryIo::WriteRecord);
    tab.event(Some(incoming), Publish::None).await;
    assert_eq!(tab.lane.sy.borrow().generation(), generation, "the held draft is not published");
    assert_eq!(tab.lane.clone().confirm_catch_up(inventory, generation).await, CatchUp::Held,
        "the old comparison cannot confirm while the path is held");

    let mut hellos = writer_hello(tab.lane.clone()).await;
    let Some(DirectHello::Writer { inventory, inventory_blocked: true, .. }) = hellos.pop() else {
        panic!("a held path the host inventory names must hold host catch-up");
    };
    assert!(inventory.path().is_none() && contains_card(&inventory), "retain the unfiltered host inventory");
    tab.lane.remember_catch_up_hello(inventory, None);
    assert!(tab.lane.catch_up_held() && !tab.lane.caught_up());

    let (send, caught_up) = futures_channel::oneshot::channel();
    let mut send = Some(send);
    let topic_hex = hex32(&topic);
    let _listener = WindowListener::add("riftpipe:mesh-caught-up", move |e| {
        let detail = e.dyn_into::<web_sys::CustomEvent>().unwrap().detail();
        if detail.as_string().as_deref() == Some(topic_hex.as_str()) {
            if let Some(send) = send.take() { let _ = send.send(()); }
        }
    }).unwrap();
    tab.lane.clone().retry(RetryReason::IdleSweep).await;
    caught_up.await.unwrap();
    assert!(tab.lane.caught_up() && !tab.lane.catch_up_held(),
        "a released path must not wait for another host Hello");
}

#[wasm_bindgen_test]
async fn recovery_web_unrelated_blocked_path_keeps_anti_entropy() {
    const OTHER: &str = "other.md";
    let (topic, seed, cache, incoming) = fixture(true, false).await;
    let mut tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
    tab.hold_lease().await;
    inject_recovery_io(topic, CARD, RecoveryIo::WriteRecord);
    tab.event(Some(incoming), Publish::None).await;
    let lane = tab.lane.clone();
    assert!(with_recovery_lock(topic, move |lock| async move {
        Ok(lane.blocked_locked(&lock).await?.contains(CARD))
    }).await.unwrap(), "the card must be held for this test");

    let mut neighbour = Syncer::new("neighbour");
    neighbour.local_text(OTHER, "theirs\n").unwrap();
    assert!(!contains_card(&neighbour.hello()));
    let lane = tab.lane.clone();
    let hellos = with_recovery_lock(topic, move |lock| async move {
        let acc = Accepted { apply: vec![neighbour.hello()], read_only: vec![neighbour.hello()], ..Default::default() };
        lane.apply_locked(&lock, acc, Some([22; 32]), &mut Vec::new()).await
    }).await.unwrap();
    let [DirectHello::Writer { comparison: Some(writer), inventory_blocked: false, .. }, DirectHello::Reader(_)] =
        hellos.as_slice()
    else {
        panic!("a held card must not suppress comparing a Hello that doesn't name it");
    };
    assert!(writer.they_ahead, "anti-entropy must learn the neighbour is ahead on {OTHER}");

    let inventory = Rc::new(SyncMsg::Hello { versions: Vec::new(), lww_versions: Vec::new() });
    let generation = tab.lane.sy.borrow().generation();
    tab.lane.catch_up_hello.replace(Some(inventory.clone()));
    assert_eq!(tab.lane.clone().confirm_catch_up(inventory, generation).await, CatchUp::Confirmed,
        "a held path the host inventory doesn't name must not hold host catch-up");
}
/// A neighbour in sync on everything, held card included: the held card is left out of the
/// comparison on both sides, so it is consistent rather than "we're ahead".
#[wasm_bindgen_test]
async fn recovery_web_held_path_named_by_a_neighbour_is_not_ahead() {
    let (topic, seed, cache, incoming) = fixture(true, false).await;
    let mut tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
    tab.hold_lease().await;
    inject_recovery_io(topic, CARD, RecoveryIo::WriteRecord);
    tab.event(Some(incoming), Publish::None).await;
    let lane = tab.lane.clone();
    assert!(with_recovery_lock(topic, move |lock| async move {
        Ok(lane.blocked_locked(&lock).await?.contains(CARD))
    }).await.unwrap(), "the card must be held for this test");

    let neighbour = tab.lane.sy.borrow().hello();
    assert!(contains_card(&neighbour), "the neighbour's Hello names the held card");
    let lane = tab.lane.clone();
    let hellos = with_recovery_lock(topic, move |lock| async move {
        let acc = Accepted { apply: vec![neighbour], ..Default::default() };
        lane.apply_locked(&lock, acc, Some([22; 32]), &mut Vec::new()).await
    }).await.unwrap();
    let [DirectHello::Writer { comparison: Some(writer), .. }] = hellos.as_slice() else {
        panic!("a direct writer Hello is compared");
    };
    assert!(writer.consistent(), "a held path must not read as us being ahead: {writer:?}");
}

#[wasm_bindgen_test]
async fn recovery_web_equal_bytes_wait_for_ops() {
    let (topic, seed, cache, incoming) = fixture(true, false).await;
    let old = cache.durable(CARD).unwrap();
    let mut tab = Tab::new(topic, DeviceKey::from_seed(&seed), cache);
    tab.hold_lease().await;
    inject_recovery_io(topic, CARD, RecoveryIo::WriteRecord);
    tab.event(Some(incoming), Publish::None).await;
    tab.event(None, Publish::Neighbor([1; 32])).await;
    tab.event(None, Publish::Hello(Scope::Swarm)).await;
    tab.event(Some(SyncMsg::Resync { path: CARD.into() }), Publish::None)
        .await;
    tab.event(
        Some(SyncMsg::Hello {
            versions: Vec::new(),
            lww_versions: Vec::new(),
        }),
        Publish::None,
    )
    .await;
    with_recovery_lock(topic, {
        let lane = tab.lane.clone();
        move |lock| async move {
            let reader = Accepted {
                read_only: vec![
                    SyncMsg::Resync { path: CARD.into() },
                    SyncMsg::Hello {
                        versions: Vec::new(),
                        lww_versions: Vec::new(),
                    },
                ],
                ..Default::default()
            };
            lane.apply_locked(&lock, reader, Some([22; 32]), &mut Vec::new())
                .await?;
            Ok(())
        }
    })
    .await
    .unwrap();
    assert!(!tab.drain().iter().any(contains_card));
    assert_eq!(
        opfs::read_record_checked(&topic, CARD).await,
        Lookup::Found(old)
    );
    let device = DeviceKey::from_seed(&seed).id();
    let spans = with_recovery_lock(topic, move |lock| async move {
        let state = lock.load_or_new(device).await?;
        Ok(state.text_intents()[CARD]
            .cut_updates()
            .values()
            .flat_map(|u| u.sources.clone())
            .collect::<Vec<_>>())
    })
    .await
    .unwrap();
    assert!(!spans.is_empty());
    tab.lane.clone().retry(RetryReason::IdleSweep).await;
    let Lookup::Found(record) = opfs::read_record_checked(&topic, CARD).await else {
        panic!("installed record")
    };
    let DurableKind::Text { ops } = &record.kind else {
        panic!("expected live text")
    };
    let mut proof = EgWalkerText::new("proof");
    assert!(proof.merge(ops) && proof.contains_op_spans(&spans));
    assert_eq!(
        proof.content(),
        OLD,
        "equivalent bytes still required the exact source ops"
    );
    assert_eq!(record, tab.lane.sy.borrow().durable(CARD).unwrap());
    assert!(tab.drain().iter().any(contains_card));
}

