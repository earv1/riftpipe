//! Expiring invite links for the browser (`riftpipe_core::security::invite`,
//! `docs/planned/invite-links.md`).
//!
//! Thin OPFS + gossip + timer + DOM-event shell around [`InviteHostMachine`] and
//! [`InviteJoinMachine`]. All cadence, pruning, channel-diffing, inbox, and
//! retry/expiry policy lives in `riftpipe_core::security::invite`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use futures_util::{FutureExt, StreamExt};
use iroh_gossip::{Event, GossipSender};
use riftpipe_core::security::crypto::{BoardSecret, MeshCipher};
use riftpipe_core::security::invite::{
    board_id_of, check_existing_record, decode_honored_record, is_prunable_record, is_record_filename, record_path,
    seal_board_link, ActivateCheck, BoardId, InviteHostEffect, InviteHostMachine, InviteId, InviteJoinEffect,
    InviteJoinMachine, InviteLink, InviteMsg, InviteOutcome, InviteRecord, Verdict, INVITES_DIR, INVITE_TTL_MS,
    PRUNE_MAX, TICK_MS,
};
use wasm_bindgen::prelude::*;

thread_local! {
    static OWNER: RefCell<Option<Owner>> = const { RefCell::new(None) };
    static ASKER: RefCell<Option<Asker>> = const { RefCell::new(None) };
}

fn now_ms() -> u64 {
    js_sys::Date::now() as u64
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn parse_hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let s = s.trim();
    if s.len() != N * 2 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; N];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn notify() {
    if let Some(w) = web_sys::window() {
        if let Ok(ev) = web_sys::Event::new("riftpipe:invite") {
            let _ = w.dispatch_event(&ev);
        }
    }
}

/// Seal and broadcast `msg` on an invite channel (in the background: callers hold borrows).
fn send(sender: &GossipSender, cipher: &MeshCipher, msg: &InviteMsg) {
    let bytes = cipher.seal(&msg.encode());
    let sender = sender.clone();
    wasm_bindgen_futures::spawn_local(async move {
        if let Err(e) = sender.broadcast(bytes.into()).await {
            web_sys::console::warn_1(&format!("[invite] send failed: {e}").into());
        }
    });
}

/// The board whose link a sealed approval carries: its topic. Accepts a bare ticket or a
/// URL ending in `#<ticket>`.
fn topic_of_link(link: &str) -> Option<[u8; 32]> {
    let ticket = link.rsplit_once('#').map_or(link, |(_, t)| t);
    let decoded = crate::network::iroh_link::parse_ticket(ticket).ok()?;
    Some(decoded.board.topic())
}

/// One joined invite channel on the owner side.
struct Channel {
    sender: GossipSender,
    cipher: Rc<MeshCipher>,
    _rendezvous: Option<crate::network::rendezvous::Rendezvous>,
    _stop: futures_channel::oneshot::Sender<()>,
}

/// The owner side for the open board.
struct Owner {
    topic: [u8; 32],
    board: BoardSecret,
    exts: Vec<(u8, Vec<u8>)>,
    node: crate::network::gossip::Node,
    machine: Rc<RefCell<InviteHostMachine>>,
    channels: Rc<RefCell<HashMap<InviteId, Channel>>>,
    /// Re-read the records now (an invite was just made or revoked here).
    wake: futures_channel::mpsc::UnboundedSender<()>,
    _stop: futures_channel::oneshot::Sender<()>,
}

/// Read the board's invite records that `topic` (the active board) honors.
async fn read_records(topic: [u8; 32], board: &BoardId) -> Vec<InviteRecord> {
    let mut out = Vec::new();
    if crate::storage::opfs::active_board() != topic {
        return out;
    }
    for name in crate::storage::opfs::list_path(INVITES_DIR).await {
        if !is_record_filename(&name) {
            continue;
        }
        let Ok(Some(text)) = crate::storage::file::read_file(format!("{INVITES_DIR}/{name}")).await else { continue };
        if let Some(rec) = decode_honored_record(&name, &text, board, |maker, revoker| {
            crate::network::gossip::active_honors_invite(topic, maker, revoker)
        }) {
            out.push(rec);
        }
    }
    out
}

