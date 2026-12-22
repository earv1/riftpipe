//! Active gossip session handle (`GossipTreeSync`), crate-internal active-session facade, and JS exports.

use super::auth::{
    storage_error, Auth, CLAIM_CREATOR_ONLY_ERROR, CLAIM_SYNCING_ERROR, SAVE_AUTH_ERROR,
    SAVE_REVOKE_ERROR,
};
use super::loop_driver::{
    dispatch_auth_change, dispatch_mesh_event, notify_auth_change, status_json, Out,
    StorageListener, WindowListener, IDLE_STATUS,
};
use super::node::Node;
use super::store::{hex32, persist_delegation, LateLease, TrustAction};
use super::text_recovery::{MeshText, Publish};
use crate::sync::recovery::TextInput;
use riftpipe_core::security::epoch::AccessMode;
use riftpipe_core::security::identity::{ClaimDelegation, Role};
use riftpipe_core::security::onboard::JoinRequest;
use riftpipe_core::security::passkey::{PasskeyAssertion, PasskeyCredential};
use riftpipe_core::sync::outqueue::{coalesce_key, Scope};
use riftpipe_core::sync::MeshMsg;
use riftpipe_core::sync::session::MeshSession;
use std::rc::{Rc, Weak};
use wasm_bindgen::JsValue;

/// File-tree sync over the gossip mesh. Local pushes broadcast to everyone; received
/// messages merge via the N-peer-safe `Syncer`. A new neighbor is caught up via a
/// Hello-first diff (paced bulk replies) plus periodic StateDigest convergence checks.
/// Tracks direct neighbors + a gossiped routing map.
/// Trigger sent into the browser mesh loop to schedule an on-demand board-server wake.
#[derive(Clone, Copy, Debug)]
pub(super) enum WakeTrigger {
    Edit,
    RequestAccess,
}

pub struct GossipTreeSync {
    pub(super) syncer: std::rc::Rc<std::cell::RefCell<riftpipe_core::sync::Syncer>>,
    /// The board this sync's durable records save under (see `opfs::queue_record`).
    pub(super) topic: [u8; 32],
    /// The one outbound queue (drained by one task; see [`spawn_drain`]).
    pub(super) out: Out,
    /// Shared sans-I/O gossip session state machine (`neighbors`, `routing`,
    /// `versions`, `status`, `stats`, anti-entropy, reconnect backoff, assembler).
    pub(super) mesh: Rc<std::cell::RefCell<MeshSession>>,
    /// Device-linking auth (shared with the recv task): signs pushes and gates
    /// incoming writes.
    pub(super) auth: std::rc::Rc<std::cell::RefCell<Auth>>,
    pub(super) session: Rc<()>,
    pub(super) _late_lease: LateLease,
    pub(super) text: Rc<MeshText>,
    pub(super) _recovery_wake: Option<crate::sync::recovery::WakeListener>,
    /// Feeds sibling tabs' persisted trust/epoch changes into `auth`.
    pub(super) _storage: Option<StorageListener>,
    /// The page's endpoint this sync's topic is subscribed on (kept bound past it).
    pub(super) _node: Node,
    /// Dropped ⇒ the receive task ends ⇒ both gossip handles drop ⇒ the topic is left.
    pub(super) _stop: futures_channel::oneshot::Sender<()>,
    /// Wakes the receive loop to trigger a manual resync (`MeshInput::ManualResync`).
    pub(super) resync_tx: futures_channel::mpsc::UnboundedSender<()>,
    /// Board secret capability (used for on-demand server wake MACs and admin enrollment).
    pub(super) board_secret: Option<riftpipe_core::security::crypto::BoardSecret>,
    /// Optional unverified `ServerHint` carried in the `t2.` invite link or set on an unclaimed board.
    pub(super) server_hint: Rc<std::cell::RefCell<Option<riftpipe_core::security::ticket::ServerHint>>>,
    /// Timestamp (ms) of the last confirmed server sync (from head-check or settled wake).
    pub(super) last_server_sync_ms: Rc<std::cell::Cell<Option<u64>>>,
    /// Channel to notify the receive loop of local edits or explicit wake triggers.
    pub(super) wake_trigger_tx: futures_channel::mpsc::UnboundedSender<WakeTrigger>,
    /// Whether this browser hosts the board (controls `riftpipe:host-ticket` updates).
    pub(super) is_host: bool,
    /// `window` "online"/"offline" listeners, removed when dropped.
    pub(super) _online: Option<WindowListener>,
    pub(super) _offline: Option<WindowListener>,
}

/// Persist `path`'s durable record after a LOCAL write of `written` (the app wrote
/// the file, then pushed) — before the broadcast.
fn save_local_record(
    topic: [u8; 32],
    sy: &std::cell::RefCell<riftpipe_core::sync::Syncer>,
    path: &str,
    written: &[u8],
) {
    if let Some(rec) = sy.borrow().durable(path) {
        crate::storage::opfs::queue_local_record(topic, &rec, written);
    }
}

/// Persist `path`'s tombstone record after a LOCAL delete (the app removed the file,
/// then pushed) — before the broadcast.
fn save_local_delete_record(topic: [u8; 32], sy: &std::cell::RefCell<riftpipe_core::sync::Syncer>, path: &str) {
    if let Some(rec) = sy.borrow().durable(path) {
        crate::storage::opfs::queue_local_delete_record(topic, &rec);
    }
}

/// A fresh per-session agent id for the eg-walker text CRDTs — unique per tab
/// session so concurrent edits from the same device (e.g. two tabs) still get
/// distinct origins. Tests only: the app authors under [`device_gossip_agent`].
#[cfg(test)]
pub(crate) fn gossip_agent() -> String {
    format!("g{:016x}", crate::sync::tree_sync::random_u64())
}

/// A device-bound per-session agent (maintainer/plans/plan-provenance.md): `d<tag>.<random 64-bit session>`.
pub(crate) fn device_gossip_agent(device: &riftpipe_core::security::identity::DeviceKey) -> String {
    riftpipe_core::security::provenance::device_agent(&device.id(), crate::sync::tree_sync::random_u64())
}


impl GossipTreeSync {

