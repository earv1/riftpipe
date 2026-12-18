use std::rc::Rc;

use futures_channel::oneshot;
use js_sys::{Function, Promise, Reflect};
use riftpipe_core::{
    security::{crypto::generate_secret, identity::DeviceKey},
    sync::recovery::{Lookup, RecoveryState, RECOVERY_MAGIC},
};
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::{future_to_promise, JsFuture};
use wasm_bindgen_test::wasm_bindgen_test;

use crate::storage::opfs;

use super::{
    append_cut, assert_waiting_for_recovery_lock, cut_intent,
    super::{
        abort_next_write, bump_record_token,
        idb::{
            database_opens, put_as_sibling, record_token_key, DATABASE, HELD_RECORD_TOKENS,
            IDB_ACCESSES,
        },
        locks::{lock_name, with_recovery_lock_in},
        put_ledger_as_sibling, record_token_reads, wake_siblings, with_recovery_lock,
        WakeListener,
    },
};

/// A wake from an older build carries no tab id (`null`): it still wakes this tab, while this tab's own wake
/// does not (tk_397eaa8f).
#[wasm_bindgen_test]
async fn an_older_builds_null_wake_still_wakes() {
    let topic = generate_secret();
    let wakes = Rc::new(std::cell::Cell::new(0));
    let _listener = WakeListener::new(topic, {
        let wakes = wakes.clone();
        move || wakes.set(wakes.get() + 1)
    })
    .unwrap();
    // A message on a BroadcastChannel arrives in a later task.
    let delivered = || gloo_timers::future::TimeoutFuture::new(200);
    wake_siblings(topic);
    delivered().await;
    assert_eq!(wakes.get(), 0, "this tab's own wake");
    let older = web_sys::BroadcastChannel::new(&lock_name(&topic)).unwrap();
    older.post_message(&JsValue::NULL).unwrap();
    older.close();
    delivered().await;
    assert_eq!(wakes.get(), 1, "an older build's wake");
}

#[wasm_bindgen_test]
async fn recovery_web_hold_rereads_from_its_own_view() {
    let topic = generate_secret();
    let key = DeviceKey::generate();
    let seed = key.seed();
    let device = key.id();
    let a = DeviceKey::generate().id();
    let b = DeviceKey::generate().id();
    let accesses = move || IDB_ACCESSES.with(|n| n.borrow().get(&topic).copied().unwrap_or(0));
    with_recovery_lock(topic, move |lock| async move {
        assert!(matches!(lock.load(device).await, Lookup::Missing));
        let before = accesses();
        assert!(matches!(lock.load(device).await, Lookup::Missing));
        lock.update(device, move |s| append_cut(s, &key, a, 1)).await?;
        let after_write = accesses();
        let Lookup::Found(s) = lock.load(device).await else { panic!("lost the committed write") };
        assert!(s.cuts().contains_key(&a));
        assert_eq!(accesses(), after_write, "a re-read in the same hold must not reopen IndexedDB");
        assert_eq!(after_write, before + 1, "only the write touched IndexedDB");
        abort_next_write(topic);
        let key = DeviceKey::from_seed(&seed);
        assert!(lock.update(device, move |s| append_cut(s, &key, b, 2)).await.is_err());
        let Lookup::Found(s) = lock.load(device).await else { panic!("abort lost the earlier write") };
        assert!(s.cuts().contains_key(&a) && !s.cuts().contains_key(&b), "an aborted write must not be held");
        Ok(())
    })
    .await
    .unwrap();
    with_recovery_lock(topic, move |lock| async move {
        let before = accesses();
        let Lookup::Found(s) = lock.load(device).await else { panic!("next hold lost the write") };
        assert!(s.cuts().contains_key(&a));
        assert_eq!(accesses(), before + 1, "a new hold reads IndexedDB afresh");
        Ok(())
    })
    .await
    .unwrap();
}

