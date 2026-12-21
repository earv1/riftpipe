//! Per-board trust ledger coordination, late compensator leases, and `localStorage` persistence.

use super::auth::{storage_error, Accepted, Auth};
#[cfg(test)]
use super::auth::{SAVE_AUTH_ERROR, SAVE_REVOKE_ERROR};
use crate::sync::recovery::RecoveryLock;
#[cfg(test)]
use crate::sync::recovery::with_recovery_lock;
use riftpipe_core::network::reconnect::PeerBook;
use riftpipe_core::security::auth_session::{
    evaluate_trust_action, ordered_auth_with_dev as core_ordered_auth_with_dev, AuthConfig,
    AuthSession, TrustAction as CoreTrustAction, TrustDraftInput,
};
use riftpipe_core::security::auth_store::{announce_id, trust_id, union_by};
use riftpipe_core::security::epoch::{AccessMode, EpochAnnounce};
use riftpipe_core::security::identity::{
    BoardBinding, ClaimDelegation, DeviceKey, ServerSpec, TrustEntry, TrustLog,
};
use riftpipe_core::security::onboard::JoinRequest;
use riftpipe_core::security::passkey::{PasskeyAssertion, PasskeyCredential};
use riftpipe_core::sync::MeshMsg;
use riftpipe_core::sync::recovery::{Lookup, RecoveryState, RevokeIntent};
use std::cell::RefCell;
use std::rc::{Rc, Weak};
use wasm_bindgen::JsValue;

/// localStorage key prefix: `riftpipe:trust:v2:<hex topic>` = `hex(postcard(Vec<TrustEntry>))`.
/// One entry per board, so opening another board never overwrites (or unlocks)
/// this one, and a stale genesis from another board can't lock you out.
pub(super) const TRUST_STORE_PREFIX: &str = "riftpipe:trust:v2:";
/// localStorage: the pre-v2, board-unscoped `hex(postcard(Vec<TrustEntry>))`.
/// Migrated once, and only into this browser's own hosted board (see
/// [`load_trust_entries`]).
pub(crate) const LEGACY_TRUST_STORE_KEY: &str = "riftpipe:trust";
/// localStorage key prefix: `riftpipe:epochs:<hex topic>` = `hex(postcard(Vec<EpochAnnounce>))`
/// — verified announces only (wraps are ciphertext to their recipients); raw
/// epoch keys are never stored, they're re-opened with the device seed on load.
pub(super) const EPOCH_STORE_PREFIX: &str = "riftpipe:epochs:";
/// localStorage key prefix: `riftpipe:ask:<hex topic>` = our pending join request on that board
/// (`JoinRequest::encode`), so a reload keeps waiting on the same ask (same safety code).
pub(super) const ASK_STORE_PREFIX: &str = "riftpipe:ask:";
/// localStorage key prefix: `riftpipe:claim_delegation:<hex topic>` = `hex(postcard(ClaimDelegation))`.
pub(super) const DELEGATION_STORE_PREFIX: &str = "riftpipe:claim_delegation:";

/// What `Auth::install_trust` installs from: the ledger's accepted trust and the board's stored
/// epoch announces (the raw localStorage value). Its other inputs are derived from the trust (mode,
/// roles, passkeys, grants from any session in this tab: all trust entries) or change only inside
/// it (`Auth::deferred_trust`), so installing from the same again changes nothing.
#[derive(PartialEq)]
pub(super) struct InstalledTrust {
    trust: Vec<u8>,
    epochs: Option<String>,
}

impl InstalledTrust {
    /// `state` must have accepted trust.
    pub(super) fn read(topic: &[u8; 32], state: &RecoveryState) -> Self {
        let trust = state.accepted_trust().expect("initialized trust");
        InstalledTrust {
            trust: postcard::to_allocvec(trust).expect("trust entries serialize"),
            epochs: local_storage().and_then(|s| s.get_item(&epoch_store_key(topic)).ok().flatten()),
        }
    }
}

pub(super) fn ordered_auth(binding: BoardBinding, seed: [u8; 32], entries: &[TrustEntry]) -> Result<Auth, JsValue> {
    let session = core_ordered_auth_with_dev(
        binding,
        DeviceKey::from_seed(&seed),
        entries,
        crate::wake::allow_dev_urls(),
    )
        .map_err(|e| storage_error(&e))?;
    Ok(Auth::from_session(session))
}