    pub fn push_text(&self, path: &str, content: &str) {
        let (lane, path, content) = (self.text.clone(), path.to_owned(), content.to_owned());
        wasm_bindgen_futures::spawn_local(async move {
            let _ = lane.produce(path, TextInput::Save(content)).await;
        });
        let _ = self.wake_trigger_tx.unbounded_send(WakeTrigger::Edit);
    }

    /// A local `.png` write: its changed tiles, swarm-wide, one message per ~1 MiB patch. A
    /// stale copy (it predates tiles a peer's merge replaced) keeps those tiles, and the merged
    /// image is written back over it. `false` (nothing ships) if the bytes aren't a decodable
    /// PNG.
    pub fn push_image(&self, path: &str, bytes: &[u8]) -> bool {
        let out = self.syncer.borrow_mut().local_image_outcome(path, bytes);
        crate::storage::opfs::land_local_image(self.topic, path, !out.undecodable, out.write_back.clone());
        if !out.msgs.is_empty() || out.write_back.is_some() {
            save_local_record(self.topic, &self.syncer, path, out.write_back.as_deref().unwrap_or(bytes));
        }
        for msg in out.msgs {
            let mm = self.auth.borrow().sign(msg);
            if let Some(mm) = mm {
                self.out.swarm(&mm);
            }
        }
        if !out.undecodable {
            let _ = self.wake_trigger_tx.unbounded_send(WakeTrigger::Edit);
        }
        !out.undecodable
    }

    pub fn push_lww(&self, path: &str, bytes: &[u8]) {
        let now = js_sys::Date::now() as u64;
        let msg = self.syncer.borrow_mut().local_lww(path, bytes.to_vec(), now);
        save_local_record(self.topic, &self.syncer, path, bytes);
        // A queued, unsent LWW update for this path is superseded by this one.
        let key = coalesce_key(&msg);
        let mm = self.auth.borrow().sign(msg);
        if let Some(mm) = mm {
            self.out.push(Scope::Swarm, key, &mm);
            let _ = self.wake_trigger_tx.unbounded_send(WakeTrigger::Edit);
        }
    }

    /// Append `payload` to the `.wal` log `path` as one frame: rewrite the file from the
    /// frames and broadcast the frame swarm-wide. `true` iff it was framed AND sent live;
    /// `false` if it isn't a valid append, or if we can't sign here yet (a claimed board we
    /// aren't authorized on: the frame is kept and goes out with a later catch-up).
    pub fn push_wal(&self, path: &str, payload: &str) -> bool {
        let msg = self.syncer.borrow_mut().local_wal(path, &[payload]);
        let Some(msg) = msg else { return false };
        self.queue_wal_file(path);
        let mm = self.auth.borrow().sign(msg);
        match mm {
            Some(mm) => {
                self.out.swarm(&mm);
                let _ = self.wake_trigger_tx.unbounded_send(WakeTrigger::Edit);
                true
            }
            None => false,
        }
    }

    /// The app wrote the `.wal` file `path` as `text` (a snapshot): frame its raw lines,
    /// rewrite the file if that changed it, and broadcast any new frames.
    pub fn push_wal_snapshot(&self, path: &str, text: &str) {
        let (rewrite, out) = self.observe_wal(path, text);
        if rewrite {
            let p = path.to_string();
            crate::storage::opfs::queue_merged_file(self.topic, path.into(), out.into_bytes(), move || {
                crate::sync::tree_sync::dispatch_file_changed(&p)
            });
        }
    }

    /// Observe `.wal` file `path`'s current `text`: broadcast any new frames (raw lines just
    /// framed) and return `(rewrite, the text the file should hold)`.
    pub fn observe_wal(&self, path: &str, text: &str) -> (bool, String) {
        let obs = self.syncer.borrow_mut().wal_observe(path, text);
        if let Some(msg) = obs.msg {
            let mm = self.auth.borrow().sign(msg);
            if let Some(mm) = mm {
                self.out.swarm(&mm);
                let _ = self.wake_trigger_tx.unbounded_send(WakeTrigger::Edit);
            }
        }
        (obs.rewrite, obs.text)
    }

    /// Queue `path`'s `.wal` file as the syncer's frames in agreed order.
    fn queue_wal_file(&self, path: &str) {
        let text = self.syncer.borrow().wal_text(path).unwrap_or_default();
        let p = path.to_string();
        crate::storage::opfs::queue_merged_file(self.topic, path.into(), text.into_bytes(), move || {
            crate::sync::tree_sync::dispatch_file_changed(&p)
        });
    }

    /// Tombstone `path` (the app already removed the file) and broadcast its `Delete`
    /// swarm-wide, like any local edit.
    pub fn push_delete(&self, path: &str) {
        if riftpipe_core::sync::is_text_path(path) {
            let (lane, path) = (self.text.clone(), path.to_owned());
            wasm_bindgen_futures::spawn_local(async move {
                let _ = lane.produce(path, TextInput::Remove).await;
            });
        } else {
            let msg = self.syncer.borrow_mut().local_delete(path);
            let Some(msg) = msg else { return };
            let key = coalesce_key(&msg);
            save_local_delete_record(self.topic, &self.syncer, path);
            if let Some(mm) = self.auth.borrow().sign(msg) { self.out.push(Scope::Swarm, key, &mm); }
        }
        let _ = self.wake_trigger_tx.unbounded_send(WakeTrigger::Edit);
    }

    /// Ask to become a writer on a locked board — broadcast a join request
    /// signed with display name `name`, so the owner sees it and can approve.
    /// `false` when there's nothing to ask (open board, or already authorized).
    pub fn request_access(&self, name: &str) -> bool {
        match self.auth.borrow_mut().request_access(name) {
            Some(m) => {
                self.out.swarm(&m);
                let _ = self.wake_trigger_tx.unbounded_send(WakeTrigger::RequestAccess);
                true
            }
            None => false,
        }
    }

    /// Pending access requests awaiting our approval, as a JSON array of
    /// `{device, name, safety}` — what the owner's "someone asked" inbox renders.
    pub fn pending_requests(&self) -> String {
        let a = self.auth.borrow();
        let items: Vec<serde_json::Value> = a
            .pending()
            .iter()
            .map(|r| {
                serde_json::json!({
                    "device": hex32(&r.device_id),
                    "name": r.name,
                    "safety": r.safety_code(),
                })
            })
            .collect();
        serde_json::to_string(&items).unwrap_or_else(|_| "[]".into())
    }