/// Delete up to [`PRUNE_MAX`] prunable invite records from OPFS when this device may answer
/// invites and write the board. Returns how many were deleted.
async fn prune_records_opfs(topic: [u8; 32], board: &BoardId) -> usize {
    if !crate::network::gossip::active_may_answer_invite(topic, None) || !crate::network::gossip::active_may_make_invite(topic) {
        return 0;
    }
    let now = now_ms();
    let mut pruned = 0;
    for name in crate::storage::opfs::list_path(INVITES_DIR).await {
        if pruned >= PRUNE_MAX || crate::storage::opfs::active_board() != topic {
            break;
        }
        if !is_record_filename(&name) {
            continue;
        }
        let path = format!("{INVITES_DIR}/{name}");
        let Ok(Some(text)) = crate::storage::file::read_file(path.clone()).await else { continue };
        if is_prunable_record(&text, board, now)
            && crate::storage::opfs::active_board() == topic
            && matches!(crate::storage::file::delete_file(path).await, Ok(true))
        {
            pruned += 1;
        }
    }
    pruned
}

fn apply_sync_host_effects(channels: &Rc<RefCell<HashMap<InviteId, Channel>>>, effects: Vec<InviteHostEffect>) {
    let mut should_notify = false;
    for fx in effects {
        match fx {
            InviteHostEffect::Send { invite, msg } => {
                if let Some(ch) = channels.borrow().get(&invite) {
                    send(&ch.sender, &ch.cipher, &msg);
                }
            }
            InviteHostEffect::NotifyUi => should_notify = true,
            InviteHostEffect::ReadRecords
            | InviteHostEffect::PruneRecords
            | InviteHostEffect::JoinChannel(_)
            | InviteHostEffect::LeaveChannel(_)
            | InviteHostEffect::AutoApprove { .. } => {}
        }
    }
    if should_notify {
        notify();
    }
}

/// Execute async + sync host effects produced by [`InviteHostMachine`]. Returns `false` if the
/// active board switched away while awaiting I/O and the listen loop should exit.
#[allow(clippy::too_many_arguments)]
async fn apply_host_effects(
    node: &crate::network::gossip::Node,
    topic: [u8; 32],
    board_id: &BoardId,
    machine: &Rc<RefCell<InviteHostMachine>>,
    channels: &Rc<RefCell<HashMap<InviteId, Channel>>>,
    effects: Vec<InviteHostEffect>,
    tick_now: u64,
    read_ms: Option<u64>,
) -> bool {
    let mut to_join = Vec::new();
    let mut should_prune = false;
    let mut should_notify = false;
    let mut should_read = false;

    for fx in effects {
        match fx {
            InviteHostEffect::ReadRecords => should_read = true,
            InviteHostEffect::LeaveChannel(id) => {
                channels.borrow_mut().remove(&id);
            }
            InviteHostEffect::JoinChannel(link) => to_join.push(link),
            InviteHostEffect::PruneRecords => should_prune = true,
            InviteHostEffect::Send { invite, msg } => {
                if let Some(ch) = channels.borrow().get(&invite) {
                    send(&ch.sender, &ch.cipher, &msg);
                }
            }
            InviteHostEffect::NotifyUi => should_notify = true,
            InviteHostEffect::AutoApprove { .. } => {}
        }
    }

    if !to_join.is_empty() {
        let joined_at = now_ms();
        let mut joined = 0usize;
        for link in to_join {
            let id = link.id();
            if channels.borrow().contains_key(&id) {
                continue;
            }
            let secret = link.channel_secret();
            let mesh = match node.join_channel(secret, true).await {
                Ok(m) => m,
                Err(e) => {
                    web_sys::console::warn_1(&format!("[invite] couldn't listen on an invite: {e}").into());
                    continue;
                }
            };
            if crate::storage::opfs::active_board() != topic {
                return false;
            }
            joined += 1;
            let cipher = Rc::new(MeshCipher::from_secret(&secret));
            let (stop_tx, stop_rx) = futures_channel::oneshot::channel::<()>();
            spawn_channel(topic, id, mesh.receiver, cipher.clone(), machine.clone(), channels.clone(), stop_rx);
            channels
                .borrow_mut()
                .insert(id, Channel { sender: mesh.sender, cipher, _rendezvous: mesh.rendezvous, _stop: stop_tx });
            machine.borrow_mut().on_channel_joined(id);
        }
        if joined > 0 {
            let read_ms = read_ms.unwrap_or(0);
            web_sys::console::info_1(
                &format!(
                    "[invite] joined {joined} invite channel(s) ({}): records read in {read_ms} ms, joined in {} ms",
                    crate::network::rendezvous::page_time(),
                    now_ms().saturating_sub(joined_at),
                )
                .into(),
            );
        }
    }

    if should_prune {
        let pruned = prune_records_opfs(topic, board_id).await;
        if pruned > 0 {
            web_sys::console::info_1(&format!("[invite] pruned {pruned} expired invite record(s)").into());
        }
    }

    if should_notify {
        notify();
    }

    if should_read {
        let fresh = read_records(topic, board_id).await;
        if crate::storage::opfs::active_board() != topic {
            return false;
        }
        let elapsed = now_ms().saturating_sub(tick_now);
        let next_fx = machine.borrow_mut().on_records_loaded(fresh, tick_now);
        return Box::pin(apply_host_effects(node, topic, board_id, machine, channels, next_fx, tick_now, Some(elapsed))).await;
    }

    true
}