/// Finish an already accepted revoke before doing anything with a newer trust entry.
pub(super) async fn load_trust_locked(lock: &RecoveryLock, binding: BoardBinding, device: [u8; 32]) -> Result<RecoveryState, JsValue> {
    let mut state = match lock.load(device).await {
        Lookup::Found(s) => s,
        Lookup::Missing => RecoveryState::new(binding.topic, device),
        Lookup::Unreadable(e) => return Err(storage_error(&e)),
    };
    if state.accepted_trust().is_none() {
        // Seed once from supported localStorage trust; the v1 text journal is not migrated.
        let mut a = AuthSession::with_identity(DeviceKey::from_seed(&[0; 32]), binding, AuthConfig::browser());
        a.set_allow_dev_urls(crate::wake::allow_dev_urls());
        for e in load_trust_entries(&binding, &device, false) { a.add_trust(e); }
        let seeded = a.trust_entries().to_vec();
        state = lock.update(device, move |s| {
            s.set_accepted_trust(seeded).map_err(storage_error)?;
            Ok(s.clone())
        }).await?;
    }
    if let Some(intent) = state.prepared_revoke() {
        let intent = intent.clone();
        state = lock.update(device, move |s| {
            let mut a = core_ordered_auth_with_dev(
                binding,
                DeviceKey::from_seed(&[0; 32]),
                s.accepted_trust().expect("initialized trust"),
                crate::wake::allow_dev_urls(),
            )
                .map_err(|e| storage_error(&e))?;
            a.add_trust(intent.entry.clone());
            if !a.trust().holds(&intent.entry) { return Err(storage_error("prepared revoke not authorized")); }
            s.set_accepted_trust(a.trust_entries().to_vec()).map_err(storage_error)?;
            s.finish_revoke(intent.id).map_err(storage_error)?;
            Ok(s.clone())
        }).await?;
    }
    // Notification mirror only. Rewriting the same value sends no storage event.
    store_hex_postcard(&trust_store_key(&binding.topic), &state.accepted_trust().expect("initialized trust"));
    Ok(state)
}

pub(super) enum TrustAction {
    Refresh,
    Receive(TrustEntry),
    Claim,
    Grant([u8; 32]),
    Revoke([u8; 32]),
    Access(AccessMode),
    ClaimPasskey(PasskeyCredential),
    LinkPasskey { cred_id: Vec<u8>, nonce: [u8; 16], assertion: PasskeyAssertion },
    AddServer(ServerSpec),
    ClearServer,
}

