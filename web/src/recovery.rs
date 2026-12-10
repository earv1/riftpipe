//! Checked IndexedDB state, serialized with the OPFS recovery operations for one board.

use std::{cell::RefCell, future::Future, rc::Rc};

use futures_channel::oneshot;
use js_sys::{Function, Promise, Reflect, Uint8Array};
use riftpipe_core::{
    identity::DeviceId,
    recovery::{Lookup, RecoveryState, RECOVERY_MAGIC},
};
use wasm_bindgen::{closure::Closure, JsCast, JsValue};
use wasm_bindgen_futures::{future_to_promise, JsFuture};
use web_sys::{IdbCursorWithValue, IdbDatabase, IdbTransaction};

const BOARDS: &str = "boards";

pub(crate) fn describe_error(error: &JsValue) -> String {
    if let Some(error) = error.dyn_ref::<web_sys::DomException>() {
        format!("{}: {}", error.name(), error.message())
    } else {
        error.as_string().unwrap_or_else(|| format!("{error:?}"))
    }
}

fn error(message: &str) -> JsValue {
    JsValue::from_str(message)
}

fn board_key(topic: &[u8; 32]) -> String {
    topic.iter().map(|b| format!("{b:02x}")).collect()
}

fn lock_name(topic: &[u8; 32]) -> String {
    format!("{RECOVERY_MAGIC}-{}", board_key(topic))
}

pub(crate) struct RecoveryLock {
    topic: [u8; 32],
}

/// The callback returns the operation's promise itself, not a signal that the lock was acquired.
/// Even if the awaiting caller goes away, the operation owns its lock until it settles.
pub(crate) async fn with_recovery_lock<T, F, Fut>(topic: [u8; 32], f: F) -> Result<T, JsValue>
where
    T: 'static,
    F: FnOnce(RecoveryLock) -> Fut + 'static,
    Fut: Future<Output = Result<T, JsValue>> + 'static,
{
    let window = web_sys::window().ok_or_else(|| error("no window"))?;
    let locks = Reflect::get(&window.navigator(), &"locks".into())?;
    with_recovery_lock_in(locks, topic, f).await
}

async fn with_recovery_lock_in<T, F, Fut>(
    locks: JsValue,
    topic: [u8; 32],
    f: F,
) -> Result<T, JsValue>
where
    T: 'static,
    F: FnOnce(RecoveryLock) -> Fut + 'static,
    Fut: Future<Output = Result<T, JsValue>> + 'static,
{
    let request: Function = Reflect::get(&locks, &"request".into())?.dyn_into()?;
    let result = Rc::new(RefCell::new(None));
    let callback = Closure::once_into_js({
        let result = result.clone();
        move |lock: JsValue| -> Promise {
            future_to_promise(async move {
                if lock.is_null() || lock.is_undefined() {
                    return Err(error("recovery lock was not granted"));
                }
                result.replace(Some(f(RecoveryLock { topic }).await?));
                Ok(JsValue::UNDEFINED)
            })
        }
    });
    let promise: Promise = request
        .call2(&locks, &lock_name(&topic).into(), &callback)?
        .dyn_into()?;
    JsFuture::from(promise).await?;
    let value = result.borrow_mut().take();
    value.ok_or_else(|| error("recovery lock completed without running the operation"))
}

struct Database(IdbDatabase);

impl Drop for Database {
    fn drop(&mut self) {
        self.0.close();
    }
}

async fn open_database() -> Result<Database, JsValue> {
    let window = web_sys::window().ok_or_else(|| error("no window"))?;
    let idb = window
        .indexed_db()?
        .ok_or_else(|| error("IndexedDB unavailable"))?;
    let request = idb.open_with_u32(RECOVERY_MAGIC, 1)?;
    let upgrade = Closure::once({
        let request = request.clone();
        move || {
            let result = request
                .result()
                .and_then(|db| db.dyn_into::<IdbDatabase>())
                .and_then(|db| db.create_object_store(BOARDS));
            if result.is_err() {
                if let Some(tx) = request.transaction() {
                    let _ = tx.abort();
                }
            }
        }
    });
    let (send, recv) = oneshot::channel();
    let send = Rc::new(RefCell::new(Some(send)));
    let success = Closure::once({
        let (send, request) = (send.clone(), request.clone());
        move || {
            let db = request
                .result()
                .and_then(|db| db.dyn_into::<IdbDatabase>())
                .map(Database);
            if let Some(send) = send.borrow_mut().take() {
                let _ = send.send(db);
            }
        }
    });
    let failure = Closure::once({
        let (send, request) = (send.clone(), request.clone());
        move || {
            if let Some(send) = send.borrow_mut().take() {
                let reason = request
                    .error()
                    .ok()
                    .flatten()
                    .map(JsValue::from)
                    .unwrap_or_else(|| error("could not open recovery database"));
                let _ = send.send(Err(reason));
            }
        }
    });
    let blocked = Closure::once(move || {
        if let Some(send) = send.borrow_mut().take() {
            let _ = send.send(Err(error(
                "opening the recovery database is blocked by another tab",
            )));
        }
    });
    request.set_onupgradeneeded(Some(upgrade.as_ref().unchecked_ref()));
    request.set_onsuccess(Some(success.as_ref().unchecked_ref()));
    request.set_onerror(Some(failure.as_ref().unchecked_ref()));
    request.set_onblocked(Some(blocked.as_ref().unchecked_ref()));
    let result = recv.await;
    request.set_onupgradeneeded(None);
    request.set_onsuccess(None);
    request.set_onerror(None);
    request.set_onblocked(None);
    result.map_err(|_| error("recovery database open was interrupted"))?
}

