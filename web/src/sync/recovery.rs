//! Checked IndexedDB state, serialized with the OPFS recovery operations for one board.

use std::{cell::RefCell, future::Future, rc::Rc};

use futures_channel::oneshot;
use js_sys::{Function, Promise, Reflect, Uint8Array};
use riftpipe_core::{
    security::identity::DeviceId,
    sync::recovery::{Lookup, RecoveryState, RECOVERY_MAGIC},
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

pub(crate) fn late_lock_name(topic: &[u8; 32]) -> String {
    format!("riftpipe-late-{}", board_key(topic))
}

pub(crate) fn v2_lock_name(topic: &[u8; 32]) -> String {
    format!("riftpipe-v2-{}", board_key(topic))
}

/// Returns `true` if any tab holds or is queued for `topic`'s late or recovery lock without
/// holding a shared `riftpipe-v2-<topic>` lock, or if `locks.query()` cannot be inspected
/// (failing closed).
pub(crate) async fn older_build_present(topic: &[u8; 32]) -> bool {
    let Ok(locks) = navigator_locks() else {
        return true;
    };
    older_build_present_in(&locks, topic).await
}

/// [`older_build_present`] against a provided `navigator.locks` handle.
pub(crate) async fn older_build_present_in(locks: &JsValue, topic: &[u8; 32]) -> bool {
    let Ok(query_val) = Reflect::get(locks, &"query".into()) else {
        return true;
    };
    let Ok(query) = query_val.dyn_into::<Function>() else {
        return true;
    };
    let Ok(promise) = query.call0(locks) else {
        return true;
    };
    let Ok(snapshot) = JsFuture::from(Promise::resolve(&promise)).await else {
        return true;
    };
    let (Ok(held_val), Ok(pending_val)) = (
        Reflect::get(&snapshot, &"held".into()),
        Reflect::get(&snapshot, &"pending".into()),
    ) else {
        return true;
    };
    if !js_sys::Array::is_array(&held_val) || !js_sys::Array::is_array(&pending_val) {
        return true;
    }
    let held: js_sys::Array = held_val.unchecked_into();
    let pending: js_sys::Array = pending_val.unchecked_into();
    let v2 = v2_lock_name(topic);
    let late = late_lock_name(topic);
    let recovery = lock_name(topic);

    let mut v2_clients = std::collections::HashSet::new();
    for entry in held.iter() {
        let name = Reflect::get(&entry, &"name".into())
            .ok()
            .and_then(|v| v.as_string());
        let mode = Reflect::get(&entry, &"mode".into())
            .ok()
            .and_then(|v| v.as_string());
        let client_id = Reflect::get(&entry, &"clientId".into())
            .ok()
            .and_then(|v| v.as_string());
        if name.as_deref() == Some(v2.as_str()) && mode.as_deref() == Some("shared") {
            if let Some(id) = client_id.filter(|id| !id.is_empty()) {
                v2_clients.insert(id);
            }
        }
    }

    for entry in held.iter().chain(pending.iter()) {
        let Ok(name_val) = Reflect::get(&entry, &"name".into()) else {
            return true;
        };
        let Some(name) = name_val.as_string() else {
            return true;
        };
        if name == late || name == recovery {
            let Ok(client_val) = Reflect::get(&entry, &"clientId".into()) else {
                return true;
            };
            let Some(client_id) = client_val.as_string().filter(|id| !id.is_empty()) else {
                return true;
            };
            if !v2_clients.contains(&client_id) {
                return true;
            }
        }
    }
    false
}

pub(crate) struct RecoveryLock {
    topic: [u8; 32],
    /// What this hold has already read from IndexedDB. Every write to the recovery store runs
    /// under this cross-tab lock, so nothing else can change the store while the lock is held.
    held: RefCell<HeldStore>,
}

#[derive(Default)]
struct HeldStore {
    /// The ledger for one device as of this hold's last read or committed write (`None` when absent).
    state: Option<(DeviceId, Option<RecoveryState>)>,
}

impl RecoveryLock {
    fn new(topic: [u8; 32]) -> Self {
        HELD_RECORD_TOKENS.with(|held| held.borrow_mut().remove(&topic));
        Self {
            topic,
            held: RefCell::default(),
        }
    }

    fn held_state(&self, device: DeviceId) -> Option<Option<RecoveryState>> {
        match &self.held.borrow().state {
            Some((held, state)) if *held == device => Some(state.clone()),
            _ => None,
        }
    }
}

impl Drop for RecoveryLock {
    /// Keeps [`HELD_RECORD_TOKENS`] to holds in progress. Forgetting a token is always safe: the
    /// next use reads it again.
    fn drop(&mut self) {
        HELD_RECORD_TOKENS.with(|held| held.borrow_mut().remove(&self.topic));
    }
}

/// The callback returns the operation's promise itself, not a signal that the lock was acquired.
/// Even if the awaiting caller goes away, the operation owns its lock until it settles.
pub(crate) async fn with_recovery_lock<T, F, Fut>(topic: [u8; 32], f: F) -> Result<T, JsValue>
where
    T: 'static,
    F: FnOnce(RecoveryLock) -> Fut + 'static,
    Fut: Future<Output = Result<T, JsValue>> + 'static,
{
    with_recovery_lock_in(navigator_locks()?, topic, f).await
}

fn navigator_locks() -> Result<JsValue, JsValue> {
    let window = web_sys::window().ok_or_else(|| error("no window"))?;
    Reflect::get(&window.navigator(), &"locks".into())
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
    let options = js_sys::Object::new();
    Reflect::set(&options, &"mode".into(), &"shared".into())?;
    let result = Rc::new(RefCell::new(None));
    let v2_callback = Closure::once_into_js({
        let locks = locks.clone();
        let request = request.clone();
        let result = result.clone();
        move |v2_lock: JsValue| -> Promise {
            future_to_promise(async move {
                if v2_lock.is_null() || v2_lock.is_undefined() {
                    return Err(error("v2 lock was not granted"));
                }
                let callback = Closure::once_into_js({
                    let result = result.clone();
                    move |lock: JsValue| -> Promise {
                        future_to_promise(async move {
                            if lock.is_null() || lock.is_undefined() {
                                return Err(error("recovery lock was not granted"));
                            }
                            result.replace(Some(f(RecoveryLock::new(topic)).await?));
                            Ok(JsValue::UNDEFINED)
                        })
                    }
                });
                let inner = request.call2(&locks, &lock_name(&topic).into(), &callback)?;
                JsFuture::from(Promise::resolve(&inner)).await?;
                Ok(JsValue::UNDEFINED)
            })
        }
    });
    let promise = request.call3(&locks, &v2_lock_name(&topic).into(), &options, &v2_callback)?;
    // A same-origin iframe may return a promise from a different JS realm.
    JsFuture::from(Promise::resolve(&promise)).await?;
    let value = result.borrow_mut().take();
    value.ok_or_else(|| error("recovery lock completed without running the operation"))
}

/// An open connection to the recovery database, closed when dropped.
struct Database {
    db: IdbDatabase,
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
    static DATABASE: RefCell<Option<Rc<Database>>> = const { RefCell::new(None) };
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
async fn transaction(begin: impl Fn(&IdbDatabase) -> Result<IdbTransaction, JsValue>) -> Result<IdbTransaction, JsValue> {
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
fn record_token_key(topic: &[u8; 32]) -> String {
    format!("record-token-{}", board_key(topic))
}

const TEXT_ACTIVITY_MAGIC: &str = "riftpipe-text-activity-v1";
const TEXT_ACTIVITY_RING_CAP: usize = 128;

fn text_activity_key(topic: &[u8; 32]) -> String {
    format!("text-activity-{}", board_key(topic))
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct TextActivity {
    seq: u64,
    ring: Vec<(u64, String)>,
    in_flight: std::collections::BTreeSet<String>,
}

impl TextActivity {
    fn encode(&self) -> Vec<u8> {
        postcard::to_allocvec(&(TEXT_ACTIVITY_MAGIC, self)).expect("encode text activity")
    }

    fn decode(bytes: &[u8]) -> Result<Self, JsValue> {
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

    fn record_event(&mut self, path: &str) -> Result<(), JsValue> {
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

    fn unchanged_for_path(&self, since_seq: u64, path: &str) -> bool {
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

fn decode_state_cursor(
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

fn decode_activity_cursor(cursor: JsValue) -> Result<TextActivity, JsValue> {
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
    static HELD_RECORD_TOKENS: RefCell<std::collections::HashMap<[u8; 32], Option<String>>> = RefCell::default();
}

/// Wait for `tx` to commit; `Err` if it aborted.
async fn transaction_done(tx: &IdbTransaction) -> Result<(), JsValue> {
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
struct MeasureOnDrop(&'static str, Option<f64>);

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

    async fn access<T: 'static>(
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

    async fn read_text_activity(&self) -> Result<TextActivity, JsValue> {
        let tx = transaction(|db| db.transaction_with_str(BOARDS)).await?;
        let store = tx.object_store(BOARDS)?;
        let key: JsValue = text_activity_key(&self.topic).into();
        let request = store.open_cursor_with_range(&key)?;
        transaction_done(&tx).await?;
        decode_activity_cursor(request.result()?)
    }

    async fn mutate_text_activity(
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

use crate::storage::opfs;
use riftpipe_core::{
    security::crypto::generate_secret,
    sync::recovery::{
        next_text_effect, record_proves_intent, stage_text, valid_text_path, DraftTextInput,
        ProducerBase, Projection, ProjectionPhase, ProjectionWitness, ReadyAck, ReadyFence,
        RebirthCounter, TextDraft, TextEffect, TextIntent, VisibleAck, VisibleBase,
    },
    sync::{Change, DurableKind, DurablePath, SyncMsg, Syncer},
};

pub(crate) type SessionRebirths = Rc<RefCell<RebirthCounter>>;

pub(crate) enum TextInput {
    Admitted {
        message: SyncMsg,
        defer_conflicts: bool,
        resync_cache: Option<Rc<RefCell<Syncer>>>,
    },
    Save(String),
    Remove,
    Scan,
    Retry,
}

pub(crate) enum TextOutcome {
    Committed {
        record: DurablePath,
        notify: Option<Change>,
        resync: bool,
        observe_again: bool,
    },
    NoChange {
        record: Option<DurablePath>,
        resync_for_record: Option<Box<Syncer>>,
        replies: Vec<SyncMsg>,
        saved: bool,
        pending: bool,
    },
    AwaitingCompensator,
    Blocked(String),
}

pub(crate) const AWAITING_COMPENSATOR: &str = "Text recovery is waiting for the tab handling a device removal.";

fn new_id() -> [u8; 16] {
    generate_secret()[..16].try_into().expect("16-byte ID")
}

fn observed_text(observed: Lookup<String>) -> Result<Option<String>, JsValue> {
    match observed {
        Lookup::Found(s) => Ok(Some(s)),
        Lookup::Missing => Ok(None),
        Lookup::Unreadable(e) => Err(error(&e)),
    }
}

fn standalone_restore(record: &DurablePath) -> bool {
    // The executor only uses this after core validated the record or journal.
    matches!(&record.kind, DurableKind::TextReborn { ops, .. } if ops.is_empty())
}

fn checked_record(record: Lookup<DurablePath>) -> Result<Option<DurablePath>, JsValue> {
    match record {
        Lookup::Found(record) => Ok(Some(record)),
        Lookup::Missing => Ok(None),
        Lookup::Unreadable(e) => Err(error(&e)),
    }
}

impl RecoveryLock {
    pub(crate) async fn load_or_new(&self, device: DeviceId) -> Result<RecoveryState, JsValue> {
        match self.load(device).await {
            Lookup::Found(s) => Ok(s),
            Lookup::Missing => Ok(RecoveryState::new(self.topic, device)),
            Lookup::Unreadable(e) => Err(error(&e)),
        }
    }

    pub(crate) async fn resume_text_locked(
        &self,
        device: DeviceId,
        writer: &str,
        path: &str,
        input: TextInput,
        lease: bool,
        rebirths: &SessionRebirths,
    ) -> TextOutcome {
        self.run_text(device, writer, path, input, lease, rebirths)
            .await
            .unwrap_or_else(|e| TextOutcome::Blocked(describe_error(&e)))
    }

    async fn run_text(
        &self,
        device: DeviceId,
        writer: &str,
        path: &str,
        input: TextInput,
        lease: bool,
        rebirths: &SessionRebirths,
    ) -> Result<TextOutcome, JsValue> {
        if !valid_text_path(path) {
            return Err(error("invalid recovery text path"));
        }
        let state = self.load_or_new(device).await?;
        if let Some(intent) = state.text_intents().get(path) {
            let local = matches!(input, TextInput::Save(_) | TextInput::Remove);
            if local && !standalone_restore(intent.initial()) {
                let base = self.fence_producer(device, path, intent).await?;
                return match input {
                    TextInput::Save(text) => {
                        let observed =
                            observed_text(opfs::read_text_path_checked(&self.topic, path).await)?;
                        if base == VisibleBase::Missing || observed.is_none() {
                            return Err(error("recovery file is not installed yet"));
                        }
                        opfs::write_text_path_checked(&self.topic, path, &text).await?;
                        Ok(pending_save(true))
                    }
                    TextInput::Remove => {
                        self.record_pending_remove(device, writer, path, lease, rebirths)
                            .await
                    }
                    _ => unreachable!("fenced producer"),
                };
            }
            if let Some(mut committed) = self
                .resume_intent(device, writer, path, Some(lease), rebirths, None)
                .await?
            {
                if let TextOutcome::Committed { resync, .. } = &mut committed {
                    if local {
                        return Box::pin(self.run_text(device, writer, path, input, lease, rebirths))
                            .await;
                    }
                    *resync = true;
                }
                return Ok(committed);
            }
        }
        // Neither read depends on the other: both files are only written under this lock.
        let (record, observed) = futures_util::future::join(
            opfs::read_record_checked(&self.topic, path),
            opfs::read_text_path_checked(&self.topic, path),
        )
        .await;
        let record = checked_record(record)?;
        let observed = observed_text(observed)?;
        let mut scratch = Syncer::new(writer);
        scratch.set_defer_conflicts(matches!(
            input,
            TextInput::Admitted {
                defer_conflicts: true,
                ..
            }
        ));
        if let Some(record) = &record {
            scratch.import_committed_text(record).map_err(error)?;
        }
        let mut base = scratch.committed_text_base(path);
        if record.as_ref().is_none_or(standalone_restore) && observed.as_deref() == Some("") {
            base = VisibleBase::EmptyUntracked;
        }
        let projected = match scratch.current_path_write(path).change {
            Some(Change::Write { bytes, .. }) => {
                Some(String::from_utf8(bytes).map_err(|e| error(&e.to_string()))?)
            }
            _ if base == VisibleBase::EmptyUntracked => Some(String::new()),
            _ => None,
        };
        // A detached scan imports offline saves before a new peer delta can choose a base.
        // An empty file beside a tomb is not an admissible save. Restore can still
        // resolve the tomb without projecting; its Finish will reobserve the file.
        let restore_over_empty_tomb = observed.as_deref() == Some("")
            && scratch.is_tombstoned(path)
            && matches!(
                input,
                TextInput::Admitted {
                    message: SyncMsg::Restore { .. },
                    ..
                }
            );
        let plan = if observed != projected && !restore_over_empty_tomb {
            let draft = match &observed {
                Some(s) => DraftTextInput::SavedSnapshot(s),
                None => DraftTextInput::SavedDelete,
            };
            self.plan_text(
                device,
                writer,
                path,
                &mut scratch,
                record.as_ref(),
                base.clone(),
                draft,
                &state,
                lease,
                None,
                rebirths,
            )
            .await?
        } else {
            None
        };
        if let Some(mut outcome) = plan {
            match input {
                TextInput::Save(_) | TextInput::Remove => {
                    // Observe the app edit again at the installed checkout from that scan.
                    return Box::pin(self.run_text(device, writer, path, input, lease, rebirths))
                        .await;
                }
                TextInput::Admitted { .. } => {
                    if let TextOutcome::Committed { resync, .. } = &mut outcome {
                        *resync = true;
                    }
                    return Ok(outcome);
                }
                TextInput::Scan | TextInput::Retry => return Ok(outcome),
            }
        }
        let saved = matches!(input, TextInput::Save(_));
        let resync_cache = match &input {
            TextInput::Admitted { resync_cache, .. } => resync_cache.clone(),
            _ => None,
        };
        let snapshot;
        let draft = match input {
            TextInput::Admitted { message, .. } => DraftTextInput::Admitted(message),
            TextInput::Save(text) => {
                snapshot = text;
                DraftTextInput::LocalSnapshot(&snapshot)
            }
            TextInput::Remove => DraftTextInput::LocalDelete,
            TextInput::Scan | TextInput::Retry => DraftTextInput::StartupScan,
        };
        Ok(self
            .plan_text(
                device,
                writer,
                path,
                &mut scratch,
                record.as_ref(),
                base,
                draft,
                &state,
                lease,
                resync_cache,
                rebirths,
            )
            .await?
            .unwrap_or_else(|| no_change(record, saved)))
    }

    // Recovery decision inputs, each used on its own below; a params struct would
    // not make the recovery logic clearer and risks drifting from its callers.
    #[allow(clippy::too_many_arguments)]
    async fn plan_text(
        &self,
        device: DeviceId,
        writer: &str,
        path: &str,
        scratch: &mut Syncer,
        record: Option<&DurablePath>,
        base: VisibleBase,
        draft: DraftTextInput<'_>,
        state: &RecoveryState,
        lease: bool,
        resync_cache: Option<Rc<RefCell<Syncer>>>,
        rebirths: &SessionRebirths,
    ) -> Result<Option<TextOutcome>, JsValue> {
        let planned = if let Some(cache) = &resync_cache {
            let cache = cache.borrow();
            if scratch.durable(path) == cache.durable(path) {
                scratch.copy_text_resync(path, &cache);
            }
            scratch.draft_text_with_resync(
                path,
                base,
                draft,
                state.cuts(),
                lease,
                new_id(),
                &mut rebirths.borrow_mut(),
            )
        } else {
            scratch.draft_text(
                path,
                base,
                draft,
                state.cuts(),
                lease,
                new_id(),
                &mut rebirths.borrow_mut(),
            )
        };
        match planned.map_err(|e| error(&e))? {
            TextDraft::Planned(intent) => {
                self.update(device, move |s| s.plan(*intent).map_err(error))
                    .await?;
                checkpoint(self.topic, path, TextBarrier::Planned)?;
                // The intent was planned on `record`: no record was written since it was read.
                let record_read = record.map_or(Lookup::Missing, |r| Lookup::Found(r.clone()));
                self.resume_intent(device, writer, path, None, rebirths, Some(record_read))
                    .await
            }
            TextDraft::Unchanged { replies } if resync_cache.is_some() || !replies.is_empty() => {
                let resync_for_record = resync_cache.map(|_| {
                    let mut progress = Box::new(Syncer::new(writer));
                    progress.copy_text_resync(path, scratch);
                    progress
                });
                Ok(Some(TextOutcome::NoChange {
                    record: scratch.durable(path),
                    resync_for_record,
                    replies,
                    saved: false,
                    pending: false,
                }))
            }
            TextDraft::Unchanged { .. } => Ok(None),
            TextDraft::CreateUntrackedEmpty => {
                self.with_direct_text_write(path, opfs::write_text_path_checked(&self.topic, path, ""))
                    .await?;
                Ok(Some(no_change(scratch.durable(path), true)))
            }
            TextDraft::RemoveUntrackedEmpty => {
                let removed = self
                    .with_direct_text_write(path, opfs::remove_text_path_checked(&self.topic, path))
                    .await?;
                Ok(Some(no_change(scratch.durable(path), removed)))
            }
        }
    }

    async fn fence_producer(
        &self,
        device: DeviceId,
        path: &str,
        intent: &TextIntent,
    ) -> Result<VisibleBase, JsValue> {
        let record = checked_record(opfs::read_record_checked(&self.topic, path).await)?;
        match intent.phase() {
            ProjectionPhase::Planned { previous } => Ok(previous
                .as_ref()
                .map_or(intent.initial_visible(), |p| p.before())
                .clone()),
            ProjectionPhase::Staged(p) => Ok(p.before().clone()),
            ProjectionPhase::Visible(p) => {
                if !record
                    .as_ref()
                    .is_some_and(|rec| record_proves_intent(rec, intent, p))
                {
                    return Err(error("installed record failed producer verification"));
                }
                Ok(p.after().clone())
            }
            ProjectionPhase::Ready { projection: p, .. } => {
                let record =
                    record.ok_or_else(|| error("Ready record missing during producer fence"))?;
                let id = intent.id();
                let rev = p.id();
                for _ in 0..2 {
                    let observed = opfs::read_text_path_checked(&self.topic, path).await;
                    let (path_owned, record) = (path.to_owned(), record.clone());
                    let base = self
                        .update(device, move |s| {
                            s.normalize_for_producer(&path_owned, id, rev, &record, &observed)
                                .map_err(|e| error(&e))
                        })
                        .await?;
                    match base {
                        ProducerBase::Before => {
                            checkpoint(self.topic, path, TextBarrier::ProducerFence)?;
                            return Ok(p.before().clone());
                        }
                        ProducerBase::After => {
                            checkpoint(self.topic, path, TextBarrier::ProducerFence)?;
                            return Ok(p.after().clone());
                        }
                        ProducerBase::IncompleteCreate => {
                            opfs::remove_text_path_checked(&self.topic, path).await?;
                        }
                    }
                }
                Err(error("could not clear incomplete recovery file"))
            }
        }
    }

    async fn record_pending_remove(
        &self,
        device: DeviceId,
        writer: &str,
        path: &str,
        lease: bool,
        rebirths: &SessionRebirths,
    ) -> Result<TextOutcome, JsValue> {
        let state = self.load_or_new(device).await?;
        let intent = state
            .text_intents()
            .get(path)
            .ok_or_else(|| error("missing fenced removal intent"))?;
        match intent.phase() {
            ProjectionPhase::Visible(_) => {
                // Finish the installed checkout first. A new intent then owns the removal.
                if let Some(TextOutcome::AwaitingCompensator) = self
                    .resume_intent(device, writer, path, Some(lease), rebirths, None)
                    .await?
                {
                    return Ok(TextOutcome::AwaitingCompensator);
                }
                return Box::pin(self.run_text(device, writer, path, TextInput::Remove, lease, rebirths)).await;
            }
            ProjectionPhase::Planned { .. } | ProjectionPhase::Staged(_) => {}
            ProjectionPhase::Ready { .. } => return Err(error("removal was not fenced")),
        }
        let observed = observed_text(opfs::read_text_path_checked(&self.topic, path).await)?;
        let removed = if observed.is_some() {
            opfs::remove_text_path_checked(&self.topic, path).await?
        } else {
            false
        };
        let staged =
            stage_text(intent, Lookup::Missing, new_id(), writer).map_err(|e| error(&e))?;
        let id = intent.id();
        let path = path.to_owned();
        self.update(device, move |s| s.stage(&path, id, staged).map_err(error))
            .await?;
        Ok(pending_save(removed))
    }

    async fn resume_intent(
        &self,
        device: DeviceId,
        writer: &str,
        path: &str,
        redo_lease: Option<bool>,
        rebirths: &SessionRebirths,
        record_read: Option<Lookup<DurablePath>>,
    ) -> Result<Option<TextOutcome>, JsValue> {
        // The path's record: `record_read` (what OPFS held earlier in this hold), else read once there
        // is an intent, then carried from one transition to the next. It stays what OPFS holds: the
        // recovery lock keeps every other tab from writing a record until this hold ends, and the only
        // record write here is `WriteRecord`, which carries the record it wrote.
        let mut carried = record_read;
        for _ in 0..16 {
            let step = crate::perf::start();
            let state = self.load_or_new(device).await?;
            let Some(intent) = state.text_intents().get(path) else {
                return Ok(None);
            };
            if carried.is_none() {
                carried = Some(opfs::read_record_checked(&self.topic, path).await);
            }
            let record = carried.as_ref().expect("record read above");
            let mut written = None;
            let witness = if let (
                ProjectionPhase::Ready {
                    projection,
                    native_parent: None,
                },
                Lookup::Found(rec),
            ) = (intent.phase(), record)
            {
                if record_proves_intent(rec, intent, projection) {
                    Some(self.observe_ready(path, intent, projection).await?)
                } else {
                    None
                }
            } else {
                None
            };
            let mut effect = next_text_effect(Some(intent), record.clone(), witness, None);
            let id = intent.id();
            let projection = || {
                intent
                    .phase()
                    .projection()
                    .ok_or_else(|| error("no staged text revision"))
            };
            let found =
                || checked_record(record.clone())?.ok_or_else(|| error("no checked text record"));
            let fence = ReadyFence::new(self);
            let mut checked_before = None;
            if effect == TextEffect::CheckBefore {
                checked_before = Some(opfs::read_text_path_checked(&self.topic, path).await);
                effect = next_text_effect(
                    Some(intent),
                    record.clone(),
                    witness,
                    checked_before.as_ref().map(|observed| (observed, &fence)),
                );
            }
            let path_owned = path.to_owned();
            crate::perf::measure("recovery:effect-inputs", step);
            let step = crate::perf::start();
            let span = match &effect {
                TextEffect::Stage => "recovery:effect:stage",
                TextEffect::WriteRecord => "recovery:effect:write-record",
                TextEffect::MarkReady(_) => "recovery:effect:mark-ready",
                TextEffect::Project => "recovery:effect:project",
                TextEffect::MarkVisible => "recovery:effect:mark-visible",
                TextEffect::Finish => "recovery:effect:finish",
                _ => "recovery:effect:other",
            };
            let _measure = MeasureOnDrop(span, step);
            match effect {
                TextEffect::Stage => {
                    let observed = match checked_before {
                        Some(observed) => observed,
                        None => opfs::read_text_path_checked(&self.topic, path).await,
                    };
                    let staged =
                        stage_text(intent, observed, new_id(), writer).map_err(|e| error(&e))?;
                    self.update(device, move |s| {
                        s.stage(&path_owned, id, staged).map_err(error)
                    })
                    .await?;
                    checkpoint(self.topic, path, TextBarrier::Staged)?;
                }
                TextEffect::WriteRecord => {
                    let candidate = projection()?.candidate();
                    opfs::write_record_checked(&self.topic, candidate).await?;
                    written = Some(candidate.clone());
                    checkpoint(self.topic, path, TextBarrier::Record)?;
                }
                TextEffect::CheckBefore => return Err(error("missing checked before observation")),
                TextEffect::MarkReady(before) => {
                    let rev = projection()?.id();
                    let record = found()?;
                    self.update(device, move |s| {
                        s.ready(
                            &path_owned,
                            id,
                            rev,
                            ReadyAck {
                                record: &record,
                                native_parent: None,
                                before,
                            },
                        )
                        .map_err(error)
                    })
                    .await?;
                    checkpoint(self.topic, path, TextBarrier::Ready)?;
                }
                TextEffect::Project => {
                    let p = projection()?;
                    let after = intent.checkout(p.after(), p.candidate()).map_err(error)?;
                    match after {
                        Some(text) => {
                            opfs::write_text_path_checked(&self.topic, path, &text).await?
                        }
                        None => {
                            opfs::remove_text_path_checked(&self.topic, path).await?;
                        }
                    }
                    checkpoint(self.topic, path, TextBarrier::Project)?;
                }
                TextEffect::MarkVisible => {
                    let rev = projection()?.id();
                    let record = found()?;
                    self.update(device, move |s| {
                        s.visible(
                            &path_owned,
                            id,
                            rev,
                            VisibleAck {
                                record: &record,
                                witness: ProjectionWitness::Installed,
                            },
                        )
                        .map_err(error)
                    })
                    .await?;
                    checkpoint(self.topic, path, TextBarrier::Visible)?;
                }
                TextEffect::Finish => {
                    let p = projection()?;
                    let (notify, observe_again) =
                        if !matches!(intent.phase(), ProjectionPhase::Visible(_)) {
                            // No checkout was installed. Observe it only after committing and
                            // importing the metadata so the save has the correct causal base.
                            (None, true)
                        } else {
                            let installed =
                                intent.checkout(p.after(), p.candidate()).map_err(error)?;
                            let current = observed_text(
                                opfs::read_text_path_checked(&self.topic, path).await,
                            )?;
                            let observe_again = current != installed;
                            let notify = match installed {
                                Some(text) => Change::Write {
                                    path: path_owned.clone(),
                                    bytes: text.into_bytes(),
                                },
                                None => Change::Remove {
                                    path: path_owned.clone(),
                                },
                            };
                            (Some(notify), observe_again)
                        };
                    let rev = p.id();
                    let record = found()?;
                    let writer = writer.to_owned();
                    let rebirths = rebirths.clone();
                    let (_, completion) = self
                        .access(device, true, move |state| {
                            let mut s = state.ok_or_else(|| error("missing recovery journal during finish"))?;
                            s.finish(&path_owned, id, rev, &record).map_err(error)?;
                            // Check cuts after crediting the exact redo. Keep the path reserved
                            // across crashes by committing a follow-up in the same IDB update.
                            if let Some(lease) = redo_lease.filter(|_| !s.cuts().is_empty()) {
                                let mut committed = Syncer::new(writer);
                                committed.import_committed_text(&record).map_err(error)?;
                                let draft = committed
                                    .draft_text(
                                        &path_owned,
                                        committed.committed_text_base(&path_owned),
                                        // StartupScan only plans compensation; it never allocates a rebirth.
                                        DraftTextInput::StartupScan,
                                        s.cuts(),
                                        true,
                                        new_id(),
                                        &mut rebirths.borrow_mut(),
                                    )
                                    .map_err(|e| error(&e))?;
                                if let TextDraft::Planned(next) = draft {
                                    if !lease {
                                        // No put: retain the old intent and cuts together until
                                        // a lease holder can reconcile in the same transaction.
                                        return Ok((None, None));
                                    }
                                    s.plan(*next).map_err(error)?;
                                    return Ok((Some(s), Some((record, true))));
                                }
                            }
                            Ok((Some(s), Some((record, false))))
                        })
                        .await?;
                    let Some((record, reconciles)) = completion else {
                        return Ok(Some(TextOutcome::AwaitingCompensator));
                    };
                    checkpoint(self.topic, path, TextBarrier::Finish)?;
                    if reconciles {
                        continue;
                    }
                    return Ok(Some(TextOutcome::Committed {
                        record,
                        notify,
                        resync: false,
                        observe_again,
                    }));
                }
                TextEffect::Blocked(e) => return Err(error(&e)),
                TextEffect::Done => return Ok(None),
            }
            if let Some(written) = written {
                carried = Some(Lookup::Found(written));
            }
        }
        Err(error("recovery transition batch exhausted"))
    }

    async fn observe_ready(
        &self,
        path: &str,
        intent: &TextIntent,
        p: &Projection,
    ) -> Result<ProjectionWitness, JsValue> {
        let observed = observed_text(opfs::read_text_path_checked(&self.topic, path).await)?;
        let before = intent.checkout(p.before(), p.candidate()).map_err(error)?;
        let after = intent.checkout(p.after(), p.candidate()).map_err(error)?;
        if observed == after {
            Ok(ProjectionWitness::Installed)
        } else if observed == before || (before.is_none() && observed.as_deref() == Some("")) {
            Ok(ProjectionWitness::NotInstalled)
        } else {
            Err(error("file matches neither recovery checkout"))
        }
    }
}

impl RecoveryLock {
    pub(crate) async fn read_visible_text(
        &self,
        device: DeviceId,
        path: &str,
    ) -> Result<Option<String>, JsValue> {
        let state = self.load_or_new(device).await?;
        self.read_visible_from(&state, path).await
    }

    async fn read_visible_from(
        &self,
        state: &RecoveryState,
        path: &str,
    ) -> Result<Option<String>, JsValue> {
        let raw = observed_text(opfs::read_text_path_checked(&self.topic, path).await)?;
        let Some(intent) = state.text_intents().get(path) else {
            return Ok(raw);
        };
        let ProjectionPhase::Ready {
            projection,
            native_parent: None,
        } = intent.phase()
        else {
            return Ok(raw);
        };
        let before = intent
            .checkout(projection.before(), projection.candidate())
            .map_err(error)?;
        let after = intent
            .checkout(projection.after(), projection.candidate())
            .map_err(error)?;
        let record = opfs::read_record_checked(&self.topic, path).await;
        if matches!(record, Lookup::Found(ref r) if record_proves_intent(r, intent, projection))
            && raw == after
        {
            return Ok(raw);
        }
        // With unresolved Ready, an empty handle may be a failed first create.
        // The journal's prior checkout is safe to show even if the record cannot
        // currently witness the install; it is not permission to write.
        Ok(before)
    }

    pub(crate) async fn require_unreserved_text(
        &self,
        device: DeviceId,
        path: &str,
    ) -> Result<(), JsValue> {
        let state = self.load_or_new(device).await?;
        if state.text_intents().contains_key(path) {
            return Err(error(
                "text recovery is pending; reconnect to the mesh and retry",
            ));
        }
        checked_record(opfs::read_record_checked(&self.topic, path).await)?;
        Ok(())
    }
}

thread_local! {
    static APP_READS_WAITING: RefCell<std::collections::HashMap<[u8; 32], usize>> = RefCell::default();
}

/// Whether an app read in this tab is waiting for `topic`'s recovery lock. Lane work checks this
/// between requests and releases the lock, so the read (queued first) gets it next.
pub(crate) fn app_read_waiting(topic: &[u8; 32]) -> bool {
    APP_READS_WAITING.with(|waiting| waiting.borrow().get(topic).is_some_and(|n| *n > 0))
}

/// Counts one app read as waiting for the recovery lock until it is dropped.
struct WaitingAppRead([u8; 32]);

impl WaitingAppRead {
    fn new(topic: [u8; 32]) -> Self {
        APP_READS_WAITING.with(|waiting| *waiting.borrow_mut().entry(topic).or_default() += 1);
        Self(topic)
    }
}

impl Drop for WaitingAppRead {
    fn drop(&mut self) {
        APP_READS_WAITING.with(|waiting| {
            let mut waiting = waiting.borrow_mut();
            if let Some(n) = waiting.get_mut(&self.0) {
                *n -= 1;
                if *n == 0 {
                    waiting.remove(&self.0);
                }
            }
        });
    }
}

pub(crate) async fn read_fenced_text(topic: [u8; 32], path: String) -> Option<String> {
    read_fenced_text_in(navigator_locks(), topic, path).await
}

struct UnlockedReady {
    state: RecoveryState,
    activity: TextActivity,
    record_token: Option<String>,
}

enum UnlockedSnapshot {
    Ready(Box<UnlockedReady>),
    MissingLedger,
}

async fn read_unlocked_snapshot(
    topic: [u8; 32],
    device: DeviceId,
) -> Result<UnlockedSnapshot, JsValue> {
    let tx = transaction(|db| db.transaction_with_str(BOARDS)).await?;
    let store = tx.object_store(BOARDS)?;
    let state_req = store.open_cursor_with_range(&board_key(&topic).into())?;
    let activity_req = store.open_cursor_with_range(&text_activity_key(&topic).into())?;
    let token_req = store.open_cursor_with_range(&record_token_key(&topic).into())?;
    transaction_done(&tx).await?;
    let Some(state) = decode_state_cursor(state_req.result()?, &topic, &device)? else {
        return Ok(UnlockedSnapshot::MissingLedger);
    };
    let activity = decode_activity_cursor(activity_req.result()?)?;
    let token_cursor = token_req.result()?;
    let record_token = if token_cursor.is_null() {
        None
    } else {
        let val = token_cursor.dyn_into::<IdbCursorWithValue>()?.value()?;
        Some(
            val.as_string()
                .ok_or_else(|| error("invalid IndexedDB record token value type"))?,
        )
    };
    Ok(UnlockedSnapshot::Ready(Box::new(UnlockedReady {
        state,
        activity,
        record_token,
    })))
}

enum FastRead {
    Hit(Option<String>),
    Fallback { saw_in_flight: bool },
}

#[cfg(test)]
thread_local! {
    static UNLOCKED_READ_HITS: RefCell<std::collections::HashMap<[u8; 32], usize>> = RefCell::default();
    static UNLOCKED_READ_FALLBACKS: RefCell<std::collections::HashMap<[u8; 32], usize>> = RefCell::default();
}

#[cfg(test)]
pub(crate) fn unlocked_read_hits(topic: &[u8; 32]) -> usize {
    UNLOCKED_READ_HITS.with(|n| n.borrow().get(topic).copied().unwrap_or(0))
}

#[cfg(test)]
pub(crate) fn unlocked_read_fallbacks(topic: &[u8; 32]) -> usize {
    UNLOCKED_READ_FALLBACKS.with(|n| n.borrow().get(topic).copied().unwrap_or(0))
}

#[cfg(test)]
pub(crate) async fn in_flight_empty(topic: [u8; 32]) -> bool {
    with_recovery_lock(topic, |lock| async move {
        Ok(lock.read_text_activity().await?.in_flight.is_empty())
    })
    .await
    .unwrap()
}

async fn try_read_unlocked_text<F1, F2>(
    locks: &JsValue,
    topic: [u8; 32],
    device: DeviceId,
    path: &str,
    after_first_ledger: F1,
    after_opfs_read: F2,
) -> FastRead
where
    F1: Future<Output = ()>,
    F2: Future<Output = ()>,
{
    if !valid_text_path(path) {
        return FastRead::Fallback {
            saw_in_flight: false,
        };
    }
    if older_build_present_in(locks, &topic).await {
        return FastRead::Fallback {
            saw_in_flight: false,
        };
    }
    // R1: check ledger + text activity + record token before reading OPFS.
    let Ok(UnlockedSnapshot::Ready(r1)) = read_unlocked_snapshot(topic, device).await else {
        return FastRead::Fallback {
            saw_in_flight: false,
        };
    };
    if r1.state.text_intents().contains_key(path) {
        return FastRead::Fallback {
            saw_in_flight: !r1.activity.in_flight.is_empty(),
        };
    }
    if r1.activity.in_flight.contains(path) {
        return FastRead::Fallback {
            saw_in_flight: true,
        };
    }
    let seq1 = r1.activity.seq;
    let token1 = r1.record_token;
    after_first_ledger.await;

    // R2: single-attempt OPFS read, decoded strictly before R3 starts.
    let bytes = match opfs::read_text_bytes_unlocked(&topic, path).await {
        Ok(b) => b,
        Err(_) => {
            return FastRead::Fallback {
                saw_in_flight: false,
            }
        }
    };
    let text = match bytes {
        None => None,
        Some(b) if b.is_empty() => {
            return FastRead::Fallback {
                saw_in_flight: false,
            }
        }
        Some(b) => {
            let Ok(s) = String::from_utf8(b) else {
                return FastRead::Fallback {
                    saw_in_flight: false,
                };
            };
            Some(s)
        }
    };
    after_opfs_read.await;

    if older_build_present_in(locks, &topic).await {
        return FastRead::Fallback {
            saw_in_flight: false,
        };
    }
    // R3: second read-only IDB tx started strictly after OPFS arrayBuffer resolved.
    let Ok(UnlockedSnapshot::Ready(r2)) = read_unlocked_snapshot(topic, device).await else {
        return FastRead::Fallback {
            saw_in_flight: false,
        };
    };
    if r2.state.text_intents().contains_key(path) {
        return FastRead::Fallback {
            saw_in_flight: !r2.activity.in_flight.is_empty(),
        };
    }
    if r2.activity.in_flight.contains(path) {
        return FastRead::Fallback {
            saw_in_flight: true,
        };
    }
    if token1 != r2.record_token {
        return FastRead::Fallback {
            saw_in_flight: !r2.activity.in_flight.is_empty(),
        };
    }
    if !r2.activity.unchanged_for_path(seq1, path) {
        return FastRead::Fallback {
            saw_in_flight: !r2.activity.in_flight.is_empty(),
        };
    }
    FastRead::Hit(text)
}

/// [`read_fenced_text`] through the `navigator.locks` object `locks`.
async fn read_fenced_text_in(locks: Result<JsValue, JsValue>, topic: [u8; 32], path: String) -> Option<String> {
    read_fenced_text_with_hooks(
        locks,
        topic,
        path,
        std::future::ready(()),
        std::future::ready(()),
    )
    .await
}

pub(crate) async fn read_fenced_text_with_hooks<F1, F2>(
    locks: Result<JsValue, JsValue>,
    topic: [u8; 32],
    path: String,
    after_first_ledger: F1,
    after_opfs_read: F2,
) -> Option<String>
where
    F1: Future<Output = ()>,
    F2: Future<Output = ()>,
{
    let device = crate::sync::tree_sync::load_or_create_device().id();
    let mut saw_in_flight = false;
    if let Ok(ref l) = locks {
        let t = crate::perf::start();
        match try_read_unlocked_text(l, topic, device, &path, after_first_ledger, after_opfs_read).await {
            FastRead::Hit(text) => {
                crate::perf::measure("recovery:read-unlocked-hit", t);
                #[cfg(test)]
                UNLOCKED_READ_HITS.with(|n| *n.borrow_mut().entry(topic).or_default() += 1);
                return text;
            }
            FastRead::Fallback { saw_in_flight: stale } => {
                crate::perf::measure("recovery:read-unlocked-fallback", t);
                #[cfg(test)]
                UNLOCKED_READ_FALLBACKS.with(|n| *n.borrow_mut().entry(topic).or_default() += 1);
                saw_in_flight = stale;
            }
        }
    }
    // Dropped once the read holds the lock, or when the lock request fails without running it.
    let waiting = Rc::new(RefCell::new(Some(WaitingAppRead::new(topic))));
    let read = {
        let path = path.clone();
        let waiting = waiting.clone();
        move |lock: RecoveryLock| async move {
            waiting.borrow_mut().take();
            if saw_in_flight {
                let _ = lock.clear_stale_in_flight().await;
            }
            match lock.load_or_new(device).await {
                Ok(state) => Ok(Some(lock.read_visible_from(&state, &path).await)),
                Err(e) => {
                    web_sys::console::warn_1(
                        &format!(
                            "riftpipe: recovery ledger unreadable; read-only raw text view: {}",
                            describe_error(&e)
                        )
                        .into(),
                    );
                    Ok(None)
                }
            }
        }
    };
    let fenced = match locks {
        Ok(locks) => with_recovery_lock_in(locks, topic, read).await,
        Err(e) => Err(e),
    };
    waiting.borrow_mut().take();
    match fenced {
        Ok(Some(Ok(text))) => text,
        Ok(Some(Err(e))) => {
            web_sys::console::warn_1(&e);
            None
        }
        Err(e) => {
            web_sys::console::warn_1(
                &format!(
                    "riftpipe: recovery lock unavailable; read-only raw text view: {}",
                    describe_error(&e)
                )
                .into(),
            );
            String::from_utf8(opfs::read_path_bytes_in(&topic, &path).await?).ok()
        }
        Ok(None) => String::from_utf8(opfs::read_path_bytes_in(&topic, &path).await?).ok(),
    }
}

thread_local! {
    /// This tab's id on its recovery wakes, so its own `WakeListener` skips them.
    static TAB_ID: String = new_id().iter().map(|b| format!("{b:02x}")).collect();
}

/// Wakes the recovery of every other tab on board `topic`; this tab's own `WakeListener` skips it
/// (a self-wake re-ran a full retry after every commit).
pub(crate) fn wake_siblings(topic: [u8; 32]) {
    if let Ok(channel) = web_sys::BroadcastChannel::new(&lock_name(&topic)) {
        TAB_ID.with(|id| {
            let _ = channel.post_message(&JsValue::from_str(id));
        });
        channel.close();
    }
}

pub(crate) struct WakeListener {
    channel: web_sys::BroadcastChannel,
    _event: Closure<dyn FnMut(web_sys::MessageEvent)>,
}

impl WakeListener {
    /// Calls `wake` on each sibling wake for `topic` (skipping this tab's own wakes), after
    /// forgetting this tab's known text records at once: the waking tab may be an older build that
    /// wrote records without bumping the token.
    pub(crate) fn new(topic: [u8; 32], wake: impl FnMut() + 'static) -> Option<Self> {
        let tab = TAB_ID.with(Clone::clone);
        Self::for_tab(topic, tab, wake)
    }

    /// A listener standing in for another tab in a test page, so it takes this page's own wakes
    /// as a sibling's.
    #[cfg(test)]
    pub(crate) fn in_sibling_tab(topic: [u8; 32], wake: impl FnMut() + 'static) -> Option<Self> {
        Self::for_tab(topic, "sibling-tab".to_owned(), wake)
    }

    fn for_tab(
        topic: [u8; 32],
        tab: String,
        mut wake: impl FnMut() + 'static,
    ) -> Option<Self> {
        let channel = web_sys::BroadcastChannel::new(&lock_name(&topic)).ok()?;
        let event = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(
            move |event: web_sys::MessageEvent| {
                if event.data().as_string().as_deref() == Some(tab.as_str()) {
                    return;
                }
                opfs::forget_known_records(&topic);
                wake()
            },
        );
        channel.set_onmessage(Some(event.as_ref().unchecked_ref()));
        Some(Self {
            channel,
            _event: event,
        })
    }
}

impl Drop for WakeListener {
    fn drop(&mut self) {
        self.channel.set_onmessage(None);
        self.channel.close();
    }
}

fn pending_save(saved: bool) -> TextOutcome {
    TextOutcome::NoChange {
        record: None,
        resync_for_record: None,
        replies: Vec::new(),
        saved,
        pending: true,
    }
}

fn no_change(record: Option<DurablePath>, saved: bool) -> TextOutcome {
    TextOutcome::NoChange {
        record,
        resync_for_record: None,
        replies: Vec::new(),
        saved,
        pending: false,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextBarrier {
    Planned,
    Staged,
    Record,
    Ready,
    Project,
    Visible,
    Finish,
    ProducerFence,
}

#[cfg(test)]
thread_local! {
    static STOP_AFTER: RefCell<Option<([u8; 32], String, TextBarrier)>> = const { RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn stop_after(topic: [u8; 32], path: &str, barrier: TextBarrier) {
    STOP_AFTER.with(|s| assert!(s.replace(Some((topic, path.to_owned(), barrier))).is_none()));
}

fn checkpoint(_topic: [u8; 32], _path: &str, _barrier: TextBarrier) -> Result<(), JsValue> {
    #[cfg(test)]
    if STOP_AFTER.with(|s| {
        let mut s = s.borrow_mut();
        s.as_ref()
            .is_some_and(|(t, p, b)| (*t, p.as_str(), *b) == (_topic, _path, _barrier))
            && s.take().is_some()
    }) {
        return Err(error(&format!("interrupted after {_barrier:?}")));
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    static FAIL_NEXT_WRITE: RefCell<Option<[u8; 32]>> = const { RefCell::new(None) };
    static IDB_ACCESSES: RefCell<std::collections::HashMap<[u8; 32], usize>> = RefCell::default();
    static RECORD_TOKEN_READS: RefCell<std::collections::HashMap<[u8; 32], usize>> = RefCell::default();
}

/// How many times this tab has read board `topic`'s record token from IndexedDB.
#[cfg(test)]
pub(crate) fn record_token_reads(topic: &[u8; 32]) -> usize {
    RECORD_TOKEN_READS.with(|n| n.borrow().get(topic).copied().unwrap_or(0))
}

/// How many IndexedDB connections this tab has opened.
#[cfg(test)]
fn database_opens() -> u64 {
    DATABASE_OPENS.with(|n| n.get())
}

/// Put `value` at `key` in the recovery store as a sibling tab does: on its own connection, with
/// nothing in this tab told.
#[cfg(test)]
async fn put_as_sibling(key: &str, value: &JsValue) -> Result<(), JsValue> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::opfs;
    use riftpipe_core::{
        security::crypto::generate_secret,
        security::identity::{DeviceKey, TrustLog},
        sync::recovery::{LateCut, RevokeIntent},
    };
    use wasm_bindgen_test::wasm_bindgen_test;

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
        state
            .prepare_revoke(intent, &TrustLog::new())
            .map_err(error)?;
        state.finish_revoke(id).map_err(error)?;
        Ok(id)
    }

    async fn assert_waiting_for_recovery_lock(locks: &JsValue, topic: &[u8; 32]) {
        let query: Function = Reflect::get(locks, &"query".into())
            .unwrap()
            .dyn_into()
            .unwrap();
        let expected = lock_name(topic);
        for _ in 0..50 {
            let snapshot = JsFuture::from(Promise::resolve(&query.call0(locks).unwrap()))
                .await
                .unwrap();
            let pending = js_sys::Array::from(&Reflect::get(&snapshot, &"pending".into()).unwrap());
            if pending.iter().any(|entry| {
                Reflect::get(&entry, &"name".into()).unwrap().as_string().as_deref()
                    == Some(expected.as_str())
            }) {
                return;
            }
            gloo_timers::future::TimeoutFuture::new(5).await;
        }
        panic!("sibling must be queued while the recovery operation holds the lock");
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

    const CARD: &str = "card.md";
    const OLD: &str = "hello world\n";

    async fn run(
        topic: [u8; 32],
        device: DeviceId,
        writer: &str,
        input: TextInput,
        lease: bool,
    ) -> TextOutcome {
        let writer = writer.to_owned();
        with_recovery_lock(topic, move |lock| async move {
            Ok(lock
                .resume_text_locked(
                    device,
                    &writer,
                    CARD,
                    input,
                    lease,
                    &SessionRebirths::default(),
                )
                .await)
        })
        .await
        .unwrap()
    }

    fn delta(s: &Syncer) -> SyncMsg {
        s.current_path_reply(CARD)
            .into_iter()
            .find(|m| matches!(m, SyncMsg::TextDelta { .. }))
            .unwrap()
    }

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

    async fn seed_clean_card(topic: [u8; 32], device: DeviceId, path: &str, content: &str) -> DurablePath {
        let mut s = Syncer::new("seed");
        s.local_text(path, content).unwrap();
        let rec = s.durable(path).unwrap();
        let path = path.to_owned();
        let content = content.to_owned();
        let rec_clone = rec.clone();
        with_recovery_lock(topic, move |lock| async move {
            lock.update(device, |_| Ok(())).await?;
            opfs::write_record_checked(&topic, &rec_clone).await?;
            opfs::write_text_path_checked(&topic, &path, &content).await?;
            Ok(())
        })
        .await
        .unwrap();
        rec
    }

    async fn assert_direct_writer_fallback<F, Fut>(
        topic: [u8; 32],
        path: &str,
        expected: Option<&str>,
        expect_after_opfs: bool,
        after_r1_write: F,
    ) where
        F: FnOnce() -> Fut,
        Fut: Future<Output = ()>,
    {
        let r1_ran = Rc::new(RefCell::new(false));
        let opfs_ran = Rc::new(RefCell::new(false));
        let before_fallbacks = unlocked_read_fallbacks(&topic);
        let before_hits = unlocked_read_hits(&topic);
        let got = read_fenced_text_with_hooks(
            navigator_locks(),
            topic,
            path.to_owned(),
            {
                let r1_ran = r1_ran.clone();
                async move {
                    *r1_ran.borrow_mut() = true;
                    after_r1_write().await;
                }
            },
            {
                let opfs_ran = opfs_ran.clone();
                async move {
                    *opfs_ran.borrow_mut() = true;
                }
            },
        )
        .await;
        assert!(*r1_ran.borrow(), "after_r1 hook must fire");
        assert_eq!(*opfs_ran.borrow(), expect_after_opfs, "after_opfs expectation mismatch");
        assert_eq!(got.as_deref(), expected);
        assert_eq!(unlocked_read_fallbacks(&topic), before_fallbacks + 1);
        assert_eq!(unlocked_read_hits(&topic), before_hits);
        assert!(in_flight_empty(topic).await, "in_flight must be empty after write settles");
    }

    async fn spawn_lock_holder_iframe(name: &str, mode: &str) -> JsValue {
        let holder_fn = Function::new_with_args(
            "name, mode",
            r#"
            const frame = document.createElement('iframe');
            document.body.append(frame);
            const acquire = frame.contentWindow.eval(`(name, mode) => new Promise(held => {
                navigator.locks.request(name, { mode }, () => {
                    held();
                    return new Promise(() => {});
                }).catch(() => {});
            })`);
            return [frame, acquire(name, mode)];
        "#,
        );
        let arr: js_sys::Array = holder_fn
            .call2(&JsValue::NULL, &name.into(), &mode.into())
            .unwrap()
            .dyn_into()
            .unwrap();
        JsFuture::from(Promise::resolve(&arr.get(1))).await.unwrap();
        arr.get(0)
    }

    fn close_iframe(frame: &JsValue) {
        let _ = Function::new_with_args("frame", "frame.remove()").call1(&JsValue::NULL, frame);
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
}
