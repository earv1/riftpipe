use std::{cell::RefCell, future::Future, rc::Rc};

use riftpipe_core::{
    security::identity::DeviceId,
    sync::recovery::{
        record_proves_intent, valid_text_path, Lookup, ProjectionPhase, RecoveryState,
    },
};
use wasm_bindgen::{JsCast, JsValue};
use web_sys::IdbCursorWithValue;

use crate::storage::opfs;

#[cfg(test)]
use super::locks::with_recovery_lock;
use super::{
    idb::{
        decode_activity_cursor, decode_state_cursor, record_token_key, text_activity_key,
        transaction, transaction_done, TextActivity, BOARDS,
    },
    locks::{
        board_key, describe_error, error, navigator_locks, older_build_present_in,
        with_recovery_lock_in, RecoveryLock,
    },
    text::{checked_record, observed_text},
};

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
pub(super) async fn read_fenced_text_in(locks: Result<JsValue, JsValue>, topic: [u8; 32], path: String) -> Option<String> {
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