/// Start listening on the open board's invites (`board`, carried `exts`, gossip `topic`),
/// replacing any listener for another board.
pub(crate) async fn listen(node: crate::network::gossip::Node, board: BoardSecret, exts: Vec<(u8, Vec<u8>)>, topic: [u8; 32]) {
    stop_listening();
    let board_id = board_id_of(&topic);
    web_sys::console::info_1(&format!("[invite] listening on the board's invites ({})", crate::network::rendezvous::page_time()).into());
    let machine = Rc::new(RefCell::new(InviteHostMachine::new(board_id)));
    let channels = Rc::new(RefCell::new(HashMap::new()));
    let (wake, mut wake_rx) = futures_channel::mpsc::unbounded::<()>();
    let (stop_tx, stop_rx) = futures_channel::oneshot::channel::<()>();
    {
        let (node, machine, channels) = (node.clone(), machine.clone(), channels.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let mut stop = stop_rx.fuse();
            let mut ticks = gloo_timers::future::IntervalStream::new(TICK_MS as u32).fuse();
            loop {
                let woken = futures_util::select! {
                    _ = stop => break,
                    _ = wake_rx.next() => true,
                    _ = ticks.next() => false,
                };
                let now = now_ms();
                let effects = if woken {
                    machine.borrow_mut().on_wake(now)
                } else {
                    machine.borrow_mut().on_tick(now)
                };
                if !apply_host_effects(&node, topic, &board_id, &machine, &channels, effects, now, None).await {
                    break;
                }
            }
        });
    }
    OWNER.with(|o| {
        *o.borrow_mut() = Some(Owner { topic, board, exts, node, machine, channels, wake, _stop: stop_tx })
    });
    notify();
}

/// The owner side's receive loop on invite `id`'s channel.
fn spawn_channel(
    topic: [u8; 32],
    id: InviteId,
    mut receiver: iroh_gossip::GossipReceiver,
    cipher: Rc<MeshCipher>,
    machine: Rc<RefCell<InviteHostMachine>>,
    channels: Rc<RefCell<HashMap<InviteId, Channel>>>,
    stop_rx: futures_channel::oneshot::Receiver<()>,
) {
    wasm_bindgen_futures::spawn_local(async move {
        let mut stop = stop_rx.fuse();
        loop {
            let ev = futures_util::select! {
                _ = stop => break,
                ev = receiver.next().fuse() => ev,
            };
            let Some(Ok(Event::Received(m))) = ev else {
                if ev.is_none() {
                    channels.borrow_mut().remove(&id);
                    machine.borrow_mut().on_channel_closed(&id);
                    break;
                }
                continue;
            };
            let Some(msg) = cipher.open(&m.content).and_then(|p| InviteMsg::decode(&p)) else { continue };
            let may_answer = crate::network::gossip::active_may_answer_invite(topic, None);
            let effects = machine.borrow_mut().on_message(
                id,
                msg,
                may_answer,
                |by| crate::network::gossip::active_may_answer_invite(topic, Some(by)),
                crate::sync::tree_sync::load_or_create_device,
                now_ms(),
            );
            apply_sync_host_effects(&channels, effects);
        }
    });
}