    /// Authorized devices as a JSON array of `{device, role, founder, me}`
    /// (`role` is `"admin"` or `"member"`) — the owner's members list.
    pub fn members(&self) -> String {
        let a = self.auth.borrow();
        let founder = a.trust().founder();
        let me = a.my_id();
        let items: Vec<serde_json::Value> = a
            .members()
            .into_iter()
            .map(|(device, role)| {
                serde_json::json!({
                    "device": hex32(&device),
                    "role": match role {
                        Role::Admin => "admin",
                        Role::Member => "member",
                        Role::Viewer => "viewer",
                        Role::Drop => "drop",
                    },
                    "founder": founder == Some(device),
                    "me": device == me,
                })
            })
            .collect();
        serde_json::to_string(&items).unwrap_or_else(|_| "[]".into())
    }

    /// JSON snapshot for the UI: `{locked, device, authorized, isAuthor, author,
    /// requested, myRequest, canRead, canWrite, access, epoch, isAdmin, passkeys, passkeyHere}` —
    /// `requested` is true once we've asked and are still waiting, and `myRequest` is then
    /// `{name, safety}` (the signed name and the safety code the owner sees; else null); `canRead` is false
    /// on a Restricted board until this device is wrapped into the latest epoch (or
    /// after it was removed); `access` is the general-access dial (`"restricted"`,
    /// `"viewer"` or `"editor"`); `canWrite` is whether our edits go out (false for a
    /// non-member on a Viewer or Restricted board); `epoch` is the latest epoch seq we hold (0 = none); `passkeys` is
    /// how many registered passkeys can link a device from this page's relying
    /// party (hostname; their registrant still an Admin); `passkeyHere` is
    /// `passkeys > 0`.
    pub fn auth_state(&self) -> String {
        let a = self.auth.borrow();
        let host = web_sys::window().and_then(|w| w.location().hostname().ok()).unwrap_or_default();
        serde_json::json!({
            "locked": a.locked(),
            "device": hex32(&a.my_id()),
            "authorized": a.authorized(),
            "isAuthor": a.is_author(),
            "author": a.trust().founder().map(|f| hex32(&f)).unwrap_or_default(),
            "requested": a.my_request().is_some(),
            "myRequest": a.my_request().map(|r| serde_json::json!({ "name": r.name, "safety": r.safety_code() })),
            "canRead": a.can_read(),
            "canWrite": a.can_write(),
            "access": a.mode().as_str(),
            "epoch": a.epochs().latest_held_seq().unwrap_or(0),
            "isAdmin": a.is_admin(),
            "passkeys": a.passkeys_for(&host).len(),
            "passkeyHere": !a.passkeys_for(&host).is_empty(),
            "canClaim": a.can_claim(),
            "creator": a.binding().creator.map(|c| hex32(&c)).unwrap_or_default(),
            "delegated": a.delegation().is_some(),
            "inboxOverflow": a.inbox_overflow(),
            "server": crate::wake::resolve_active_server(
                a.locked(),
                a.trust(),
                self.server_hint.borrow().as_ref(),
                crate::wake::allow_dev_urls(),
            )
            .map(|s| serde_json::json!({
                "wakeUrl": s.wake_url,
                "headBaseUrl": s.head_base_url,
                "endpointId": hex32(&s.endpoint_id),
                "deviceId": s.device_id.map(|d| hex32(&d)),
                "trusted": s.trusted,
            })),
            "lastServerSyncMs": self.last_server_sync_ms.get(),
        })
        .to_string()
    }

    /// Direct neighbors in the swarm (this peer's connected peers), as hex ids.
    pub fn peers(&self) -> Vec<String> {
        self.mesh.borrow().neighbors().iter().map(hex32).collect()
    }

    /// Protocol-version status as JSON: our version, every peer's known (or
    /// deduced-v0) version, and the mismatched subset.
    pub fn protocol_status(&self) -> String {
        let mesh = self.mesh.borrow();
        let vs = mesh.versions();
        let peers: std::collections::BTreeMap<String, u32> =
            vs.peers().into_iter().map(|p| (hex32(&p.id), p.proto)).collect();
        let mismatched: Vec<String> = vs.mismatched().iter().map(|p| hex32(&p.id)).collect();
        serde_json::json!({
            "ours": riftpipe_core::sync::PROTOCOL_VERSION,
            "peers": peers,
            "mismatched": mismatched,
        })
        .to_string()
    }

    /// The gossiped routing map: `id -> [neighbor ids]` across the whole mesh.
    pub fn routing_map(&self) -> std::collections::BTreeMap<String, Vec<String>> {
        self.mesh
            .borrow()
            .routing()
            .iter()
            .map(|(k, v)| (hex32(k), v.iter().map(hex32).collect()))
            .collect()
    }

    /// Live connection status, as JSON `{"state":…,"peers":n}` (see [`status_json`]).
    pub fn status(&self) -> String {
        let (s, n) = self.mesh.borrow().status();
        status_json(s, n)
    }

    /// Anti-entropy + outbound-queue counters as JSON (diagnostics; see
    /// [`riftpipe_core::sync::session::MeshStats`]).
    pub fn stats_json(&self) -> String {
        let s = self.mesh.borrow().stats_with_queue(&self.out.q.borrow());
        serde_json::json!({
            "aeSent": s.ae.sent,
            "aeSkipped": s.ae.skipped,
            "aeResets": s.ae.resets,
            "losses": s.ae.losses,
            "lagged": s.lagged,
            "evictions": s.evictions,
            "shed": s.shed,
            "coalesced": s.coalesced,
            "queued": s.queued,
        })
        .to_string()
    }

    /// Trigger a manual resync (`Hello` + `ResyncRequest` + paced full resend).
    pub fn resync(&self) {
        let _ = self.resync_tx.unbounded_send(());
    }
}

thread_local! {
    /// The active gossip tree sync, if the app is on the mesh transport.
    pub(super) static GOSSIP: std::cell::RefCell<Option<GossipTreeSync>> = const { std::cell::RefCell::new(None) };
}

/// Install the active gossip sync (replacing any prior one).
pub(crate) fn set_active(bs: GossipTreeSync) {
    GOSSIP.with(|c| *c.borrow_mut() = Some(bs));
    notify_auth_change();
}

