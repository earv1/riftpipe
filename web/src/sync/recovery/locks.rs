use std::{cell::RefCell, future::Future, rc::Rc};

use js_sys::{Function, Promise, Reflect};
use riftpipe_core::{
    security::identity::DeviceId,
    sync::recovery::{RecoveryState, RECOVERY_MAGIC},
};
use wasm_bindgen::{closure::Closure, JsCast, JsValue};
use wasm_bindgen_futures::{future_to_promise, JsFuture};

use crate::storage::opfs;

use super::{idb::HELD_RECORD_TOKENS, text::new_id};

pub(crate) fn describe_error(error: &JsValue) -> String {
    if let Some(error) = error.dyn_ref::<web_sys::DomException>() {
        format!("{}: {}", error.name(), error.message())
    } else {
        error.as_string().unwrap_or_else(|| format!("{error:?}"))
    }
}

pub(super) fn error(message: &str) -> JsValue {
    JsValue::from_str(message)
}

pub(super) fn board_key(topic: &[u8; 32]) -> String {
    topic.iter().map(|b| format!("{b:02x}")).collect()
}

pub(super) fn lock_name(topic: &[u8; 32]) -> String {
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
    pub(super) topic: [u8; 32],
    /// What this hold has already read from IndexedDB. Every write to the recovery store runs
    /// under this cross-tab lock, so nothing else can change the store while the lock is held.
    pub(super) held: RefCell<HeldStore>,
}

#[derive(Default)]
pub(super) struct HeldStore {
    /// The ledger for one device as of this hold's last read or committed write (`None` when absent).
    pub(super) state: Option<(DeviceId, Option<RecoveryState>)>,
}

impl RecoveryLock {
    fn new(topic: [u8; 32]) -> Self {
        HELD_RECORD_TOKENS.with(|held| held.borrow_mut().remove(&topic));
        Self {
            topic,
            held: RefCell::default(),
        }
    }

    pub(super) fn held_state(&self, device: DeviceId) -> Option<Option<RecoveryState>> {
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

pub(super) fn navigator_locks() -> Result<JsValue, JsValue> {
    let window = web_sys::window().ok_or_else(|| error("no window"))?;
    Reflect::get(&window.navigator(), &"locks".into())
}

pub(super) async fn with_recovery_lock_in<T, F, Fut>(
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