/// Stop listening (the board session ended).
pub(crate) fn stop_listening() {
    if OWNER.with(|o| o.borrow_mut().take()).is_some() {
        notify();
    }
}

/// The owner side's state for the active board: (topic, board id, machine, wake).
type OwnerHandle = ([u8; 32], BoardId, Rc<RefCell<InviteHostMachine>>, futures_channel::mpsc::UnboundedSender<()>);

fn owner_handle() -> Option<OwnerHandle> {
    OWNER.with(|o| {
        o.borrow()
            .as_ref()
            .filter(|o| o.topic == crate::storage::opfs::active_board())
            .map(|o| (o.topic, o.machine.borrow().board(), o.machine.clone(), o.wake.clone()))
    })
}

/// Write invite record `rec` to the board and take it in at once.
async fn save_record(
    topic: [u8; 32],
    rec: InviteRecord,
    machine: &Rc<RefCell<InviteHostMachine>>,
    wake: &futures_channel::mpsc::UnboundedSender<()>,
) -> Result<(), JsValue> {
    if crate::storage::opfs::active_board() != topic {
        return Err(JsValue::from_str("the board changed while this invite was being recorded"));
    }
    crate::storage::file::write_file(record_path(&rec.link.id()), rec.encode()).await?;
    if crate::storage::opfs::active_board() == topic {
        machine.borrow_mut().insert_record(rec);
        let _ = wake.unbounded_send(());
    }
    Ok(())
}

/// The public id of the board with gossip topic `topic_hex` (64 hex), as 32 hex: what an
/// invite link names its board by (`null` for a malformed topic).
#[wasm_bindgen(js_name = boardIdOf)]
pub fn board_id_of_topic(topic_hex: String) -> Option<String> {
    parse_hex::<32>(&topic_hex).map(|t| hex(&board_id_of(&t)))
}

/// What invite link `link` (a URL ending in `#inv1.…`, or the fragment alone) names, as
/// JSON `{"id", "board", "expiresMs"}` (`id`: 32 hex); `null` if it isn't an invite link (an
/// old link carries the board's ticket instead).
#[wasm_bindgen(js_name = parseInviteLink)]
pub fn parse_invite_link(link: String) -> Option<String> {
    let l = InviteLink::parse(&link)?;
    Some(serde_json::json!({ "id": hex(&l.id()), "board": hex(&l.board), "expiresMs": l.expires_ms }).to_string())
}

/// A new invite to the open board, as the fragment an invite link carries (`inv1.…`), recorded nowhere: it works
/// only once [`activate_invite`] records it, so a link nobody copied never reaches the board. Throws when the
/// board isn't open or this device can't write it (where invites are recorded).
#[wasm_bindgen(js_name = draftInvite)]
pub fn draft_invite() -> Result<String, JsValue> {
    let (topic, board, _, _) = owner_handle().ok_or_else(|| JsValue::from_str("the board isn't open"))?;
    if !crate::network::gossip::active_may_make_invite(topic) {
        return Err(JsValue::from_str("this device can't invite people to the board"));
    }
    Ok(InviteLink::generate(board, now_ms(), INVITE_TTL_MS).encode())
}