/// Tear down the active sync: its receive task stops and the topic is left. The
/// page's `Node` (endpoint) stays bound for the next board.
pub(crate) fn clear_active() {
    crate::security::invite::stop_listening();
    let old = GOSSIP.with(|c| c.borrow_mut().take());
    if let Some(old) = old {
        old.text.set_catch_up_held(false);
        drop(old);
        dispatch_mesh_event("riftpipe:mesh-status", IDLE_STATUS);
        notify_auth_change();
    }
}

/// Whether a gossip sync is active (for any board).
pub(crate) fn is_active() -> bool {
    GOSSIP.with(|c| c.borrow().is_some())
}

/// Route a text push to the mesh if active; `true` if it was handled.
pub(crate) fn try_push_text(path: &str, content: &str) -> bool {
    GOSSIP.with(|c| match c.borrow().as_ref() {
        Some(bs) => {
            bs.push_text(path, content);
            true
        }
        None => false,
    })
}

/// Route an image push to the mesh if active: `Some(decodable)` if it was handled.
pub(crate) fn try_push_image(path: &str, bytes: &[u8]) -> Option<bool> {
    GOSSIP.with(|c| c.borrow().as_ref().map(|bs| bs.push_image(path, bytes)))
}

/// Route a structural push to the mesh if active; `true` if it was handled.
pub(crate) fn try_push_lww(path: &str, bytes: &[u8]) -> bool {
    GOSSIP.with(|c| match c.borrow().as_ref() {
        Some(bs) => {
            bs.push_lww(path, bytes);
            true
        }
        None => false,
    })
}

/// Route a delete push to the mesh if active; `true` if it was handled.
pub(crate) fn try_push_delete(path: &str) -> bool {
    GOSSIP.with(|c| match c.borrow().as_ref() {
        Some(bs) => {
            bs.push_delete(path);
            true
        }
        None => false,
    })
}

/// Route a `.wal` append to the mesh if active: `Some(framed)`, or `None` if no mesh sync.
pub(crate) fn try_push_wal(path: &str, payload: &str) -> Option<bool> {
    GOSSIP.with(|c| c.borrow().as_ref().map(|bs| bs.push_wal(path, payload)))
}

/// Route a `.wal` snapshot (the app wrote the file) to the mesh if active; `true` if handled.
pub(crate) fn try_push_wal_snapshot(path: &str, text: &str) -> bool {
    GOSSIP.with(|c| match c.borrow().as_ref() {
        Some(bs) => {
            bs.push_wal_snapshot(path, text);
            true
        }
        None => false,
    })
}

/// Observe board `topic`'s `.wal` file `path` (current `text`) against the active mesh sync —
/// see [`GossipTreeSync::observe_wal`]; `None` if no mesh sync is active for that board.
pub(crate) fn try_observe_wal(topic: [u8; 32], path: &str, text: &str) -> Option<(bool, String)> {
    GOSSIP.with(|c| c.borrow().as_ref().filter(|bs| bs.topic == topic).map(|bs| bs.observe_wal(path, text)))
}

/// The active mesh sync's agreed frames of `.wal` log `path` on board `topic`; `None` if no
/// mesh sync is active for that board.
pub(crate) fn try_wal_entries(topic: [u8; 32], path: &str) -> Option<Vec<riftpipe_core::file_types::wal::Frame>> {
    GOSSIP.with(|c| {
        c.borrow()
            .as_ref()
            .filter(|bs| bs.topic == topic)
            .map(|bs| bs.syncer.borrow().wal_entries(path))
    })
}

/// Whether the active mesh sync holds a tombstone for `path` on board `topic`; `None` if no mesh
/// sync is active for that board.
pub(crate) fn try_is_tombstoned(topic: [u8; 32], path: &str) -> Option<bool> {
    GOSSIP.with(|c| {
        c.borrow().as_ref().filter(|bs| bs.topic == topic).map(|bs| bs.syncer.borrow().is_tombstoned(path))
    })
}

/// The blake3 of the bytes the active mesh sync holds for `path` on board `topic` (`Some(None)`:
/// it holds nothing for the path); `None` if no mesh sync is active for that board.
pub(crate) fn try_held_disk(topic: [u8; 32], path: &str) -> Option<Option<[u8; 32]>> {
    GOSSIP.with(|c| {
        c.borrow().as_ref().filter(|bs| bs.topic == topic).map(|bs| bs.syncer.borrow().durable(path).map(|d| d.disk))
    })
}

pub(crate) fn active_session() -> Weak<()> {
    GOSSIP.with(|c| c.borrow().as_ref().map(|bs| Rc::downgrade(&bs.session)).unwrap_or_default())
}

async fn active_trust(session: Weak<()>, action: TrustAction) -> Result<bool, JsValue> {
    let captured = GOSSIP.with(|c| c.borrow().as_ref().filter(|bs| session.ptr_eq(&Rc::downgrade(&bs.session)))
        .map(|bs| bs.text.clone()));
    let Some(text) = captured else { return Ok(false) };
    lane_trust(text, action).await
}

/// Take a local trust action on the session's lane. A claim on a board this session joined by a
/// link is refused with [`CLAIM_SYNCING_ERROR`] until it has caught up (see `CatchUpSource`).
pub(super) async fn lane_trust(text: Rc<MeshText>, action: TrustAction) -> Result<bool, JsValue> {
    if matches!(action, TrustAction::Claim | TrustAction::ClaimPasskey(_)) {
        if text.claim_creator_blocked() {
            return Err(JsValue::from_str(CLAIM_CREATOR_ONLY_ERROR));
        }
        if text.claim_waits_for_catch_up() {
            return Err(JsValue::from_str(CLAIM_SYNCING_ERROR));
        }
    }
    let public_error = if matches!(action, TrustAction::Revoke(_)) { SAVE_REVOKE_ERROR } else { SAVE_AUTH_ERROR };
    text.process(action, None, None, Publish::None).await.map(|(ok, _)| ok).map_err(|e| {
        web_sys::console::warn_1(&e);
        storage_error(public_error)
    })
}

pub(crate) async fn try_produce_text(topic: [u8; 32], path: String, input: TextInput) -> Option<Result<bool, JsValue>> {
    let lane = GOSSIP.with(|c| c.borrow().as_ref().filter(|bs| bs.topic == topic).map(|bs| bs.text.clone()))?;
    Some(lane.produce(path, input).await)
}