/// Every hold and record-token write in a tab uses one IndexedDB connection (tk_1325ef64), which
/// sees sibling tabs' commits, and is opened again only once the one it had can't start a
/// transaction or got a `versionchange`.
#[wasm_bindgen_test]
async fn recovery_web_holds_share_one_connection() {
    let topic = generate_secret();
    let key = DeviceKey::generate();
    let seed = key.seed();
    let device = key.id();
    let a = DeviceKey::generate().id();
    with_recovery_lock(topic, move |lock| async move {
        lock.update(device, move |s| append_cut(s, &key, a, 1)).await.map(|_| ())
    })
    .await
    .unwrap();
    let opens = database_opens();
    for _ in 0..3 {
        with_recovery_lock(topic, move |lock| async move {
            assert!(matches!(lock.load(device).await, Lookup::Found(s) if s.cuts().contains_key(&a)));
            lock.record_token().await.map(|_| ())
        })
        .await
        .unwrap();
        bump_record_token(&topic).await.unwrap();
    }
    assert_eq!(database_opens(), opens, "holds and token writes reuse the tab's connection");

    // A connection holds no data: a sibling tab's commit is what the next transaction reads.
    let mut sibling = RecoveryState::new(topic, device);
    let b = DeviceKey::generate().id();
    append_cut(&mut sibling, &DeviceKey::from_seed(&seed), b, 2).unwrap();
    put_ledger_as_sibling(&topic, &sibling).await.unwrap();
    let opens = database_opens();
    with_recovery_lock(topic, move |lock| async move {
        let Lookup::Found(s) = lock.load(device).await else { panic!("lost the sibling's ledger") };
        assert!(s.cuts().contains_key(&b) && !s.cuts().contains_key(&a), "reads the sibling's write");
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(database_opens(), opens);

    // Closed under us (a close by the page itself fires no `close` event).
    DATABASE.with(|db| db.borrow().as_ref().unwrap().db.close());
    with_recovery_lock(topic, move |lock| async move {
        assert!(matches!(lock.load(device).await, Lookup::Found(s) if s.cuts().contains_key(&b)));
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(database_opens(), opens + 1, "a closed connection is replaced");

    // Another connection deletes (or upgrades) the database: this tab's closes rather than block
    // it, and the next use opens a new one.
    let deleted: Promise = Function::new_with_args(
        "name",
        "return new Promise((done) => { const r = indexedDB.deleteDatabase(name); \
         r.onsuccess = () => done('deleted'); r.onblocked = () => done('blocked'); r.onerror = () => done('error'); })",
    )
    .call1(&JsValue::NULL, &RECOVERY_MAGIC.into())
    .unwrap()
    .into();
    assert_eq!(JsFuture::from(deleted).await.unwrap().as_string().as_deref(), Some("deleted"));
    assert!(DATABASE.with(|db| db.borrow().is_none()), "versionchange forgets the connection");
    with_recovery_lock(topic, move |lock| async move {
        assert!(matches!(lock.load(device).await, Lookup::Missing));
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(database_opens(), opens + 2);
}

/// A hold reads the record token from IndexedDB once, and a token write in the hold keeps it
/// current (tk_1325ef64). The next hold reads it again: a sibling tab may have changed it.
#[wasm_bindgen_test]
async fn recovery_web_hold_reads_record_token_once() {
    let topic = generate_secret();
    let fresh = with_recovery_lock(topic, move |lock| async move {
        assert_eq!(lock.record_token().await?, None);
        let reads = record_token_reads(&topic);
        assert_eq!(lock.record_token().await?, None);
        let change = bump_record_token(&topic).await?;
        assert_eq!(change.previous, None);
        assert_eq!(lock.record_token().await?.as_deref(), Some(change.fresh.as_str()));
        assert_eq!(record_token_reads(&topic), reads, "a hold reads its token once");
        Ok(change.fresh)
    })
    .await
    .unwrap();
    let token = with_recovery_lock(topic, move |lock| async move { lock.record_token().await })
        .await
        .unwrap();
    assert_eq!(token, Some(fresh));

    // Between holds, a sibling tab writes a record (and sets the token).
    put_as_sibling(&record_token_key(&topic), &"sibling".into()).await.unwrap();
    let before = record_token_reads(&topic);
    let token = with_recovery_lock(topic, move |lock| async move { lock.record_token().await })
        .await
        .unwrap();
    assert_eq!(token.as_deref(), Some("sibling"), "a new hold reads the token afresh");
    assert_eq!(record_token_reads(&topic), before + 1);

    // A failed bump may or may not have committed: the hold reads the token again.
    with_recovery_lock(topic, move |lock| async move {
        assert_eq!(lock.record_token().await?.as_deref(), Some("sibling"));
        abort_next_write(topic);
        assert!(bump_record_token(&topic).await.is_err());
        let reads = record_token_reads(&topic);
        assert_eq!(lock.record_token().await?.as_deref(), Some("sibling"), "the aborted bump");
        assert_eq!(record_token_reads(&topic), reads + 1);
        Ok(())
    })
    .await
    .unwrap();
    assert!(
        HELD_RECORD_TOKENS.with(|held| !held.borrow().contains_key(&topic)),
        "a hold's token is forgotten when it ends"
    );
}

#[wasm_bindgen_test]
async fn recovery_web_serializes_mark_mutations() {
    let topic = generate_secret();
    let key = DeviceKey::generate();
    let seed = key.seed();
    let device = key.id();
    let a = DeviceKey::generate().id();
    let b = DeviceKey::generate().id();
    let (read_tx, read_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let a_done = JsFuture::from(future_to_promise(async move {
        with_recovery_lock(topic, move |lock| async move {
            assert!(matches!(lock.load(device).await, Lookup::Missing));
            read_tx.send(()).unwrap();
            release_rx.await.unwrap();
            lock.update(device, move |s| append_cut(s, &key, a, 1))
                .await?;
            Ok(())
        })
        .await?;
        Ok(JsValue::UNDEFINED)
    }));
    read_rx.await.unwrap();

    let frame = Function::new_no_args(
        "const f = document.createElement('iframe'); document.body.append(f); return f;",
    )
    .call0(&JsValue::NULL)
    .unwrap();
    let other = Reflect::get(&frame, &"contentWindow".into()).unwrap();
    let nav = Reflect::get(&other, &"navigator".into()).unwrap();
    let locks = Reflect::get(&nav, &"locks".into()).unwrap();
    let (requested_tx, requested_rx) = oneshot::channel();
    let b_done = JsFuture::from(future_to_promise(async move {
        requested_tx.send(()).unwrap();
        with_recovery_lock_in(locks, topic, move |lock| async move {
            let key = DeviceKey::from_seed(&seed);
            let Lookup::Found(s) = lock.load(device).await else {
                panic!("B read before A committed")
            };
            assert!(s.cuts().contains_key(&a));
            abort_next_write(topic);
            assert!(lock
                .update(device, move |s| append_cut(s, &key, b, 2))
                .await
                .is_err());
            let Lookup::Found(s) = lock.load(device).await else {
                panic!("abort lost A's update")
            };
            assert!(
                !s.cuts().contains_key(&b),
                "put success before abort was not durable"
            );
            lock.update(device, move |s| {
                append_cut(s, &DeviceKey::from_seed(&seed), b, 2)
            })
            .await?;
            Ok(())
        })
        .await?;
        Ok(JsValue::UNDEFINED)
    }));
    requested_rx.await.unwrap();
    let locks = Reflect::get(&nav, &"locks".into()).unwrap();
    assert_waiting_for_recovery_lock(&locks, &topic).await;
    release_tx.send(()).unwrap();
    a_done.await.unwrap();
    b_done.await.unwrap();
    Function::new_with_args("frame", "frame.remove()")
        .call1(&JsValue::NULL, &frame)
        .unwrap();

    with_recovery_lock(topic, move |lock| async move {
        let Lookup::Found(s) = lock.load(device).await else {
            panic!("both marks must survive")
        };
        assert!(s.cuts().contains_key(&a) && s.cuts().contains_key(&b));
        let original = cut_intent(&DeviceKey::from_seed(&seed), a, 1).id;
        lock.update(device, move |s| {
            assert!(s.drop_cut(&a, original)); // committed re-grant
            append_cut(s, &DeviceKey::from_seed(&seed), a, 3)
        })
        .await?;
        Ok(())
    })
    .await
    .unwrap();
    with_recovery_lock(topic, move |lock| async move {
        lock.update(device, move |s| {
            let original = cut_intent(&DeviceKey::from_seed(&seed), a, 1).id;
            assert!(
                !s.drop_cut(&a, original),
                "a retried re-grant must not drop a replacement cut"
            );
            assert_eq!(s.cuts().len(), 2);
            Ok(())
        })
        .await
    })
    .await
    .unwrap();
}

#[wasm_bindgen_test]
async fn recovery_web_checked_reads() {
    let topic = generate_secret();
    with_recovery_lock(topic, move |_| async move {
        let path = "cards/card.md";
        assert_eq!(
            opfs::read_text_path_checked(&topic, path).await,
            Lookup::Missing
        );
        assert_eq!(
            opfs::read_record_checked(&topic, path).await,
            Lookup::Missing
        );
        let root = opfs::board_root(&topic).await?;
        opfs::subdir(&root, "odd.md", true).await?;
        let lookup = opfs::read_text_path_checked(&topic, "odd.md").await;
        assert!(
            matches!(lookup, Lookup::Unreadable(_)),
            "type mismatch is not an absent file: {lookup:?}"
        );
        assert!(matches!(
            opfs::read_text_path_checked(&topic, "cards//card.md").await,
            Lookup::Unreadable(_)
        ));
        opfs::write_text_path_checked(&topic, path, "").await?;
        assert_eq!(
            opfs::read_text_path_checked(&topic, path).await,
            Lookup::Found(String::new())
        );
        opfs::inject_recovery_io(topic, path, opfs::RecoveryIo::ReadText);
        assert!(matches!(
            opfs::read_text_path_checked(&topic, path).await,
            Lookup::Unreadable(_)
        ));
        opfs::inject_recovery_io(topic, path, opfs::RecoveryIo::WriteText);
        assert!(opfs::write_text_path_checked(&topic, path, "unsaved")
            .await
            .is_err());
        assert_eq!(
            opfs::read_text_path_checked(&topic, path).await,
            Lookup::Found(String::new())
        );
        assert!(opfs::remove_text_path_checked(&topic, path).await?);
        assert_eq!(
            opfs::read_text_path_checked(&topic, path).await,
            Lookup::Missing
        );
        let sync_dir = opfs::subdir(&root, ".riftpipe-sync", true).await?;
        let record_name = format!("{}.rec", riftpipe_core::sync::record_name(path));
        opfs::write_bytes(&sync_dir, &record_name, b"invalid postcard").await?;
        assert!(matches!(
            opfs::read_record_checked(&topic, path).await,
            Lookup::Unreadable(_)
        ));
        Ok(())
    })
    .await
    .unwrap();
}