fn strict_write_transaction(db: &IdbDatabase) -> Result<IdbTransaction, JsValue> {
    // The third argument is not in web-sys's stable transaction bindings.
    let transaction: Function = Reflect::get(db, &"transaction".into())?.dyn_into()?;
    let options = js_sys::Object::new();
    Reflect::set(&options, &"durability".into(), &"strict".into())?;
    let tx: IdbTransaction = transaction
        .call3(db, &BOARDS.into(), &"readwrite".into(), &options)?
        .dyn_into()?;
    if Reflect::get(&tx, &"durability".into())?
        .as_string()
        .as_deref()
        != Some("strict")
    {
        let _ = tx.abort();
        return Err(error("strict IndexedDB durability unavailable"));
    }
    Ok(tx)
}

impl RecoveryLock {
    pub(crate) async fn load(&self, device: DeviceId) -> Lookup<RecoveryState> {
        match self.access(device, false, |state| Ok((state, ()))).await {
            Ok((Some(state), ())) => Lookup::Found(state),
            Ok((None, ())) => Lookup::Missing,
            Err(error) => Lookup::Unreadable(describe_error(&error)),
        }
    }

    /// Read and validate the current value and put the result in one strict transaction.
    /// The mutation runs synchronously in the request callback while the transaction is active.
    pub(crate) async fn update<T: 'static>(
        &self,
        device: DeviceId,
        change: impl FnOnce(&mut RecoveryState) -> Result<T, JsValue> + 'static,
    ) -> Result<T, JsValue> {
        let topic = self.topic;
        self.access(device, true, move |old| {
            let mut state = old.unwrap_or_else(|| RecoveryState::new(topic, device));
            let output = change(&mut state)?;
            Ok((Some(state), output))
        })
        .await
        .map(|(_, output)| output)
    }

    async fn access<T: 'static>(
        &self,
        device: DeviceId,
        write: bool,
        change: impl FnOnce(Option<RecoveryState>) -> Result<(Option<RecoveryState>, T), JsValue>
            + 'static,
    ) -> Result<(Option<RecoveryState>, T), JsValue> {
        let db = open_database().await?;
        let tx = if write {
            strict_write_transaction(&db.0)?
        } else {
            db.0.transaction_with_str(BOARDS)?
        };
        let store = tx.object_store(BOARDS)?;
        let topic = self.topic;
        let key: JsValue = board_key(&topic).into();
        // A cursor distinguishes absence from a present but malformed JS undefined value.
        let request = store.open_cursor_with_range(&key)?;
        let result = Rc::new(RefCell::new(None));
        let read = Closure::once({
            let (tx, result, request) = (tx.clone(), result.clone(), request.clone());
            move || {
                let evaluated = (|| {
                    let cursor = request.result()?;
                    let old = if cursor.is_null() {
                        None
                    } else {
                        let bytes: Uint8Array = cursor
                            .dyn_into::<IdbCursorWithValue>()?
                            .value()?
                            .dyn_into()
                            .map_err(|_| error("invalid IndexedDB recovery value type"))?;
                        Some(
                            RecoveryState::decode(&bytes.to_vec(), &topic, &device)
                                .map_err(|e| error(&e))?,
                        )
                    };
                    let output = change(old)?;
                    if write {
                        let state = output
                            .0
                            .as_ref()
                            .ok_or_else(|| error("no updated recovery value"))?;
                        let bytes = state.encode();
                        RecoveryState::decode(&bytes, &topic, &device).map_err(|e| error(&e))?;
                        store.put_with_key(&Uint8Array::from(bytes.as_slice()), &key)?;
                    }
                    Ok(output)
                })();
                let failed = evaluated.is_err();
                result.replace(Some(evaluated));
                if failed || (write && fail_next_write(&topic)) {
                    let _ = tx.abort();
                }
            }
        });
        let (send, recv) = oneshot::channel();
        let send = Rc::new(RefCell::new(Some(send)));
        let complete = Closure::once({
            let send = send.clone();
            move || {
                if let Some(send) = send.borrow_mut().take() {
                    let _ = send.send(true);
                }
            }
        });
        let abort = Closure::once(move || {
            if let Some(send) = send.borrow_mut().take() {
                let _ = send.send(false);
            }
        });
        request.set_onsuccess(Some(read.as_ref().unchecked_ref()));
        tx.set_oncomplete(Some(complete.as_ref().unchecked_ref()));
        tx.set_onabort(Some(abort.as_ref().unchecked_ref()));
        let completed = recv.await;
        request.set_onsuccess(None);
        tx.set_oncomplete(None);
        tx.set_onabort(None);
        let result = result.borrow_mut().take().transpose()?;
        if completed.ok() == Some(true) {
            result.ok_or_else(|| error("no recovery transaction result"))
        } else {
            Err(tx
                .error()
                .map(JsValue::from)
                .unwrap_or_else(|| error("recovery transaction aborted")))
        }
    }
}