pub(crate) async fn active_lock() -> Result<bool, JsValue> {
    active_trust(active_session(), TrustAction::Claim).await
}

/// `Err(`[`CLAIM_SYNCING_ERROR`]`)` while a claim on the active board must wait for the link's
/// host — checked before a passkey claim prompts for a passkey.
pub(crate) fn active_claim_ready() -> Result<bool, JsValue> {
    GOSSIP.with(|c| {
        let guard = c.borrow();
        let Some(bs) = guard.as_ref() else {
            return Ok(false);
        };
        let (locked, is_admin, creator_blocked) = {
            let a = bs.auth.borrow();
            (a.locked(), a.is_admin(), a.binding().creator.is_some() && !a.can_claim())
        };
        if locked {
            return Ok(is_admin);
        }
        if creator_blocked {
            return Err(JsValue::from_str(CLAIM_CREATOR_ONLY_ERROR));
        }
        if bs.text.claim_waits_for_catch_up() {
            return Err(JsValue::from_str(CLAIM_SYNCING_ERROR));
        }
        Ok(true)
    })
}

pub(crate) async fn active_grant(device: [u8; 32]) -> Result<bool, JsValue> {
    active_trust(active_session(), TrustAction::Grant(device)).await
}

pub(crate) async fn active_set_access(mode: AccessMode) -> Result<bool, JsValue> {
    active_trust(active_session(), TrustAction::Access(mode)).await
}

pub(crate) async fn active_revoke(device: [u8; 32]) -> Result<bool, JsValue> {
    active_trust(active_session(), TrustAction::Revoke(device)).await
}
fn decode_hex32_js(s: &str, label: &str) -> Result<[u8; 32], JsValue> {
    let s = s.trim();
    if s.len() != 64 {
        return Err(JsValue::from_str(&format!("invalid {label} hex length")));
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)
            .map_err(|_| JsValue::from_str(&format!("invalid {label} hex")))?;
    }
    Ok(out)
}

/// Dispatch a `riftpipe:host-ticket` CustomEvent on `window` so apps replace their hosted link
/// immediately when a board server hint is added or removed.
fn dispatch_host_ticket(ticket: &str) {
    if ticket.is_empty() {
        return;
    }
    if let Some(w) = web_sys::window() {
        let init = web_sys::CustomEventInit::new();
        init.set_detail(&JsValue::from_str(ticket));
        if let Ok(ev) = web_sys::CustomEvent::new_with_event_init_dict("riftpipe:host-ticket", &init) {
            let _ = w.dispatch_event(&ev);
        }
    }
}

fn is_session_active(session: &Weak<()>) -> bool {
    GOSSIP.with(|c| {
        c.borrow()
            .as_ref()
            .is_some_and(|bs| session.ptr_eq(&Rc::downgrade(&bs.session)))
    })
}

/// Enroll the active board on an on-demand board server (`GET /info` -> trust update -> `POST /admin/boards` -> seed wake).
pub(crate) async fn active_add_server(wake_url: String, admin_token: String) -> Result<String, JsValue> {
    let captured = GOSSIP.with(|c| {
        c.borrow().as_ref().map(|bs| {
            (
                Rc::downgrade(&bs.session),
                bs.board_secret,
                bs.topic,
                bs.text.clone(),
                bs.auth.clone(),
                bs._node.clone(),
                bs.server_hint.clone(),
                bs.last_server_sync_ms.clone(),
                bs.is_host,
            )
        })
    });
    let Some((session, board_secret, _topic, text, auth, node, server_hint, last_server_sync_ms, is_host)) = captured else {
        return Err(JsValue::from_str("no active board session"));
    };
    let Some(board_secret) = board_secret else {
        return Err(JsValue::from_str("active session has no board secret"));
    };
    let allow_dev = crate::wake::allow_dev_urls();
    let info = crate::wake::fetch_server_info(&wake_url, allow_dev)
        .await
        .map_err(|e| JsValue::from_str(&e.to_string()))?;
    if !is_session_active(&session) {
        return Err(JsValue::from_str("board session changed while fetching server info"));
    }
    let device_id = decode_hex32_js(&info.device_id, "server device_id")?;
    let enc_pubkey = decode_hex32_js(&info.enc_pubkey, "server enc_pubkey")?;
    let endpoint_id = decode_hex32_js(&info.endpoint_id, "server endpoint_id")?;
    let spec = riftpipe_core::security::identity::ServerSpec {
        wake_url: wake_url.clone(),
        head_base_url: info.head_base_url.clone(),
        endpoint_id,
        device_id,
    };
    let locked = auth.borrow().locked();
    if locked && !auth.borrow().is_admin() {
        return Err(JsValue::from_str("only an admin can add a server to a claimed board"));
    }
    let (claimed, trust_entries, seed_device_id, device_key) = {
        let a = auth.borrow();
        let claimed = a.locked();
        let entries = if claimed { Some(a.trust_entries().to_vec()) } else { None };
        let dk = riftpipe_core::security::identity::DeviceKey::from_seed(&a.identity().seed());
        (claimed, entries, Some(hex32(&a.my_id())), dk)
    };
    let addr = node.addr();
    let ticket = crate::network::iroh_link::ticket_of_with_server(
        &board_secret,
        &addr,
        Some(&spec),
        allow_dev,
    );
    let req = crate::wake::EnrollBoardRequest {
        ticket: ticket.clone(),
        claimed,
        trust_entries,
        seed_device_id,
    };
    // Enroll via POST /admin/boards BEFORE mutating TrustLog so a wrong ADMIN_TOKEN
    // or network error never pollutes the board's trust log with an unreachable server.
    let enrolled = crate::wake::enroll_board_admin(&wake_url, &admin_token, &req, allow_dev)
        .await
        .map_err(|e| JsValue::from_str(&e.to_string()))?;
    if !is_session_active(&session) {
        return Err(JsValue::from_str("board session changed while enrolling server"));
    }
    if auth.borrow().locked() {
        auth.borrow_mut().learn_enc_pub(
            device_id,
            enc_pubkey,
        );
        let ok = lane_trust(text.clone(), TrustAction::AddServer(spec.clone())).await?;
        if !ok {
            return Err(JsValue::from_str("failed to record server in board trust log"));
        }
        if !is_session_active(&session) {
            return Err(JsValue::from_str("board session changed while recording server"));
        }
    } else {
        *server_hint.borrow_mut() = Some(riftpipe_core::security::ticket::ServerHint {
            wake_url: spec.wake_url.clone(),
            head_base_url: spec.head_base_url.clone(),
            endpoint_id: spec.endpoint_id,
        });
    }
    if is_host {
        dispatch_host_ticket(&ticket);
    }
    notify_auth_change();
    // Perform the initial authoritative "device" seed wake immediately so both claimed and
    // unclaimed boards satisfy the server's pre-seed gate (`meta.auth_caught_up = true`)
    // and publish the initial public head object before `addServer` resolves.
    let seed_active = crate::wake::ActiveServer {
        wake_url: spec.wake_url.clone(),
        head_base_url: spec.head_base_url.clone(),
        endpoint_id: spec.endpoint_id,
        device_id: Some(spec.device_id),
        trusted: true,
    };
    let outcome = crate::wake::send_wake(
        &seed_active,
        &board_secret,
        Some(&device_key),
        &addr,
        crate::wake::WakeReason::Edit,
        allow_dev,
    )
    .await
    .map_err(|e| JsValue::from_str(&format!("server enrolled, but initial sync wake failed: {e}")))?;
    let saved = matches!(
        outcome,
        crate::wake::WakeOutcome::Settled { saved: true, .. }
            | crate::wake::WakeOutcome::Timeout { saved: true, .. }
            | crate::wake::WakeOutcome::NoPeer { saved: true }
    );
    if saved && is_session_active(&session) {
        last_server_sync_ms.set(Some(js_sys::Date::now() as u64));
        notify_auth_change();
    }

    Ok(serde_json::json!({
        "wakeUrl": wake_url,
        "headBaseUrl": spec.head_base_url,
        "endpointId": hex32(&endpoint_id),
        "deviceId": hex32(&device_id),
        "topic": enrolled.topic,
        "headId": enrolled.head_id,
        "headUrl": enrolled.head_url,
        "ticket": ticket,
        "saved": saved,
    })
    .to_string())
}