pub(super) async fn update_trust_locked(
    lock: &RecoveryLock, binding: BoardBinding, au: &RefCell<Auth>, sy: &SyncerCell,
    action: TrustAction, session: &Weak<()>,
) -> Result<(bool, Accepted), JsValue> {
    let (seed, device, claimed, pending, delegation) = {
        let a = au.borrow();
        (a.identity().seed(), a.my_id(), a.claimed_hint(), a.deferred_trust.clone(), a.delegation().cloned())
    };
    if matches!(action, TrustAction::Refresh) {
        // Read in the lock, so every write committed before it (a sibling tab's, a bare prepared
        // revoke included) is seen; the hold keeps the state for its later reads. With no revoke
        // to finish and nothing changed since this Auth's last install, the refresh would rebuild
        // the same trust and install nothing (tk_1325ef64).
        match lock.load(device).await {
            Lookup::Found(state)
                if state.accepted_trust().is_some()
                    && state.prepared_revoke().is_none()
                    && au.borrow().installed.as_ref() == Some(&InstalledTrust::read(&binding.topic, &state)) =>
            {
                return Ok((false, Accepted::default()));
            }
            Lookup::Unreadable(e) => return Err(storage_error(&e)),
            _ => {}
        }
    }
    // A trust entry arrived from a peer: an Admin may have just come online (see `Auth::ask_nudge`).
    let received = matches!(action, TrustAction::Receive(_));
    let mut state = load_trust_locked(lock, binding, device).await?;
    if session.strong_count() == 0 { return Ok((false, Accepted::default())); }
    let entries = state.accepted_trust().expect("initialized trust");
    let mut ok = false;
    let mut rotate = false;
    let mut deferred = pending;
    let mut sent: Vec<_> = entries.iter().filter(|e| {
        matches!(e, TrustEntry::Revoke { by, .. } if by == &device) && !au.borrow().trust().holds(e)
    }).cloned().map(MeshMsg::Trust).collect();
    if let TrustAction::Revoke(target) = action {
        let draft = ordered_auth(binding, seed, entries)?;
        if let Some(entry) = draft.prepare_revoke(target).filter(|_| draft.trust().is_authorized(&target)) {
            let intent = RevokeIntent::new(entry.clone(), sy.borrow().snapshot_revoked(target));
            let id = intent.id;
            if let Err(e) = lock.update(device, move |s| {
                let authoritative = ordered_auth(binding, seed, s.accepted_trust().expect("initialized trust"))?;
                s.prepare_revoke(intent, authoritative.trust()).map_err(storage_error)
            }).await {
                // A committed but ambiguously acknowledged prepare still uses the same signed entry.
                if !matches!(lock.load(device).await, Lookup::Found(s) if s.prepared_revoke().is_some_and(|r| r.id == id)) {
                    return Err(e);
                }
            }
            state = load_trust_locked(lock, binding, device).await?;
            sent.push(MeshMsg::Trust(entry));
            ok = true;
        }
    } else {
        let core_action = match action {
            TrustAction::Refresh => CoreTrustAction::Refresh,
            TrustAction::Receive(e) => CoreTrustAction::Receive(e),
            TrustAction::Claim => CoreTrustAction::Claim { delegation: None },
            TrustAction::Grant(target) => CoreTrustAction::Grant(target),
            TrustAction::Access(mode) => CoreTrustAction::SetAccess(mode),
            TrustAction::ClaimPasskey(cred) => CoreTrustAction::ClaimWithPasskey(cred),
            TrustAction::LinkPasskey { cred_id, nonce, assertion } => {
                CoreTrustAction::LinkByPasskey { cred_id, nonce, assertion }
            }
            TrustAction::AddServer(spec) => CoreTrustAction::AddServer(spec),
            TrustAction::ClearServer => CoreTrustAction::ClearServer,
            TrustAction::Revoke(_) => unreachable!(),
        };
        let outcome = evaluate_trust_action(TrustDraftInput {
            binding,
            identity: DeviceKey::from_seed(&seed),
            accepted_entries: entries,
            claimed_hint: claimed,
            delegation,
            deferred,
            action: core_action,
            nonces: [Auth::fresh_nonce(), Auth::fresh_nonce()],
            allow_dev_urls: crate::wake::allow_dev_urls(),
        })
        .map_err(|e| storage_error(&e))?;
        deferred = outcome.deferred;
        ok = outcome.ok;
        rotate = outcome.rotate;
        sent.extend(outcome.proposed_sent);
        if outcome.changed {
            let new_entries = outcome.entries;
            let regranted = outcome.regranted_devices;
            state = lock.update(device, move |s| {
                // A newly accepted grant is the only authority to clear this exact cut.
                for target in &regranted {
                    if let Some(id) = s.cuts().get(target).map(|c| c.revoke_id) { s.drop_cut(target, id); }
                }
                s.set_accepted_trust(new_entries).map_err(storage_error)?;
                Ok(s.clone())
            }).await?;
            store_hex_postcard(&trust_store_key(&binding.topic), &state.accepted_trust().expect("initialized trust"));
        }
    }
    if session.strong_count() == 0 { return Ok((false, Accepted::default())); }
    let mut a = au.borrow_mut();
    let mut acc = a.install_trust(&state, deferred, rotate);
    if received {
        acc.send.extend(a.ask_nudge());
    }
    sent.append(&mut acc.send);
    acc.send = sent;
    Ok((ok, acc))
}