#[cfg(test)]
thread_local! {
    static FAIL_NEXT_WRITE: RefCell<Option<[u8; 32]>> = const { RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn abort_next_write(topic: [u8; 32]) {
    FAIL_NEXT_WRITE.with(|fail| assert!(fail.replace(Some(topic)).is_none()));
}

fn fail_next_write(_topic: &[u8; 32]) -> bool {
    #[cfg(test)]
    return FAIL_NEXT_WRITE.with(|fail| {
        let mut fail = fail.borrow_mut();
        fail.as_ref() == Some(_topic) && fail.take().is_some()
    });
    #[cfg(not(test))]
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opfs;
    use riftpipe_core::{
        crypto::generate_secret,
        identity::DeviceKey,
        recovery::{LateCut, RevokeIntent},
    };
    use wasm_bindgen_test::wasm_bindgen_test;

    fn cut_intent(key: &DeviceKey, target: DeviceId, nonce: u8) -> RevokeIntent {
        RevokeIntent::new(
            key.revoke(target, [nonce; 16]),
            LateCut {
                device: target,
                paths: Default::default(),
            },
        )
    }

    fn append_cut(
        state: &mut RecoveryState,
        key: &DeviceKey,
        target: DeviceId,
        nonce: u8,
    ) -> Result<[u8; 32], JsValue> {
        let intent = cut_intent(key, target, nonce);
        let id = intent.id;
        state.prepare_revoke(intent).map_err(error)?;
        state.finish_revoke(id).map_err(error)?;
        Ok(id)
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
        let query = Reflect::get(&locks, &"query".into())
            .unwrap()
            .dyn_into::<Function>()
            .unwrap();
        let snapshot = JsFuture::from(query.call0(&locks).unwrap().dyn_into::<Promise>().unwrap())
            .await
            .unwrap();
        let pending = js_sys::Array::from(&Reflect::get(&snapshot, &"pending".into()).unwrap());
        assert!(
            pending.iter().any(
                |entry| Reflect::get(&entry, &"name".into()).unwrap().as_string()
                    == Some(lock_name(&topic))
            ),
            "B waits while A is between read and write"
        );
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

    #[wasm_bindgen_test]
    async fn recovery_web_atomic_record_move() {
        let topic = generate_secret();
        let path = "card.md";
        let mut s = riftpipe_core::sync::Syncer::new("record-move");
        s.local_text(path, "old");
        let old = s.durable(path).unwrap();
        s.local_text(path, "new");
        let new = s.durable(path).unwrap();
        with_recovery_lock(topic, {
            let (old, new) = (old.clone(), new.clone());
            move |_| async move {
                opfs::write_record_checked(&topic, &old).await?;
                opfs::inject_recovery_io(topic, path, opfs::RecoveryIo::MoveRecord);
                assert!(opfs::write_record_checked(&topic, &new).await.is_err());
                assert_eq!(
                    opfs::read_record_checked(&topic, path).await,
                    Lookup::Found(old)
                );
                let dir =
                    opfs::subdir(&opfs::board_root(&topic).await?, ".riftpipe-sync", false).await?;
                assert_eq!(
                    opfs::list(&dir).await.len(),
                    2,
                    "interrupted move left only a noncanonical temp"
                );
                Ok(())
            }
        })
        .await
        .unwrap();
        with_recovery_lock(topic, move |_| async move {
            opfs::clear_recovery_record_temps(&topic).await?;
            let dir =
                opfs::subdir(&opfs::board_root(&topic).await?, ".riftpipe-sync", false).await?;
            assert_eq!(
                opfs::list(&dir).await.len(),
                1,
                "stale temp cleaned under takeover lock"
            );
            let reader = async {
                for _ in 0..12 {
                    let r = opfs::read_record_checked(&topic, path).await;
                    assert!(
                        r == Lookup::Found(old.clone()) || r == Lookup::Found(new.clone()),
                        "record move exposed an absent or partial record: {r:?}"
                    );
                }
            };
            let (result, ()) =
                futures_util::join!(opfs::write_record_checked(&topic, &new), reader);
            result?;
            assert_eq!(
                opfs::read_record_checked(&topic, path).await,
                Lookup::Found(new)
            );
            Ok(())
        })
        .await
        .unwrap();
    }
}