/// Remove the configured board server: clears `TrustEntry::Server`, revokes the server device (rotating epoch),
/// and optionally calls `DELETE /admin/boards/{topic}` when `admin_token` is provided.
pub(crate) async fn active_remove_server(admin_token: Option<String>) -> Result<bool, JsValue> {
    let captured = GOSSIP.with(|c| {
        c.borrow().as_ref().map(|bs| {
            (
                Rc::downgrade(&bs.session),
                bs.board_secret,
                bs.topic,
                bs.text.clone(),
                bs.auth.clone(),
                bs._node.clone(),
                bs.server_hint.clone(),
                bs.last_server_sync_ms.clone(),
                bs.is_host,
            )
        })
    });
    let Some((session, board_secret, topic, text, auth, node, server_hint, last_server_sync_ms, is_host)) = captured else {
        return Ok(false);
    };
    let locked = auth.borrow().locked();
    if locked {
        let spec = { auth.borrow().trust().server().cloned() };
        let Some(spec) = spec else {
            *server_hint.borrow_mut() = None;
            last_server_sync_ms.set(None);
            return Ok(false);
        };
        if !auth.borrow().is_admin() {
            return Err(JsValue::from_str("only an admin can remove a server from a claimed board"));
        }
        let should_revoke = {
            let a = auth.borrow();
            a.trust().founder() != Some(spec.device_id) && a.trust().is_authorized(&spec.device_id)
        };
        if should_revoke {
            let _ = lane_trust(text.clone(), TrustAction::Revoke(spec.device_id)).await?;
            if !is_session_active(&session) {
                return Ok(false);
            }
        }
        let cleared = lane_trust(text, TrustAction::ClearServer).await?;
        if !is_session_active(&session) {
            return Ok(false);
        }
        *server_hint.borrow_mut() = None;
        last_server_sync_ms.set(None);
        if is_host {
            if let Some(secret) = board_secret {
                let ticket = crate::network::iroh_link::ticket_of(&secret, &node.addr(), &[]);
                dispatch_host_ticket(&ticket);
            }
        }
        notify_auth_change();
        if let Some(tok) = admin_token.filter(|s| !s.trim().is_empty()) {
            crate::wake::unenroll_board_admin(&spec.wake_url, &tok, &topic, crate::wake::allow_dev_urls())
                .await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
        }
        Ok(cleared)
    } else {
        let Some(hint) = server_hint.borrow_mut().take() else {
            return Ok(false);
        };
        last_server_sync_ms.set(None);
        if is_host {
            if let Some(secret) = board_secret {
                let ticket = crate::network::iroh_link::ticket_of(&secret, &node.addr(), &[]);
                dispatch_host_ticket(&ticket);
            }
        }
        notify_auth_change();
        if let Some(tok) = admin_token.filter(|s| !s.trim().is_empty()) {
            crate::wake::unenroll_board_admin(&hint.wake_url, &tok, &topic, crate::wake::allow_dev_urls())
                .await
                .map_err(|e| JsValue::from_str(&e.to_string()))?;
        }
        Ok(true)
    }
}