/// Activate invite `fragment` (a [`draft_invite`] result, or a URL ending in it): record it on the board, signed by
/// this device and labelled with what it opens (`target`, app-defined, e.g. a card id; none = the board), a
/// `title` and this device's name `by_name`. Resolves to its id (32 hex) once the record is stored here, so the
/// link works before it's handed out. An invite already recorded resolves at once and records nothing. Rejects,
/// recording nothing, when it isn't an invite link, names another board, has expired or was revoked, this device
/// can't write the board, or the write fails.
#[wasm_bindgen(js_name = activateInvite)]
pub async fn activate_invite(fragment: String, target: Option<String>, title: Option<String>, by_name: Option<String>) -> Result<String, JsValue> {
    let (topic, board, machine, wake) = owner_handle().ok_or_else(|| JsValue::from_str("the board isn't open"))?;
    if !crate::network::gossip::active_may_make_invite(topic) {
        return Err(JsValue::from_str("this device can't invite people to the board"));
    }
    let link = InviteLink::parse(&fragment).ok_or_else(|| JsValue::from_str("not an invite link"))?;
    let now = now_ms();
    let id = link.id();
    match machine.borrow().check_activate(&link, now) {
        Ok(ActivateCheck::AlreadyLive) => return Ok(hex(&id)),
        Err(e) => return Err(JsValue::from_str(e.as_str())),
        Ok(ActivateCheck::NeedsWrite) => {}
    }
    // Recorded but not re-read yet (another tab, a moment ago): trust it only once it still verifies and is live.
    let existing = crate::storage::file::read_file(record_path(&id)).await;
    if crate::storage::opfs::active_board() != topic {
        return Err(JsValue::from_str("the board changed while this invite was being recorded"));
    }
    if let Ok(Some(text)) = existing {
        match check_existing_record(&text, &id, &board, |maker, revoker| crate::network::gossip::active_honors_invite(topic, maker, revoker), now) {
            Ok(ActivateCheck::AlreadyLive) => {
                let _ = wake.unbounded_send(());
                return Ok(hex(&id));
            }
            Err(e) => return Err(JsValue::from_str(e.as_str())),
            Ok(ActivateCheck::NeedsWrite) => {}
        }
    }
    let me = crate::sync::tree_sync::load_or_create_device();
    let rec = InviteRecord::create(&me, link, now).with_label(&me, target.as_deref(), title.as_deref().unwrap_or(""), by_name.as_deref().unwrap_or(""));
    save_record(topic, rec, &machine, &wake).await?;
    crate::storage::events::log("auth.invite.create", serde_json::json!({ "invite": hex(&id), "expiresMs": link.expires_ms }));
    notify();
    Ok(hex(&id))
}

/// A new invite to the open board, recorded at once, as its fragment (`inv1.…`): a card's Copy link, which
/// copies straight away. `ttl_ms` (tests) makes it last that long instead of 24 h; `target`, `title`, `by_name`
/// label it as [`activate_invite`] does. Rejects as [`activate_invite`] does.
#[wasm_bindgen(js_name = createInvite)]
pub async fn create_invite(ttl_ms: Option<f64>, target: Option<String>, title: Option<String>, by_name: Option<String>) -> Result<String, JsValue> {
    let (_, board, _, _) = owner_handle().ok_or_else(|| JsValue::from_str("the board isn't open"))?;
    let ttl = ttl_ms.map_or(INVITE_TTL_MS, |t| t.max(0.0) as u64);
    let link = InviteLink::generate(board, now_ms(), ttl);
    activate_invite(link.encode(), target, title, by_name).await?;
    Ok(link.encode())
}

/// The open board's live invites, newest first, as a JSON array of
/// `{"id", "by", "byName", "mine", "mayRevoke", "createdMs", "expiresMs", "target", "title"}`
/// (`target` null for the board; `title`/`byName` "" when unlabelled).
#[wasm_bindgen(js_name = boardInvites)]
pub fn board_invites() -> String {
    let Some((topic, _, machine, _)) = owner_handle() else { return "[]".into() };
    let me = crate::sync::tree_sync::load_or_create_device().id();
    let machine = machine.borrow();
    let items: Vec<serde_json::Value> = machine
        .live_invites(now_ms())
        .into_iter()
        .map(|r| {
            let label = r.valid_label();
            serde_json::json!({
                "id": hex(&r.link.id()),
                "by": hex(&r.by),
                "byName": label.map_or("", |l| l.by_name.as_str()),
                "mine": r.by == me,
                "mayRevoke": crate::network::gossip::active_honors_invite(topic, r.by, Some(me)),
                "createdMs": r.created_ms,
                "expiresMs": r.link.expires_ms,
                "target": label.and_then(|l| l.target.clone()),
                "title": label.map_or("", |l| l.title.as_str()),
            })
        })
        .collect();
    serde_json::to_string(&items).unwrap_or_else(|_| "[]".into())
}

