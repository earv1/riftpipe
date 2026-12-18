use std::{cell::RefCell, future::Future, rc::Rc};

use futures_channel::oneshot;
use js_sys::{Function, Reflect, Uint8Array};
use riftpipe_core::{
    security::{crypto::generate_secret, identity::DeviceId},
    sync::recovery::{valid_text_path, Lookup, ProjectionPhase, RecoveryState, RECOVERY_MAGIC},
};
use wasm_bindgen::{closure::Closure, JsCast, JsValue};
use web_sys::{IdbCursorWithValue, IdbDatabase, IdbTransaction};

use super::locks::{board_key, describe_error, error, RecoveryLock};

pub(super) const BOARDS: &str = "boards";

/// An open connection to the recovery database, closed when dropped.
pub(super) struct Database {
    pub(super) db: IdbDatabase,
    /// Which [`open_database`] made it, so a late event can't forget a newer connection.
    id: u64,
    _events: [Closure<dyn FnMut()>; 2],
}

impl Drop for Database {
    fn drop(&mut self) {
        self.db.set_onversionchange(None);
        self.db.set_onclose(None);
        self.db.close();
    }
}

thread_local! {
    /// This tab's connection to the recovery database, shared by every lock hold and record-token
    /// write instead of an open per hold. A connection caches no data: each transaction reads what
    /// is committed when it starts, a sibling tab's writes included, so it stays valid across them.
    /// It is forgotten (and reopened on next use) when another connection asks to upgrade or delete
    /// the database (`versionchange`, which also closes it, so this tab never blocks that), when the
    /// browser closes it (`close`), and when a transaction can't start on it.
    pub(super) static DATABASE: RefCell<Option<Rc<Database>>> = const { RefCell::new(None) };
    static DATABASE_OPENS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Forget this tab's connection `id` (the next use reopens); a newer connection stays. The handle
/// is dropped on a later task: this runs inside its own event handlers, which the drop frees.
fn forget_database(id: u64) {
    let stale = DATABASE.with(|cached| {
        let mut cached = cached.borrow_mut();
        cached.as_ref().is_some_and(|db| db.id == id).then(|| cached.take()).flatten()
    });
    if let Some(stale) = stale {
        wasm_bindgen_futures::spawn_local(async move { drop(stale) });
    }
}

/// This tab's connection to the recovery database, opened if it has none.
async fn database() -> Result<Rc<Database>, JsValue> {
    if let Some(db) = DATABASE.with(|cached| cached.borrow().clone()) {
        return Ok(db);
    }
    let t = crate::perf::start();
    let db = Rc::new(open_database().await?);
    crate::perf::measure("recovery:idb-open", t);
    // Another open may have finished first (two boards in one tab): keep that one.
    Ok(DATABASE.with(|cached| cached.borrow_mut().get_or_insert(db).clone()))
}

/// Start a transaction with `begin` on this tab's connection. A connection the browser closed
/// under us (`InvalidStateError`) is forgotten and the transaction retried once on a new one.
pub(super) async fn transaction(begin: impl Fn(&IdbDatabase) -> Result<IdbTransaction, JsValue>) -> Result<IdbTransaction, JsValue> {
    let db = database().await?;
    match begin(&db.db) {
        Err(e) if e.dyn_ref::<web_sys::DomException>().is_some_and(|e| e.name() == "InvalidStateError") => {
            forget_database(db.id);
            begin(&database().await?.db)
        }
        started => started,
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
                .map(watch_database);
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

/// A new connection, which closes itself on `versionchange` and is forgotten on `versionchange` or
/// `close` (see [`DATABASE`]). Not on `error`: what reaches the connection is a request's or
/// transaction's error bubbling up, which leaves it usable; one that can't be used any more gets
/// `close` or fails the next transaction's start.
fn watch_database(db: IdbDatabase) -> Database {
    let id = DATABASE_OPENS.with(|n| {
        n.set(n.get() + 1);
        n.get()
    });
    let versionchange = Closure::<dyn FnMut()>::new({
        let db = db.clone();
        move || {
            db.close();
            forget_database(id);
        }
    });
    let close = Closure::<dyn FnMut()>::new(move || forget_database(id));
    db.set_onversionchange(Some(versionchange.as_ref().unchecked_ref()));
    db.set_onclose(Some(close.as_ref().unchecked_ref()));
    Database { db, id, _events: [versionchange, close] }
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

/// The recovery store's key for board `topic`'s text-record token (never a hex board key).
pub(super) fn record_token_key(topic: &[u8; 32]) -> String {
    format!("record-token-{}", board_key(topic))
}

const TEXT_ACTIVITY_MAGIC: &str = "riftpipe-text-activity-v1";
pub(super) const TEXT_ACTIVITY_RING_CAP: usize = 128;

pub(super) fn text_activity_key(topic: &[u8; 32]) -> String {
    format!("text-activity-{}", board_key(topic))
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct TextActivity {
    pub(super) seq: u64,
    pub(super) ring: Vec<(u64, String)>,
    pub(super) in_flight: std::collections::BTreeSet<String>,
}

impl TextActivity {
    pub(super) fn encode(&self) -> Vec<u8> {
        postcard::to_allocvec(&(TEXT_ACTIVITY_MAGIC, self)).expect("encode text activity")
    }

    pub(super) fn decode(bytes: &[u8]) -> Result<Self, JsValue> {
        let ((magic, activity), rest) = postcard::take_from_bytes::<(&str, TextActivity)>(bytes)
            .map_err(|e| error(&format!("invalid text activity: {e}")))?;
        if magic != TEXT_ACTIVITY_MAGIC
            || !rest.is_empty()
            || activity.ring.len() > TEXT_ACTIVITY_RING_CAP
            || (activity.seq > 0 && activity.ring.is_empty())
            || activity.ring.first().is_some_and(|(s, _)| *s == 0)
            || (!activity.ring.is_empty()
                && (activity.ring.last().map(|(s, _)| *s) != Some(activity.seq)
                    || activity.ring.windows(2).any(|w| w[0].0.checked_add(1) != Some(w[1].0))))
        {
            return Err(error("invalid text activity"));
        }
        Ok(activity)
    }

    pub(super) fn record_event(&mut self, path: &str) -> Result<(), JsValue> {
        let next = self
            .seq
            .checked_add(1)
            .ok_or_else(|| error("text activity counter overflow"))?;
        self.seq = next;
        if self.ring.len() >= TEXT_ACTIVITY_RING_CAP {
            let excess = self.ring.len() + 1 - TEXT_ACTIVITY_RING_CAP;
            self.ring.drain(..excess);
        }
        self.ring.push((next, path.to_owned()));
        Ok(())
    }

    pub(super) fn unchanged_for_path(&self, since_seq: u64, path: &str) -> bool {
        if self.seq < since_seq {
            return false;
        }
        if self.seq == since_seq {
            return true;
        }
        let Ok(needed) = usize::try_from(self.seq - since_seq) else {
            return false;
        };
        if self.ring.len() < needed {
            return false;
        }
        let tail = &self.ring[self.ring.len() - needed..];
        for (i, (s, p)) in tail.iter().enumerate() {
            let Some(expected) = (i as u64).checked_add(1).and_then(|d| since_seq.checked_add(d)) else {
                return false;
            };
            if *s != expected || p == path {
                return false;
            }
        }
        true
    }
}

pub(super) fn decode_state_cursor(
    cursor: JsValue,
    topic: &[u8; 32],
    device: &DeviceId,
) -> Result<Option<RecoveryState>, JsValue> {
    if cursor.is_null() {
        Ok(None)
    } else {
        let bytes: Uint8Array = cursor
            .dyn_into::<IdbCursorWithValue>()?
            .value()?
            .dyn_into()
            .map_err(|_| error("invalid IndexedDB recovery value type"))?;
        Ok(Some(
            RecoveryState::decode(&bytes.to_vec(), topic, device).map_err(|e| error(&e))?,
        ))
    }
}

pub(super) fn decode_activity_cursor(cursor: JsValue) -> Result<TextActivity, JsValue> {
    if cursor.is_null() {
        Ok(TextActivity::default())
    } else {
        let bytes: Uint8Array = cursor
            .dyn_into::<IdbCursorWithValue>()?
            .value()?
            .dyn_into()
            .map_err(|_| error("invalid IndexedDB text activity value type"))?;
        TextActivity::decode(&bytes.to_vec())
    }
}

fn intent_activity_paths(old: Option<&RecoveryState>, new: &RecoveryState) -> Vec<String> {
    let mut changed = Vec::new();
    for (path, intent) in new.text_intents() {
        let prev = old.and_then(|s| s.text_intents().get(path));
        let planned = prev.is_none_or(|p| p.id() != intent.id());
        let staged = matches!(intent.phase(), ProjectionPhase::Staged(_))
            && prev.is_some_and(|p| p.phase() != intent.phase());
        if planned || staged {
            changed.push(path.clone());
        }
    }
    changed
}

thread_local! {
    /// Each board's text-record token as of the recovery-lock hold this tab has on it (absent: not
    /// read yet in this hold). A hold starts with it forgotten ([`RecoveryLock::new`]); in the
    /// hold, only this tab can change the token ([`bump_record_token`] keeps it current).
    pub(super) static HELD_RECORD_TOKENS: RefCell<std::collections::HashMap<[u8; 32], Option<String>>> = RefCell::default();
}

/// Wait for `tx` to commit; `Err` if it aborted.
pub(super) async fn transaction_done(tx: &IdbTransaction) -> Result<(), JsValue> {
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
    tx.set_oncomplete(Some(complete.as_ref().unchecked_ref()));
    tx.set_onabort(Some(abort.as_ref().unchecked_ref()));
    let committed = recv.await;
    tx.set_oncomplete(None);
    tx.set_onabort(None);
    if committed.ok() == Some(true) {
        Ok(())
    } else {
        Err(tx
            .error()
            .map(JsValue::from)
            .unwrap_or_else(|| error("record token transaction aborted")))
    }
}

/// A text-record token change: the token the store held just before (`None`: never set) and the
/// fresh one, read and written in one transaction.
pub(crate) struct RecordTokenChange {
    pub(crate) previous: Option<String>,
    pub(crate) fresh: String,
}

/// Set board `topic`'s text-record token to a fresh value. Every text-record write or removal does
/// this before and after, under the recovery lock, so a tab that read the token in an earlier hold
/// sees a different one and stops trusting the records it already knows.
pub(crate) async fn bump_record_token(topic: &[u8; 32]) -> Result<RecordTokenChange, JsValue> {
    let t = crate::perf::start();
    let bumped = bump_record_token_unmeasured(topic).await;
    crate::perf::measure("recovery:record-token-bump", t);
    HELD_RECORD_TOKENS.with(|held| match &bumped {
        Ok(change) => held.borrow_mut().insert(*topic, Some(change.fresh.clone())),
        // The put may or may not have committed: read the token again.
        Err(_) => held.borrow_mut().remove(topic),
    });
    bumped
}

async fn bump_record_token_unmeasured(topic: &[u8; 32]) -> Result<RecordTokenChange, JsValue> {
    let fresh = board_key(&generate_secret());
    let tx = transaction(strict_write_transaction).await?;
    let store = tx.object_store(BOARDS)?;
    let key: JsValue = record_token_key(topic).into();
    let previous = store.get(&key)?;
    store.put_with_key(&JsValue::from_str(&fresh), &key)?;
    if fail_next_write(topic) {
        let _ = tx.abort();
    }
    transaction_done(&tx).await?;
    Ok(RecordTokenChange { previous: previous.result()?.as_string(), fresh })
}

/// Records `performance.measure(name)` from `start` when dropped (every exit of a scope).
pub(super) struct MeasureOnDrop(pub(super) &'static str, pub(super) Option<f64>);

impl Drop for MeasureOnDrop {
    fn drop(&mut self) {
        crate::perf::measure(self.0, self.1);
    }
}

impl RecoveryLock {
    /// Board's text-record token as of this hold (`None` before any record write set one). Read from
    /// IndexedDB once per hold: no other tab can change it while this one holds the lock.
    pub(crate) async fn record_token(&self) -> Result<Option<String>, JsValue> {
        if let Some(token) = HELD_RECORD_TOKENS.with(|held| held.borrow().get(&self.topic).cloned()) {
            return Ok(token);
        }
        #[cfg(test)]
        RECORD_TOKEN_READS.with(|n| *n.borrow_mut().entry(self.topic).or_default() += 1);
        let t = crate::perf::start();
        let token = self.record_token_unmeasured().await;
        crate::perf::measure("recovery:record-token", t);
        let token = token?;
        HELD_RECORD_TOKENS.with(|held| held.borrow_mut().insert(self.topic, token.clone()));
        Ok(token)
    }

    async fn record_token_unmeasured(&self) -> Result<Option<String>, JsValue> {
        let tx = transaction(|db| db.transaction_with_str(BOARDS)).await?;
        let request = tx.object_store(BOARDS)?.get(&record_token_key(&self.topic).into())?;
        transaction_done(&tx).await?;
        Ok(request.result()?.as_string())
    }

    pub(crate) async fn load(&self, device: DeviceId) -> Lookup<RecoveryState> {
        if let Some(state) = self.held_state(device) {
            crate::perf::measure("recovery:held-read", crate::perf::start());
            return state.map_or(Lookup::Missing, Lookup::Found);
        }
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

    pub(super) async fn access<T: 'static>(
        &self,
        device: DeviceId,
        write: bool,
        change: impl FnOnce(Option<RecoveryState>) -> Result<(Option<RecoveryState>, T), JsValue>
            + 'static,
    ) -> Result<(Option<RecoveryState>, T), JsValue> {
        #[cfg(test)]
        IDB_ACCESSES.with(|n| *n.borrow_mut().entry(self.topic).or_default() += 1);
        let t = crate::perf::start();
        let accessed = self.access_unmeasured(device, write, change).await;
        crate::perf::measure(if write { "recovery:idb-write" } else { "recovery:idb-read" }, t);
        // A write that returns no state put nothing, and its closure consumed what it read.
        self.held.borrow_mut().state = match &accessed {
            Ok((state, _)) if !write || state.is_some() => Some((device, state.clone())),
            _ => None,
        };
        accessed
    }

    async fn access_unmeasured<T: 'static>(
        &self,
        device: DeviceId,
        write: bool,
        change: impl FnOnce(Option<RecoveryState>) -> Result<(Option<RecoveryState>, T), JsValue>
            + 'static,
    ) -> Result<(Option<RecoveryState>, T), JsValue> {
        let tx = if write {
            transaction(strict_write_transaction).await?
        } else {
            transaction(|db| db.transaction_with_str(BOARDS)).await?
        };
        let store = tx.object_store(BOARDS)?;
        let topic = self.topic;
        let key: JsValue = board_key(&topic).into();
        // A cursor distinguishes absence from a present but malformed JS undefined value.
        let state_req = store.open_cursor_with_range(&key)?;
        let activity_key: JsValue = text_activity_key(&topic).into();
        let activity_req = write
            .then(|| store.open_cursor_with_range(&activity_key))
            .transpose()?;
        let result = Rc::new(RefCell::new(None));
        let read = Closure::once({
            let (tx, result, state_req, activity_req, activity_key) = (
                tx.clone(),
                result.clone(),
                state_req.clone(),
                activity_req.clone(),
                activity_key.clone(),
            );
            move || {
                let evaluated: Result<_, JsValue> = (|| {
                    let old = decode_state_cursor(state_req.result()?, &topic, &device)?;
                    let old_snapshot = old.clone();
                    let mut output = change(old)?;
                    if let (true, Some(state)) = (write, output.0.as_ref()) {
                        let bytes = state.encode();
                        let stored =
                            RecoveryState::decode(&bytes, &topic, &device).map_err(|e| error(&e))?;
                        store.put_with_key(&Uint8Array::from(bytes.as_slice()), &key)?;
                        let changed = intent_activity_paths(old_snapshot.as_ref(), state);
                        if !changed.is_empty() {
                            let activity_req = activity_req
                                .as_ref()
                                .expect("write tx opens activity cursor");
                            let mut activity = decode_activity_cursor(activity_req.result()?)?;
                            for p in &changed {
                                activity.record_event(p)?;
                            }
                            store.put_with_key(
                                &Uint8Array::from(activity.encode().as_slice()),
                                &activity_key,
                            )?;
                        }
                        output.0 = Some(stored);
                    }
                    Ok(output)
                })();
                let wrote = write && evaluated.as_ref().is_ok_and(|(state, _)| state.is_some());
                let failed = evaluated.is_err();
                result.replace(Some(evaluated));
                if failed || (wrote && fail_next_write(&topic)) {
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
        let trigger_req = activity_req.as_ref().unwrap_or(&state_req);
        trigger_req.set_onsuccess(Some(read.as_ref().unchecked_ref()));
        tx.set_oncomplete(Some(complete.as_ref().unchecked_ref()));
        tx.set_onabort(Some(abort.as_ref().unchecked_ref()));
        let completed = recv.await;
        trigger_req.set_onsuccess(None);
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

    pub(super) async fn read_text_activity(&self) -> Result<TextActivity, JsValue> {
        let tx = transaction(|db| db.transaction_with_str(BOARDS)).await?;
        let store = tx.object_store(BOARDS)?;
        let key: JsValue = text_activity_key(&self.topic).into();
        let request = store.open_cursor_with_range(&key)?;
        transaction_done(&tx).await?;
        decode_activity_cursor(request.result()?)
    }

    pub(super) async fn mutate_text_activity(
        &self,
        mutate: impl FnOnce(&mut TextActivity) -> Result<(), JsValue> + 'static,
    ) -> Result<(), JsValue> {
        let tx = transaction(strict_write_transaction).await?;
        let store = tx.object_store(BOARDS)?;
        let topic = self.topic;
        let key: JsValue = text_activity_key(&topic).into();
        let request = store.open_cursor_with_range(&key)?;
        let result = Rc::new(RefCell::new(None));
        let read = Closure::once({
            let (tx, result, request, key) =
                (tx.clone(), result.clone(), request.clone(), key.clone());
            move || {
                let evaluated: Result<(), JsValue> = (|| {
                    let mut activity = decode_activity_cursor(request.result()?)?;
                    mutate(&mut activity)?;
                    store.put_with_key(&Uint8Array::from(activity.encode().as_slice()), &key)?;
                    Ok(())
                })();
                let failed = evaluated.is_err();
                result.replace(Some(evaluated));
                if failed || fail_next_write(&topic) {
                    let _ = tx.abort();
                }
            }
        });
        request.set_onsuccess(Some(read.as_ref().unchecked_ref()));
        let done = transaction_done(&tx).await;
        request.set_onsuccess(None);
        let result = result.borrow_mut().take().transpose()?;
        done?;
        result.ok_or_else(|| error("no text activity transaction result"))
    }

    pub(crate) async fn with_direct_text_write<T>(
        &self,
        path: &str,
        op: impl Future<Output = Result<T, JsValue>>,
    ) -> Result<T, JsValue> {
        if !valid_text_path(path) {
            return Err(error("invalid recovery text path"));
        }
        self.mutate_text_activity({
            let p = path.to_owned();
            move |a| {
                a.record_event(&p)?;
                a.in_flight.insert(p);
                Ok(())
            }
        })
        .await?;
        let outcome = op.await;
        let ended = self
            .mutate_text_activity({
                let p = path.to_owned();
                move |a| {
                    a.in_flight.remove(&p);
                    a.record_event(&p)?;
                    Ok(())
                }
            })
            .await;
        match (outcome, ended) {
            (Ok(v), Ok(())) => Ok(v),
            (Ok(_), Err(e)) => Err(e),
            (Err(e), Ok(())) => Err(e),
            (Err(e), Err(end_err)) => {
                web_sys::console::warn_1(
                    &format!(
                        "riftpipe: failed to clear direct text write marker for {path}: {}",
                        describe_error(&end_err)
                    )
                    .into(),
                );
                Err(e)
            }
        }
    }

    pub(crate) async fn clear_stale_in_flight(&self) -> Result<(), JsValue> {
        let current = self.read_text_activity().await?;
        if current.in_flight.is_empty() {
            return Ok(());
        }
        self.mutate_text_activity(|a| {
            let stale: Vec<String> = a.in_flight.iter().cloned().collect();
            a.in_flight.clear();
            for p in stale {
                a.record_event(&p)?;
            }
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
thread_local! {
    static FAIL_NEXT_WRITE: RefCell<Option<[u8; 32]>> = const { RefCell::new(None) };
    pub(super) static IDB_ACCESSES: RefCell<std::collections::HashMap<[u8; 32], usize>> = RefCell::default();
    static RECORD_TOKEN_READS: RefCell<std::collections::HashMap<[u8; 32], usize>> = RefCell::default();
}

/// How many times this tab has read board `topic`'s record token from IndexedDB.
#[cfg(test)]
pub(crate) fn record_token_reads(topic: &[u8; 32]) -> usize {
    RECORD_TOKEN_READS.with(|n| n.borrow().get(topic).copied().unwrap_or(0))
}

/// How many IndexedDB connections this tab has opened.
#[cfg(test)]
pub(super) fn database_opens() -> u64 {
    DATABASE_OPENS.with(|n| n.get())
}

/// Put `value` at `key` in the recovery store as a sibling tab does: on its own connection, with
/// nothing in this tab told.
#[cfg(test)]
pub(super) async fn put_as_sibling(key: &str, value: &JsValue) -> Result<(), JsValue> {
    let sibling = open_database().await?;
    let tx = strict_write_transaction(&sibling.db)?;
    tx.object_store(BOARDS)?.put_with_key(value, &key.into())?;
    transaction_done(&tx).await
}

/// Store `state` as board `topic`'s ledger as a sibling tab does (see [`put_as_sibling`]).
#[cfg(test)]
pub(crate) async fn put_ledger_as_sibling(topic: &[u8; 32], state: &RecoveryState) -> Result<(), JsValue> {
    put_as_sibling(&board_key(topic), &Uint8Array::from(state.encode().as_slice())).await
}

/// Store bytes that aren't a ledger as board `topic`'s, as a sibling tab does.
#[cfg(test)]
pub(crate) async fn put_unreadable_ledger_as_sibling(topic: &[u8; 32]) -> Result<(), JsValue> {
    put_as_sibling(&board_key(topic), &Uint8Array::from(&b"not a ledger"[..])).await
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