#[cfg(test)]
pub(super) async fn trust_action(
    binding: BoardBinding, au: Rc<RefCell<Auth>>, sy: Rc<SyncerCell>, session: Weak<()>, action: TrustAction,
) -> Result<(bool, Accepted), JsValue> {
    let public_error = if matches!(action, TrustAction::Revoke(_)) { SAVE_REVOKE_ERROR } else { SAVE_AUTH_ERROR };
    with_recovery_lock(binding.topic, move |lock| async move {
        update_trust_locked(&lock, binding, &au, &sy, action, &session).await
    }).await.map_err(|e| {
        web_sys::console::warn_1(&e);
        storage_error(public_error)
    })
}

pub(super) fn local_storage() -> Option<web_sys::Storage> {
    web_sys::window().and_then(|w| w.local_storage().ok().flatten())
}

/// Store `value` as `hex(postcard(value))` under `key`.
pub(crate) fn store_hex_postcard<T: serde::Serialize>(key: &str, value: &T) {
    if let Some(store) = local_storage() {
        let bytes = postcard::to_allocvec(value).unwrap_or_default();
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let _ = store.set_item(key, &hex);
    }
}

/// Read a `hex(postcard(T))` value from `key`; `None` if absent or undecodable.
pub(crate) fn load_hex_postcard<T: serde::de::DeserializeOwned>(key: &str) -> Option<T> {
    decode_hex_postcard(&local_storage()?.get_item(key).ok()??)
}

/// Decode a stored `hex(postcard(T))` value.
pub(super) fn decode_hex_postcard<T: serde::de::DeserializeOwned>(hex: &str) -> Option<T> {
    let bytes: Vec<u8> = (0..hex.len() / 2)
        .filter_map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok())
        .collect();
    postcard::from_bytes(&bytes).ok()
}

pub(super) fn trust_store_key(topic: &[u8; 32]) -> String {
    format!("{TRUST_STORE_PREFIX}{}", hex32(topic))
}

pub(super) type SyncerCell = RefCell<riftpipe_core::sync::Syncer>;

#[cfg(test)]
pub(super) type LateLockSlot = RefCell<Option<(String, futures_channel::oneshot::Sender<()>)>>;

#[cfg(test)]
thread_local! {
    pub(super) static LATE_LOCK_REQUESTED: LateLockSlot = const { RefCell::new(None) };
    pub(super) static LATE_LOCK_GRANTED: LateLockSlot = const { RefCell::new(None) };
}

/// The owner is the board session, not the tab or the spawned request task.
pub(super) struct LateLease {
    pub(super) held: Rc<std::cell::Cell<bool>>,
    abort: Option<web_sys::AbortController>,
    _release: futures_channel::oneshot::Sender<()>,
}

impl LateLease {
    pub(super) fn start(topic: [u8; 32], held: Rc<std::cell::Cell<bool>>) -> (Self, impl std::future::Future<Output = Option<LateLockGrant>>) {
        let v2_name = crate::sync::recovery::v2_lock_name(&topic);
        let late_name = crate::sync::recovery::late_lock_name(&topic);
        let abort = web_sys::AbortController::new().ok();
        let signal = abort.as_ref().map(web_sys::AbortController::signal);
        let (release, released) = futures_channel::oneshot::channel();
        let acquire = {
            let held = held.clone();
            async move {
                let signal = signal?;
                let v2_release_tx = request_shared_v2_lock(&v2_name, &signal).await?;
                let released = Rc::new(RefCell::new(Some(released)));
                fn hold_v2_until(
                    promise: js_sys::Promise,
                    v2_release_tx: futures_channel::oneshot::Sender<()>,
                ) {
                    wasm_bindgen_futures::spawn_local(async move {
                        let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
                        drop(v2_release_tx);
                    });
                }
                match request_late_lock(&late_name, true, &signal, held.clone(), released.clone()).await {
                    (Some(true), Some(late_promise)) => {
                        hold_v2_until(late_promise, v2_release_tx);
                        Some(LateLockGrant::Free)
                    }
                    (Some(false), _) => {
                        match request_late_lock(&late_name, false, &signal, held, released).await {
                            (Some(true), Some(late_promise)) => {
                                hold_v2_until(late_promise, v2_release_tx);
                                Some(LateLockGrant::AfterWait)
                            }
                            (_, Some(late_promise)) => {
                                let _ = wasm_bindgen_futures::JsFuture::from(late_promise).await;
                                drop(v2_release_tx);
                                None
                            }
                            (_, None) => None,
                        }
                    }
                    (_, Some(late_promise)) => {
                        let _ = wasm_bindgen_futures::JsFuture::from(late_promise).await;
                        drop(v2_release_tx);
                        None
                    }
                    (_, None) => None,
                }
            }
        };
        (Self { held, abort, _release: release }, acquire)
    }
}