/// Revoke the open board's invite `id_hex`: its links stop working, and requests on it
/// are answered "revoked". `false` if there is no such live invite, or this device may
/// not revoke it (only its maker or an Admin may, on a claimed board).
#[wasm_bindgen(js_name = revokeInvite)]
pub async fn revoke_invite(id_hex: String) -> Result<bool, JsValue> {
    let Some(id) = parse_hex::<16>(&id_hex) else { return Ok(false) };
    let Some((topic, _, machine, wake)) = owner_handle() else { return Ok(false) };
    let me = crate::sync::tree_sync::load_or_create_device();
    let now = now_ms();
    let rec = {
        let m = machine.borrow();
        let may_revoke = m
            .records()
            .get(&id)
            .is_some_and(|r| crate::network::gossip::active_honors_invite(topic, r.by, Some(me.id())));
        m.prepare_revoke(&me, &id, may_revoke, now)
    };
    let Some(rec) = rec else { return Ok(false) };
    save_record(topic, rec, &machine, &wake).await?;
    crate::storage::events::log("auth.invite.revoke", serde_json::json!({ "invite": id_hex }));
    notify();
    Ok(true)
}

/// Requests waiting on the open board's invites, as a JSON array of `{device, name,
/// safety}` — `safety` is the requester's safety code (`JoinRequest::safety_code`, the
/// code its page shows). `[]` on a device that may not answer them.
#[wasm_bindgen(js_name = inviteRequests)]
pub fn invite_requests() -> String {
    OWNER.with(|o| {
        let o = o.borrow();
        let Some(o) = o.as_ref().filter(|o| crate::network::gossip::active_may_answer_invite(o.topic, None)) else {
            return "[]".into();
        };
        let items: Vec<serde_json::Value> = o
            .machine
            .borrow()
            .pending_requests()
            .map(|p| {
                serde_json::json!({
                    "device": hex(&p.req.request.device_id),
                    "name": p.req.request.name,
                    "safety": p.req.request.safety_code(),
                })
            })
            .collect();
        serde_json::to_string(&items).unwrap_or_else(|_| "[]".into())
    })
}

/// Answer device `device_hex`'s request on the open board, signing as this device named
/// `my_name` (shown to the requester). Approve: on a claimed board grant it Member access
/// first, then send it the board's link sealed to its key. Deny: tell it so. `false` if
/// there's no such request, its invite has ended, or this device may not answer it.
#[wasm_bindgen(js_name = answerInviteRequest)]
pub async fn answer_invite_request(device_hex: String, approve: bool, my_name: String) -> Result<bool, JsValue> {
    let Some(device) = parse_hex::<32>(&device_hex) else { return Ok(false) };
    let found = OWNER.with(|o| {
        let o = o.borrow();
        let o = o.as_ref()?;
        let pending = o.machine.borrow().live_pending_for(&device, now_ms())?.clone();
        Some((pending, o.topic))
    });
    let Some((pending, topic)) = found else { return Ok(false) };
    if !crate::network::gossip::active_may_answer_invite(topic, None) {
        return Ok(false);
    }
    if approve && crate::network::gossip::active_locked(topic) && !crate::network::gossip::active_approve_invite(topic, pending.req.request.clone()).await? {
        return Ok(false);
    }
    let me = crate::sync::tree_sync::load_or_create_device();
    let answered = OWNER.with(|o| {
        let o = o.borrow();
        let o = o.as_ref().filter(|o| o.topic == topic)?;
        let link = crate::network::iroh_link::ticket_of(&o.board, &o.node.addr(), &o.exts);
        let effects = o.machine.borrow_mut().answer_request(
            &me,
            &my_name,
            &device,
            |p| if approve { Verdict::Approve(seal_board_link(&link, &p.invite, &p.req)) } else { Verdict::Deny },
            now_ms(),
        )?;
        Some((o.channels.clone(), effects))
    });
    if let Some((channels, effects)) = answered {
        apply_sync_host_effects(&channels, effects);
        crate::storage::events::log(
            if approve { "auth.invite.approve" } else { "auth.invite.deny" },
            serde_json::json!({ "target": device_hex }),
        );
        Ok(true)
    } else {
        notify();
        Ok(false)
    }
}