/// Check the active board server configuration and head-check status.
pub(crate) async fn active_server_status() -> Result<String, JsValue> {
    let captured = GOSSIP.with(|c| {
        c.borrow().as_ref().map(|bs| {
            (
                bs.board_secret,
                bs.server_hint.clone(),
                bs.auth.clone(),
                bs.syncer.clone(),
                bs.last_server_sync_ms.clone(),
            )
        })
    });
    let Some((board_secret, server_hint, auth, syncer, last_server_sync_ms)) = captured else {
        return Ok(serde_json::json!({
            "configured": false,
            "trusted": false,
            "wakeUrl": serde_json::Value::Null,
            "headBaseUrl": serde_json::Value::Null,
            "endpointId": serde_json::Value::Null,
            "deviceId": serde_json::Value::Null,
            "lastServerSyncMs": serde_json::Value::Null,
            "headCheck": "unavailable",
        })
        .to_string());
    };
    let allow_dev = crate::wake::allow_dev_urls();
    let active = {
        let a = auth.borrow();
        crate::wake::resolve_active_server(a.locked(), a.trust(), server_hint.borrow().as_ref(), allow_dev)
    };
    let Some(active) = active else {
        return Ok(serde_json::json!({
            "configured": false,
            "trusted": false,
            "wakeUrl": serde_json::Value::Null,
            "headBaseUrl": serde_json::Value::Null,
            "endpointId": serde_json::Value::Null,
            "deviceId": serde_json::Value::Null,
            "lastServerSyncMs": last_server_sync_ms.get(),
            "headCheck": "unavailable",
        })
        .to_string());
    };
    let head_str = if let Some(board_secret) = board_secret {
        let snapshot = {
            let a = auth.borrow();
            let sy = syncer.borrow();
            let state_input = sy.head_state_input();
            crate::wake::HeadCheckSnapshot::capture(
                board_secret,
                a.mode(),
                a.trust(),
                Some(a.epochs()),
                &state_input,
                a.is_pending_member(),
            )
        };
        let head = crate::wake::check_head_snapshot(&active, &snapshot, allow_dev).await;
        match head {
            crate::wake::HeadCheck::UpToDate { updated_ms } => {
                last_server_sync_ms.set(Some(updated_ms));
                "up_to_date"
            }
            crate::wake::HeadCheck::NeedsWake => "needs_wake",
            crate::wake::HeadCheck::PendingNoChange => "pending_no_change",
            crate::wake::HeadCheck::Unavailable => "unavailable",
        }
    } else {
        "unavailable"
    };
    Ok(serde_json::json!({
        "configured": true,
        "trusted": active.trusted,
        "wakeUrl": active.wake_url,
        "headBaseUrl": active.head_base_url,
        "endpointId": hex32(&active.endpoint_id),
        "deviceId": active.device_id.map(|d| hex32(&d)),
        "lastServerSyncMs": last_server_sync_ms.get(),
        "headCheck": head_str,
    })
    .to_string())
}


/// Authorized devices on the active board (JSON array).
pub(crate) fn active_members() -> String {
    GOSSIP.with(|c| c.borrow().as_ref().map(|bs| bs.members()).unwrap_or_else(|| "[]".into()))
}

/// Ask for write access on the active (locked) board.
pub(crate) fn active_request_access(name: &str) -> bool {
    let ok = GOSSIP.with(|c| c.borrow().as_ref().map(|bs| bs.request_access(name)).unwrap_or(false));
    if ok {
        notify_auth_change();
    }
    ok
}

/// May `device` (`None` = this device) answer invite requests on board `topic`
/// (`crate::security::invite`)? An Admin of a claimed board, or anyone on an open one. `false`
/// unless `topic` is the active board.
pub(crate) fn active_may_answer_invite(topic: [u8; 32], device: Option<[u8; 32]>) -> bool {
    GOSSIP.with(|c| {
        c.borrow().as_ref().filter(|bs| bs.topic == topic).is_some_and(|bs| {
            let a = bs.auth.borrow();
            let device = device.unwrap_or_else(|| a.my_id());
            !a.locked() || a.trust().role(&device) == Some(Role::Admin)
        })
    })
}

/// Does board `topic` (the active one) honor an invite made by `maker`, revoked by
/// `revoker` if any? An invite counts if its maker could write the board (anyone on an
/// open or Anyone-with-link Editor board, else a member); a revocation counts if it is
/// the maker's own or an Admin's (anyone's on an open board).
pub(crate) fn active_honors_invite(topic: [u8; 32], maker: [u8; 32], revoker: Option<[u8; 32]>) -> bool {
    GOSSIP.with(|c| {
        c.borrow().as_ref().filter(|bs| bs.topic == topic).is_some_and(|bs| {
            let a = bs.auth.borrow();
            let open = !a.locked();
            let made = open || a.mode() == AccessMode::LinkEditor || a.trust().is_authorized(&maker);
            let revoked_ok = revoker.is_none_or(|r| open || r == maker || a.trust().role(&r) == Some(Role::Admin));
            made && revoked_ok
        })
    })
}

/// May this device make an invite to board `topic` (the active one)? It must be able to
/// write the board, where the invite is recorded.
pub(crate) fn active_may_make_invite(topic: [u8; 32]) -> bool {
    GOSSIP.with(|c| c.borrow().as_ref().filter(|bs| bs.topic == topic).is_some_and(|bs| bs.auth.borrow().can_write()))
}

/// Whether board `topic` (the active one) is claimed.
pub(crate) fn active_locked(topic: [u8; 32]) -> bool {
    GOSSIP.with(|c| c.borrow().as_ref().filter(|bs| bs.topic == topic).is_some_and(|bs| bs.auth.borrow().locked()))
}

/// Approve an invite request on the active claimed board `topic`: grant the requester
/// Member access and take in its signed join request, so the epoch book learns its
/// encryption key and wraps it in (what approving an Ask to edit does). `false` if
/// `topic` isn't the active board or we can't grant.
pub(crate) async fn active_approve_invite(topic: [u8; 32], req: JoinRequest) -> Result<bool, JsValue> {
    let captured = GOSSIP.with(|c| c.borrow().as_ref().filter(|bs| bs.topic == topic).map(|bs| bs.text.clone()));
    let Some(text) = captured else { return Ok(false) };
    let device = req.device_id;
    text.process(TrustAction::Grant(device), Some(MeshMsg::Request(req)), None, Publish::None)
        .await
        .map(|(ok, _)| ok)
        .map_err(|e| {
            web_sys::console::warn_1(&e);
            storage_error(SAVE_AUTH_ERROR)
        })
}

/// Pending access requests on the active board (JSON array).
pub(crate) fn active_pending_requests() -> String {
    GOSSIP.with(|c| c.borrow().as_ref().map(|bs| bs.pending_requests()).unwrap_or_else(|| "[]".into()))
}

/// "Claim with passkey" on the active board: claims it if unclaimed, then
/// registers `cred`. `false` when not connected.
pub(crate) async fn active_claim_with_passkey(session: Weak<()>, cred: PasskeyCredential) -> Result<bool, JsValue> {
    active_trust(session, TrustAction::ClaimPasskey(cred)).await
}

/// What a passkey-link ceremony needs on the active board for relying party
/// `rp_id`. `None` when not connected.
pub(crate) fn active_passkey_link_ask(rp_id: &str) -> Option<([u8; 32], [u8; 16], Vec<PasskeyCredential>)> {
    GOSSIP.with(|c| c.borrow().as_ref().and_then(|bs| bs.auth.borrow().passkey_link_ask(rp_id)))
}