impl Drop for LateLease {
    fn drop(&mut self) {
        self.held.set(false);
        if let Some(abort) = &self.abort { abort.abort(); }
        // Dropping _release resolves the callback promise if already granted.
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LateLockGrant { Free, AfterWait }

pub(super) async fn request_shared_v2_lock(
    name: &str,
    signal: &web_sys::AbortSignal,
) -> Option<futures_channel::oneshot::Sender<()>> {
    use futures_util::{future::{select, Either}, FutureExt};
    use wasm_bindgen::{JsCast, JsValue};
    use wasm_bindgen_futures::{future_to_promise, JsFuture};
    if signal.aborted() { return None; }
    let window = web_sys::window()?;
    let locks = js_sys::Reflect::get(&window.navigator(), &"locks".into()).ok()?;
    let request = js_sys::Reflect::get(&locks, &"request".into()).ok()?.dyn_into::<js_sys::Function>().ok()?;
    let (grant_tx, grant_rx) = futures_channel::oneshot::channel::<Option<futures_channel::oneshot::Sender<()>>>();
    let (release_tx, release_rx) = futures_channel::oneshot::channel::<()>();
    let granted = wasm_bindgen::closure::Closure::once({
        let signal = signal.clone();
        move |lock: JsValue| -> js_sys::Promise {
            if lock.is_null() || lock.is_undefined() || signal.aborted() {
                let _ = grant_tx.send(None);
                return js_sys::Promise::resolve(&JsValue::UNDEFINED);
            }
            if grant_tx.send(Some(release_tx)).is_err() {
                return js_sys::Promise::resolve(&JsValue::UNDEFINED);
            }
            future_to_promise(async move {
                let _ = release_rx.await;
                Ok(JsValue::UNDEFINED)
            })
        }
    });
    let options = js_sys::Object::new();
    js_sys::Reflect::set(&options, &"mode".into(), &"shared".into()).ok()?;
    js_sys::Reflect::set(&options, &"signal".into(), signal).ok()?;
    let request = request.call3(&locks, &name.into(), &options, granted.as_ref()).ok()?;
    match select(grant_rx, JsFuture::from(js_sys::Promise::resolve(&request))).await {
        Either::Left((grant, _)) => grant.ok().flatten(),
        Either::Right((_, grant)) => grant.now_or_never().and_then(Result::ok).flatten(),
    }
}

pub(super) async fn request_late_lock(
    name: &str,
    if_available: bool,
    signal: &web_sys::AbortSignal,
    held: Rc<std::cell::Cell<bool>>,
    released: Rc<RefCell<Option<futures_channel::oneshot::Receiver<()>>>>,
) -> (Option<bool>, Option<js_sys::Promise>) {
    use futures_util::{future::{select, Either}, FutureExt};
    use wasm_bindgen::{JsCast, JsValue};
    use wasm_bindgen_futures::{future_to_promise, JsFuture};
    if signal.aborted() { return (None, None); }
    let Some(window) = web_sys::window() else { return (None, None); };
    let Ok(locks) = js_sys::Reflect::get(&window.navigator(), &"locks".into()) else { return (None, None); };
    let Some(request) = js_sys::Reflect::get(&locks, &"request".into()).ok().and_then(|f| f.dyn_into::<js_sys::Function>().ok()) else {
        return (None, None);
    };
    let (tx, rx) = futures_channel::oneshot::channel::<bool>();
    let granted = wasm_bindgen::closure::Closure::once({
        let signal = signal.clone();
        #[cfg(test)]
        let name = name.to_owned();
        move |lock: JsValue| -> js_sys::Promise {
            if lock.is_null() || signal.aborted() {
                let _ = tx.send(false);
                return js_sys::Promise::resolve(&JsValue::UNDEFINED);
            }
            held.set(true);
            let _ = tx.send(true);
            #[cfg(test)]
            notify_late_lock(&LATE_LOCK_GRANTED, &name);
            let released = released.borrow_mut().take().expect("only one lock granted per session");
            future_to_promise(async move {
                let _ = released.await;
                Ok(JsValue::UNDEFINED)
            })
        }
    });
    let options = js_sys::Object::new();
    if if_available {
        if js_sys::Reflect::set(&options, &"ifAvailable".into(), &true.into()).is_err() {
            return (None, None);
        }
    } else if js_sys::Reflect::set(&options, &"signal".into(), signal).is_err() {
        return (None, None);
    }
    let Ok(request) = request.call3(&locks, &name.into(), &options, granted.as_ref()) else {
        return (None, None);
    };
    let promise = js_sys::Promise::resolve(&request);
    #[cfg(test)]
    if !if_available { notify_late_lock(&LATE_LOCK_REQUESTED, name); }
    // Await rejection as well as the grant. An aborted pending request never calls its callback.
    let grant = match select(rx, JsFuture::from(promise.clone())).await {
        Either::Left((grant, _)) => grant.ok(),
        Either::Right((_, grant)) => grant.now_or_never().and_then(Result::ok),
    };
    (grant, Some(promise))
}

#[cfg(test)]
pub(super) fn notify_late_lock(
    hook: &'static std::thread::LocalKey<LateLockSlot>,
    name: &str,
) {
    hook.with(|listener| {
        let mut listener = listener.borrow_mut();
        if listener.as_ref().is_some_and(|(expected, _)| expected == name) {
            let (_, ready) = listener.take().unwrap();
            let _ = ready.send(());
        }
    });
}

pub(super) fn epoch_store_key(topic: &[u8; 32]) -> String {
    format!("{EPOCH_STORE_PREFIX}{}", hex32(topic))
}
pub(super) fn ask_store_key(topic: &[u8; 32]) -> String {
    format!("{ASK_STORE_PREFIX}{}", hex32(topic))
}

pub(super) fn persist_ask(topic: &[u8; 32], req: &JoinRequest) {
    if let Some(store) = local_storage() {
        let _ = store.set_item(&ask_store_key(topic), &req.encode());
    }
}

pub(super) fn load_ask(topic: &[u8; 32]) -> Option<JoinRequest> {
    JoinRequest::decode(&local_storage()?.get_item(&ask_store_key(topic)).ok()??)
}

pub(super) fn forget_ask(topic: &[u8; 32]) {
    if let Some(store) = local_storage() {
        let _ = store.remove_item(&ask_store_key(topic));
    }
}

pub(super) fn delegation_store_key(topic: &[u8; 32]) -> String {
    format!("{DELEGATION_STORE_PREFIX}{}", hex32(topic))
}

pub(super) fn persist_delegation(topic: &[u8; 32], d: &ClaimDelegation) {
    store_hex_postcard(&delegation_store_key(topic), d);
}

pub(super) fn load_delegation(binding: &BoardBinding, me: &[u8; 32]) -> Option<ClaimDelegation> {
    let creator = binding.creator?;
    let d: ClaimDelegation = load_hex_postcard(&delegation_store_key(&binding.topic))?;
    if d.delegate == *me && d.verify(&binding.topic, &creator) {
        Some(d)
    } else {
        None
    }
}

pub(super) fn clear_delegation(topic: &[u8; 32]) {
    if let Some(store) = local_storage() {
        let _ = store.remove_item(&delegation_store_key(topic));
    }
}

/// Content address of a trust entry (dedups the persisted union).
#[cfg(test)]
pub(super) fn trust_entry_id(e: &TrustEntry) -> [u8; 32] {
    trust_id(e)
}

/// Persist the trust log for `topic` so a claimed board — and its author +
/// grants — survives a reload. Read-union-write: another tab may have stored
/// entries we haven't seen (a revoke), and overwriting would roll them back.
pub(super) fn persist_trust_entries(topic: &[u8; 32], entries: &[TrustEntry]) {
    let key = trust_store_key(topic);
    let stored = load_hex_postcard::<Vec<TrustEntry>>(&key).unwrap_or_default();
    store_hex_postcard(&key, &union_by(stored, entries, trust_id));
}

/// The trust log persisted for `topic`. Else a one-time look at the legacy
/// board-unscoped log, on this browser's own hosted board only
/// (`H(persisted board secret)`): it was written by whichever board was open
/// last (hosted OR joined), so it is migrated only if its founder is `me` (a
/// board this device claimed); any other founder's log could lock the host out
/// of its own board, so it's dropped and gossip restores the real one. Either
/// way the legacy key is removed. Else empty.
pub(super) fn load_trust_entries(binding: &BoardBinding, me: &[u8; 32], migrate: bool) -> Vec<TrustEntry> {
    let topic = &binding.topic;
    if let Some(entries) = load_hex_postcard::<Vec<TrustEntry>>(&trust_store_key(topic)) {
        return entries;
    }
    // A creator-bound (v2) board never migrates the unscoped pre-v2 legacy log: its
    // `Genesis` entry can't satisfy this board's `BoundGenesis` rules anyway.
    if binding.creator.is_some() {
        return Vec::new();
    }
    let own_board = crate::sync::tree_sync::persisted_board_secret().is_some_and(|s| &s.topic() == topic);
    if !own_board {
        return Vec::new();
    }
    let Some(entries) = load_hex_postcard::<Vec<TrustEntry>>(LEGACY_TRUST_STORE_KEY) else {
        return Vec::new();
    };
    if migrate {
        if let Some(store) = local_storage() { let _ = store.remove_item(LEGACY_TRUST_STORE_KEY); }
    }
    let mut legacy = TrustLog::new();
    legacy.set_board(BoardBinding::legacy(*topic));
    for e in &entries {
        legacy.apply(e.clone());
    }
    if legacy.founder() != Some(*me) {
        return Vec::new();
    }
    if migrate { persist_trust_entries(topic, &entries); }
    entries
}

/// The legacy board-unscoped trust log's founder: `None` if there is no legacy
/// log, `Some(None)` if it has no (valid) genesis.
pub(crate) fn legacy_trust_founder() -> Option<Option<[u8; 32]>> {
    let entries = load_hex_postcard::<Vec<TrustEntry>>(LEGACY_TRUST_STORE_KEY)?;
    let mut legacy = TrustLog::new();
    legacy.set_board(BoardBinding::legacy([0; 32]));
    for e in entries {
        legacy.apply(e);
    }
    Some(legacy.founder())
}

/// Persist the accepted epoch announces for `topic` (never raw keys).
/// Read-union-write, like [`persist_trust_entries`] (announces are unique by
/// signature).
pub(super) fn persist_epochs(topic: &[u8; 32], announces: &[EpochAnnounce]) {
    let key = epoch_store_key(topic);
    let stored = load_hex_postcard::<Vec<EpochAnnounce>>(&key).unwrap_or_default();
    store_hex_postcard(&key, &union_by(stored, announces, announce_id));
}

/// The epoch announces persisted for `topic`.
pub(super) fn load_epochs(topic: &[u8; 32]) -> Vec<EpochAnnounce> {
    load_hex_postcard(&epoch_store_key(topic)).unwrap_or_default()
}

/// localStorage: `riftpipe:peers:<hex topic>` = hex(postcard(PeerBook)).
pub(super) const PEERS_STORE_PREFIX: &str = "riftpipe:peers:";

pub(super) fn peers_store_key(topic: &[u8; 32]) -> String {
    format!("{PEERS_STORE_PREFIX}{}", hex32(topic))
}

/// The peers remembered for board `topic` (an empty book if none or corrupt).
pub(crate) fn load_peer_book(topic: &[u8; 32]) -> PeerBook {
    load_hex_postcard::<PeerBook>(&peers_store_key(topic))
        .filter(|b| b.topic() == *topic)
        .unwrap_or_else(|| PeerBook::new(*topic))
}

pub(super) fn persist_peer_book(book: &PeerBook) {
    store_hex_postcard(&peers_store_key(&book.topic()), book);
}


pub(super) fn hex32(b: &[u8; 32]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}