/// The requester side: one pending request.
struct Asker {
    machine: InviteJoinMachine,
    _rendezvous: Option<Rc<crate::network::rendezvous::Rendezvous>>,
    _stop: Option<futures_channel::oneshot::Sender<()>>,
}

/// Execute requester-side effects; returns `true` when [`InviteJoinEffect::Stop`] is emitted.
fn apply_join_effects(
    sender: &GossipSender,
    cipher: &MeshCipher,
    rendezvous: &Option<Rc<crate::network::rendezvous::Rendezvous>>,
    effects: Vec<InviteJoinEffect>,
) -> bool {
    let mut stop = false;
    for fx in effects {
        match fx {
            InviteJoinEffect::Send(msg) => send(sender, cipher, &msg),
            InviteJoinEffect::WantPeers => {
                if let Some(r) = rendezvous {
                    r.want_peers();
                }
            }
            InviteJoinEffect::NotifyUi => notify(),
            InviteJoinEffect::Stop => stop = true,
        }
    }
    stop
}

/// Ask to join through invite link `link` (a URL ending in `#inv1.…`), as `name`.
/// Replaces any pending request. Resolves to the safety code both screens show (`""` when
/// the invite has already expired: then `inviteState()` says so and nothing is sent).
#[wasm_bindgen(js_name = requestInvite)]
pub async fn request_invite(link: String, name: String) -> Result<String, JsValue> {
    let invite = InviteLink::parse(&link).ok_or_else(|| JsValue::from_str("not an invite link"))?;
    cancel_invite_request();
    if invite.expired(now_ms()) {
        ASKER.with(|a| {
            *a.borrow_mut() = Some(Asker {
                machine: InviteJoinMachine::expired(invite),
                _rendezvous: None,
                _stop: None,
            })
        });
        notify();
        return Ok(String::new());
    }
    let node = crate::sync::tree_sync::page_node(crate::sync::tree_sync::load_or_create_secret_key())
        .await
        .map_err(|e| JsValue::from_str(&e))?;
    let secret = invite.channel_secret();
    let mesh = node.join_channel(secret, false).await.map_err(|e| JsValue::from_str(&e))?;
    let cipher = Rc::new(MeshCipher::from_secret(&secret));
    let nonce: [u8; 16] = riftpipe_core::security::crypto::generate_secret()[..16].try_into().expect("16 bytes");
    let (machine, init_fx) = InviteJoinMachine::new(invite, crate::sync::tree_sync::load_or_create_device(), &name, nonce, now_ms());
    let safety = machine.safety_code();
    let rendezvous = mesh.rendezvous.map(Rc::new);
    let stopped = init_fx.contains(&InviteJoinEffect::Stop);
    let (stop_tx, stop_rx) = futures_channel::oneshot::channel::<()>();
    ASKER.with(|a| {
        *a.borrow_mut() = Some(Asker {
            machine,
            _rendezvous: rendezvous.clone(),
            _stop: (!stopped).then_some(stop_tx),
        })
    });
    let sender = mesh.sender.clone();
    apply_join_effects(&sender, &cipher, &rendezvous, init_fx);
    if !stopped {
        let mut receiver = mesh.receiver;
        wasm_bindgen_futures::spawn_local(async move {
            let mut stop = stop_rx.fuse();
            let mut ticks = gloo_timers::future::IntervalStream::new(TICK_MS as u32).fuse();
            loop {
                let ev = futures_util::select! {
                    _ = stop => break,
                    _ = ticks.next() => {
                        let fx = ASKER.with(|a| a.borrow_mut().as_mut().map(|a| a.machine.on_tick(now_ms())).unwrap_or_default());
                        if apply_join_effects(&sender, &cipher, &rendezvous, fx) {
                            break;
                        }
                        continue;
                    }
                    ev = receiver.next().fuse() => ev,
                };
                let ev = match ev {
                    Some(Ok(ev)) => ev,
                    Some(Err(_)) => continue,
                    None => break,
                };
                let fx = match ev {
                    Event::NeighborUp(_) | Event::NeighborDown(_) => {
                        let now_peers = receiver.neighbors().count();
                        ASKER.with(|a| a.borrow_mut().as_mut().map(|a| a.machine.on_peers_changed(now_peers, now_ms())).unwrap_or_default())
                    }
                    Event::Received(m) => {
                        let Some(msg) = cipher.open(&m.content).and_then(|p| InviteMsg::decode(&p)) else { continue };
                        ASKER.with(|a| a.borrow_mut().as_mut().map(|a| a.machine.on_message(msg, topic_of_link)).unwrap_or_default())
                    }
                    _ => Vec::new(),
                };
                if apply_join_effects(&sender, &cipher, &rendezvous, fx) {
                    break;
                }
            }
        });
    }
    Ok(safety)
}