/// Join the active board with a passkey assertion. `false` when not connected.
pub(crate) async fn active_link_by_passkey(session: Weak<()>, cred_id: Vec<u8>, nonce: [u8; 16], assertion: PasskeyAssertion) -> Result<bool, JsValue> {
    active_trust(session, TrustAction::LinkPasskey { cred_id, nonce, assertion }).await
}

/// Auth state of the active board (JSON), or a safe default when not connected.
pub(crate) fn active_auth_state() -> String {
    GOSSIP.with(|c| {
        c.borrow().as_ref().map(|bs| bs.auth_state()).unwrap_or_else(|| {
            r#"{"locked":false,"device":"","authorized":false,"isAuthor":false,"author":"","requested":false,"canRead":true,"canWrite":true,"access":"editor","epoch":0,"isAdmin":false,"passkeys":0,"passkeyHere":false,"canClaim":false,"creator":"","delegated":false}"#.into()
        })
    })
}

/// Accept a creator-signed claim-delegation token (`d1.<base64url>`) for the active board.
#[wasm_bindgen::prelude::wasm_bindgen(js_name = acceptClaimDelegation)]
pub fn accept_claim_delegation(token: String) -> Result<bool, JsValue> {
    let Some(d) = ClaimDelegation::decode_token(&token) else {
        return Ok(false);
    };
    let accepted = GOSSIP.with(|c| {
        let guard = c.borrow();
        let bs = guard.as_ref()?;
        let mut a = bs.auth.borrow_mut();
        let creator = a.binding().creator?;
        if !a.locked() && d.delegate == a.my_id() && d.verify(&a.topic(), &creator) {
            let changed = a.delegation().is_none();
            let topic = a.topic();
            persist_delegation(&topic, &d);
            a.set_delegation(Some(d));
            Some((topic, changed))
        } else {
            None
        }
    });
    if let Some((topic, changed)) = accepted {
        if changed {
            dispatch_auth_change(&topic);
        }
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Debug: this peer's direct neighbors in the mesh (hex ids), as a JSON array.
#[wasm_bindgen::prelude::wasm_bindgen(js_name = connectedPeers)]
pub fn connected_peers() -> String {
    GOSSIP.with(|c| {
        let peers = c.borrow().as_ref().map(|bs| bs.peers()).unwrap_or_default();
        serde_json::to_string(&peers).unwrap_or_else(|_| "[]".into())
    })
}

/// Live connection status for the active mesh, as JSON `{"state":…,"peers":n}`; state is
/// `idle` (no session) | `waiting` (never had a peer) | `connected` | `reconnecting` |
/// `offline`. Also fired as `riftpipe:mesh-status` on `window` whenever it changes.
#[wasm_bindgen::prelude::wasm_bindgen(js_name = meshStatus)]
pub fn mesh_status() -> String {
    GOSSIP.with(|c| c.borrow().as_ref().map(|bs| bs.status()).unwrap_or_else(|| IDLE_STATUS.into()))
}

/// The active topic once we have caught up to the advertised state of the ticket's host or of
/// another peer holding the board's full auth log (`CatchUpSource`), or `undefined`.
/// Also announced once per session as `riftpipe:mesh-caught-up` with the topic as its detail.
#[wasm_bindgen::prelude::wasm_bindgen(js_name = meshCaughtUpTopic)]
pub fn mesh_caught_up_topic() -> Option<String> {
    GOSSIP.with(|c| {
        let sync = c.borrow();
        let sync = sync.as_ref()?;
        sync.text.caught_up().then(|| hex32(&sync.topic))
    })
}

/// The active topic when local text recovery is holding catch-up.
#[wasm_bindgen::prelude::wasm_bindgen(js_name = meshCatchUpHeldTopic)]
pub fn mesh_catch_up_held_topic() -> Option<String> {
    GOSSIP.with(|c| {
        let sync = c.borrow();
        let sync = sync.as_ref()?;
        sync.text.catch_up_held().then(|| hex32(&sync.topic))
    })
}

/// Anti-entropy + outbound-queue counters for the active mesh, as JSON
/// `{"aeSent","aeSkipped","aeResets","losses","lagged","evictions","shed","coalesced","queued"}`
/// (diagnostics); `{}` with no active session.
#[wasm_bindgen::prelude::wasm_bindgen(js_name = meshStats)]
pub fn mesh_stats() -> String {
    GOSSIP.with(|c| c.borrow().as_ref().map(|bs| bs.stats_json()).unwrap_or_else(|| "{}".into()))
}

/// Protocol-version status for the active mesh, as JSON:
/// `{"ours":N,"peers":{"<hexid>":M,...},"mismatched":["<hexid>",...]}`.
/// (Apps can also just listen for the `riftpipe:protocol-mismatch`
/// CustomEvent on `window` instead of polling this.)
#[wasm_bindgen::prelude::wasm_bindgen(js_name = protocolStatus)]
pub fn protocol_status() -> String {
    GOSSIP.with(|c| {
        c.borrow()
            .as_ref()
            .map(|bs| bs.protocol_status())
            .unwrap_or_else(|| {
                format!(
                    r#"{{"ours":{},"peers":{{}},"mismatched":[]}}"#,
                    riftpipe_core::sync::PROTOCOL_VERSION,
                )
            })
    })
}

/// Debug: the gossiped routing map `id -> [neighbors]` across the mesh, as JSON.
#[wasm_bindgen::prelude::wasm_bindgen(js_name = routingMap)]
pub fn routing_map() -> String {
    GOSSIP.with(|c| {
        let map = c.borrow().as_ref().map(|bs| bs.routing_map()).unwrap_or_default();
        serde_json::to_string(&map).unwrap_or_else(|_| "{}".into())
    })
}

/// Trigger a manual resync on the active gossip mesh (`Hello` + `ResyncRequest` + paced full resend).
#[wasm_bindgen::prelude::wasm_bindgen(js_name = meshResync)]
pub fn mesh_resync() -> bool {
    GOSSIP.with(|c| {
        if let Some(bs) = c.borrow().as_ref() {
            bs.resync();
            true
        } else {
            false
        }
    })
}