/// The pending request, as JSON: `{"state":"idle"}`, or `{"state": "waiting" | "approved" |
/// "denied" | "revoked" | "expired", "board", "expiresMs", "safety", "peers"}` plus
/// `"link"` (the board's link) and `"by"` (the approving device's name) once approved,
/// `"by"` once denied.
#[wasm_bindgen(js_name = inviteState)]
pub fn invite_state() -> String {
    ASKER.with(|a| {
        let a = a.borrow();
        let Some(a) = a.as_ref() else { return r#"{"state":"idle"}"#.to_string() };
        let invite = a.machine.invite();
        let mut v = serde_json::json!({
            "state": "waiting",
            "board": hex(&invite.board),
            "expiresMs": invite.expires_ms,
            "safety": a.machine.safety_code(),
            "peers": a.machine.peers(),
        });
        match a.machine.outcome() {
            None => {}
            Some(InviteOutcome::Approved { link, by_name }) => {
                v["state"] = "approved".into();
                v["link"] = link.clone().into();
                v["by"] = by_name.clone().into();
            }
            Some(InviteOutcome::Denied { by_name }) => {
                v["state"] = "denied".into();
                v["by"] = by_name.clone().into();
            }
            Some(InviteOutcome::Revoked) => v["state"] = "revoked".into(),
            Some(InviteOutcome::Expired) => v["state"] = "expired".into(),
        }
        v.to_string()
    })
}

/// Stop asking (leave the invite's channel) and forget the pending request.
#[wasm_bindgen(js_name = cancelInviteRequest)]
pub fn cancel_invite_request() {
    if ASKER.with(|a| a.borrow_mut().take()).is_some() {
        notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasm_bindgen_test::*;

    /// save_record declines to write once the active board changed since the caller last checked, so a board
    /// switch mid-activation never writes another board's invite file.
    #[wasm_bindgen_test]
    async fn save_record_declines_once_the_board_changed() {
        let a: [u8; 32] = riftpipe_core::security::crypto::generate_secret();
        let b: [u8; 32] = riftpipe_core::security::crypto::generate_secret();
        let board_a = board_id_of(&a);
        crate::storage::opfs::set_active_board(a);
        let me = crate::sync::tree_sync::load_or_create_device();
        let link = InviteLink::generate(board_a, now_ms(), INVITE_TTL_MS);
        let id = link.id();
        let rec = InviteRecord::create(&me, link, now_ms());
        crate::storage::opfs::set_active_board(b); // switched away before save_record runs
        let machine = Rc::new(RefCell::new(InviteHostMachine::new(board_a)));
        let (wake, _rx) = futures_channel::mpsc::unbounded();
        assert!(save_record(a, rec, &machine, &wake).await.is_err(), "should reject a board that's no longer active");
        crate::storage::opfs::set_active_board(a);
        assert!(crate::storage::file::read_file(record_path(&id)).await.unwrap().is_none(), "no record written for the old board");
    }
}
