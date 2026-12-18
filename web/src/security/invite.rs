//! Expiring invite links for the browser (`riftpipe_core::security::invite`,
//! `docs/planned/invite-links.md`).
//!
//! **Owner side.** While a board is open ([`listen`], started by `irohConnect`, stopped
//! with the session), the page reads the board's invite records (`invites/*.rec`) and
//! sits on the channel of each one that hasn't expired, listing itself in the channel's
//! record. `draftInvite()` makes a fresh, unrecorded invite (the Share dialog shows it), `activateInvite()`
//! records it when it's copied, `createInvite()` does both at once (a card's Copy link), `boardInvites()` lists
//! the live ones and `revokeInvite()` ends one. Requests land in an [`InviteInbox`]; `inviteRequests()` lists
//! them (only on a device that may answer: an Admin of a claimed board, anyone on an open
//! one) and `answerInviteRequest()` approves (grant + board link sealed to the requester)
//! or denies. A request on a revoked or expired invite is answered so at once. It also deletes invite records a
//! day past their expiry (hourly, on a device that may answer invites).
//!
//! **Requester side.** `requestInvite(link, name)` joins the invite's channel, sends the
//! request and keeps re-sending it while the page is open; `inviteState()` reports
//! waiting / approved (with the board's link) / denied / revoked / expired.
//!
//! Both sides fire a `riftpipe:invite` window event when their state changes.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use futures_util::{FutureExt, StreamExt};
use iroh_gossip::{Event, GossipSender};
use riftpipe_core::security::crypto::{BoardSecret, MeshCipher};
use riftpipe_core::security::invite::{
    board_id_of, record_path, seal_board_link, BoardId, InviteAnswer, InviteAsk, InviteId, InviteInbox,
    InviteLink, InviteMsg, InviteOutcome, InviteRecord, InviteStatus, Offered, Verdict, INVITES_DIR, INVITE_TTL_MS,
};
use wasm_bindgen::prelude::*;

/// How often the requester side checks whether a re-send is due, and the owner side
/// drops expired requests.
const TICK_MS: u32 = 1_000;
/// How often the owner side re-reads the board's invite records (a peer may have made or
/// revoked one).
const RECORDS_EVERY_MS: u64 = 5_000;
/// How often an owner device deletes the board's long-expired invite records ([`InviteRecord::prunable`]).
const PRUNE_EVERY_MS: u64 = 60 * 60 * 1000;
/// Most records one prune pass deletes.
const PRUNE_MAX: usize = 100;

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
    board_id: BoardId,
    board: BoardSecret,
    exts: Vec<(u8, Vec<u8>)>,
    node: crate::network::gossip::Node,
    inbox: Rc<RefCell<InviteInbox>>,
    /// The board's honored invite records, by id (re-read every [`RECORDS_EVERY_MS`]).
    records: Rc<RefCell<HashMap<InviteId, InviteRecord>>>,
    channels: Rc<RefCell<HashMap<InviteId, Channel>>>,
    /// Re-read the records now (an invite was just made or revoked here).
    wake: futures_channel::mpsc::UnboundedSender<()>,
    _stop: futures_channel::oneshot::Sender<()>,
}

/// The board's invite records that `topic` (the active board) honors, by id: they verify
/// for the board, and their maker (and revoker) may make (and revoke) invites there.
async fn read_records(topic: [u8; 32], board: &BoardId) -> HashMap<InviteId, InviteRecord> {
    let mut out = HashMap::new();
    if crate::storage::opfs::active_board() != topic {
        return out;
    }
    for name in crate::storage::opfs::list_path(INVITES_DIR).await {
        if !name.ends_with(".rec") {
            continue;
        }
        let Ok(Some(text)) = crate::storage::file::read_file(format!("{INVITES_DIR}/{name}")).await else { continue };
        let Some(rec) = InviteRecord::decode(&text) else { continue };
        let revoker = rec.revoked.as_ref().map(|r| r.by);
        if rec.verify(board) && crate::network::gossip::active_honors_invite(topic, rec.by, revoker) && record_path(&rec.link.id()) == format!("{INVITES_DIR}/{name}") {
            out.insert(rec.link.id(), rec);
        }
    }
    out
}

/// Delete the board's invite records that are [`prunable`](InviteRecord::prunable) (any decodable one for this
/// board, honored or not), at most [`PRUNE_MAX`]. Only on a device that may answer invites and write the board.
/// Returns how many went.
async fn prune_records(topic: [u8; 32], board: &BoardId) -> usize {
    if !crate::network::gossip::active_may_answer_invite(topic, None) || !crate::network::gossip::active_may_make_invite(topic) {
        return 0;
    }
    let now = now_ms();
    let mut pruned = 0;
    for name in crate::storage::opfs::list_path(INVITES_DIR).await {
        if pruned >= PRUNE_MAX || crate::storage::opfs::active_board() != topic {
            break;
        }
        if !name.ends_with(".rec") {
            continue;
        }
        let path = format!("{INVITES_DIR}/{name}");
        let Ok(Some(text)) = crate::storage::file::read_file(path.clone()).await else { continue };
        let Some(rec) = InviteRecord::decode(&text) else { continue };
        if rec.link.board == *board && rec.prunable(now) && crate::storage::opfs::active_board() == topic && matches!(crate::storage::file::delete_file(path).await, Ok(true)) {
            pruned += 1;
        }
    }
    pruned
}

/// Start listening on the open board's invites (`board`, carried `exts`, gossip `topic`),
/// replacing any listener for another board.
pub(crate) async fn listen(node: crate::network::gossip::Node, board: BoardSecret, exts: Vec<(u8, Vec<u8>)>, topic: [u8; 32]) {
    stop_listening();
    let board_id = board_id_of(&topic);
    web_sys::console::info_1(&format!("[invite] listening on the board's invites ({})", crate::network::rendezvous::page_time()).into());
    let inbox = Rc::new(RefCell::new(InviteInbox::default()));
    let records = Rc::new(RefCell::new(HashMap::new()));
    let channels = Rc::new(RefCell::new(HashMap::new()));
    let (wake, mut wake_rx) = futures_channel::mpsc::unbounded::<()>();
    let (stop_tx, stop_rx) = futures_channel::oneshot::channel::<()>();
    {
        let (node, inbox, records, channels) = (node.clone(), inbox.clone(), records.clone(), channels.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let mut stop = stop_rx.fuse();
            let mut ticks = gloo_timers::future::IntervalStream::new(TICK_MS).fuse();
            let mut last_read: Option<u64> = None;
            let mut last_prune: Option<u64> = None;
            loop {
                let reread = futures_util::select! {
                    _ = stop => break,
                    _ = wake_rx.next() => true,
                    _ = ticks.next() => last_read.is_none_or(|t| now_ms().saturating_sub(t) >= RECORDS_EVERY_MS),
                };
                let now = now_ms();
                if reread {
                    last_read = Some(now);
                    let fresh = read_records(topic, &board_id).await;
                    if crate::storage::opfs::active_board() != topic {
                        break;
                    }
                    let read_ms = now_ms().saturating_sub(now);
                    *records.borrow_mut() = fresh;
                    let joined_at = now_ms();
                    let joined = sync_channels(&node, topic, &records, &channels, &inbox).await;
                    if joined > 0 {
                        web_sys::console::info_1(
                            &format!(
                                "[invite] joined {joined} invite channel(s) ({}): records read in {read_ms} ms, joined in {} ms",
                                crate::network::rendezvous::page_time(),
                                now_ms().saturating_sub(joined_at),
                            )
                            .into(),
                        );
                    }
                    if last_prune.is_none_or(|t| now.saturating_sub(t) >= PRUNE_EVERY_MS) {
                        last_prune = Some(now);
                        let pruned = prune_records(topic, &board_id).await;
                        if pruned > 0 {
                            web_sys::console::info_1(&format!("[invite] pruned {pruned} expired invite record(s)").into());
                        }
                    }
                }
                let ended = {
                    let records = records.borrow();
                    let live = |id: &InviteId| records.get(id).is_some_and(|r| r.status(now) == InviteStatus::Live);
                    let mut inbox = inbox.borrow_mut();
                    inbox.drop_invites(|id| !live(id)) | inbox.prune(now)
                };
                if ended || reread {
                    notify();
                }
            }
        });
    }
    OWNER.with(|o| {
        *o.borrow_mut() = Some(Owner { topic, board_id, board, exts, node, inbox, records, channels, wake, _stop: stop_tx })
    });
    notify();
}

/// Join the channel of every recorded invite that hasn't expired (a revoked one too, to
/// answer "revoked"), and leave the others. Returns how many channels it joined.
async fn sync_channels(
    node: &crate::network::gossip::Node,
    topic: [u8; 32],
    records: &Rc<RefCell<HashMap<InviteId, InviteRecord>>>,
    channels: &Rc<RefCell<HashMap<InviteId, Channel>>>,
    inbox: &Rc<RefCell<InviteInbox>>,
) -> usize {
    let mut joined = 0;
    let now = now_ms();
    let wanted: Vec<InviteLink> = records.borrow().values().filter(|r| !r.link.expired(now)).map(|r| r.link).collect();
    channels.borrow_mut().retain(|id, _| wanted.iter().any(|l| l.id() == *id));
    for link in wanted {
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
            return joined;
        }
        joined += 1;
        let cipher = Rc::new(MeshCipher::from_secret(&secret));
        let (stop_tx, stop_rx) = futures_channel::oneshot::channel::<()>();
        spawn_channel(topic, id, mesh.receiver, mesh.sender.clone(), cipher.clone(), records.clone(), inbox.clone(), stop_rx);
        channels.borrow_mut().insert(id, Channel { sender: mesh.sender, cipher, _rendezvous: mesh.rendezvous, _stop: stop_tx });
    }
    joined
}

/// The owner side's receive loop on invite `id`'s channel.
#[allow(clippy::too_many_arguments)]
fn spawn_channel(
    topic: [u8; 32],
    id: InviteId,
    mut receiver: iroh_gossip::GossipReceiver,
    sender: GossipSender,
    cipher: Rc<MeshCipher>,
    records: Rc<RefCell<HashMap<InviteId, InviteRecord>>>,
    inbox: Rc<RefCell<InviteInbox>>,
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
                    break;
                }
                continue;
            };
            let Some(msg) = cipher.open(&m.content).and_then(|p| InviteMsg::decode(&p)) else { continue };
            match msg {
                InviteMsg::Ask(req) => {
                    if !crate::network::gossip::active_may_answer_invite(topic, None) {
                        continue;
                    }
                    let now = now_ms();
                    let status = records.borrow().get(&id).map(|r| r.status(now));
                    let ended = match status {
                        None => continue,
                        Some(InviteStatus::Live) => None,
                        Some(InviteStatus::Revoked) => Some(Verdict::Revoked),
                        Some(InviteStatus::Expired) => Some(Verdict::Expired),
                    };
                    if let Some(verdict) = ended {
                        if req.verify(&id) {
                            let me = crate::sync::tree_sync::load_or_create_device();
                            let answer = InviteAnswer::create(&me, "", &id, req.request.device_id, req.nonce, verdict);
                            send(&sender, &cipher, &InviteMsg::Answer(answer));
                        }
                        continue;
                    }
                    let offered = inbox.borrow_mut().offer(req, &id, now);
                    match offered {
                        Offered::Shown => notify(),
                        Offered::Answered(a) => send(&sender, &cipher, &InviteMsg::Answer(*a)),
                        Offered::Pending | Offered::Dropped => {}
                    }
                }
                InviteMsg::Answer(a) => {
                    // Another owner device answered: clear the request here too.
                    if a.verify(&id) && crate::network::gossip::active_may_answer_invite(topic, Some(a.by)) && inbox.borrow_mut().settle(a, now_ms()) {
                        notify();
                    }
                }
            }
        }
    });
}

/// Stop listening (the board session ended).
pub(crate) fn stop_listening() {
    if OWNER.with(|o| o.borrow_mut().take()).is_some() {
        notify();
    }
}

/// The owner side's state for the active board: (topic, board id, records, wake).
type OwnerHandle = ([u8; 32], BoardId, Rc<RefCell<HashMap<InviteId, InviteRecord>>>, futures_channel::mpsc::UnboundedSender<()>);

fn owner_handle() -> Option<OwnerHandle> {
    OWNER.with(|o| {
        o.borrow()
            .as_ref()
            .filter(|o| o.topic == crate::storage::opfs::active_board())
            .map(|o| (o.topic, o.board_id, o.records.clone(), o.wake.clone()))
    })
}

/// Write invite record `rec` to the board and take it in at once.
async fn save_record(topic: [u8; 32], rec: InviteRecord, records: &Rc<RefCell<HashMap<InviteId, InviteRecord>>>, wake: &futures_channel::mpsc::UnboundedSender<()>) -> Result<(), JsValue> {
    if crate::storage::opfs::active_board() != topic {
        return Err(JsValue::from_str("the board changed while this invite was being recorded"));
    }
    crate::storage::file::write_file(record_path(&rec.link.id()), rec.encode()).await?;
    if crate::storage::opfs::active_board() == topic {
        records.borrow_mut().insert(rec.link.id(), rec);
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
    let (topic, board, records, wake) = owner_handle().ok_or_else(|| JsValue::from_str("the board isn't open"))?;
    if !crate::network::gossip::active_may_make_invite(topic) {
        return Err(JsValue::from_str("this device can't invite people to the board"));
    }
    let link = InviteLink::parse(&fragment).ok_or_else(|| JsValue::from_str("not an invite link"))?;
    if link.board != board {
        return Err(JsValue::from_str("that invite is for another board"));
    }
    let now = now_ms();
    let id = link.id();
    let known = records.borrow().get(&id).map(|r| r.status(now));
    match known {
        Some(InviteStatus::Live) => return Ok(hex(&id)),
        Some(InviteStatus::Revoked) => return Err(JsValue::from_str("that invite was revoked")),
        Some(InviteStatus::Expired) => return Err(JsValue::from_str("that invite has expired")),
        None if link.expired(now) => return Err(JsValue::from_str("that invite has expired")),
        None => {}
    }
    // Recorded but not re-read yet (another tab, a moment ago): trust it only once it still verifies and is live.
    let existing = crate::storage::file::read_file(record_path(&id)).await;
    if crate::storage::opfs::active_board() != topic {
        return Err(JsValue::from_str("the board changed while this invite was being recorded"));
    }
    if let Ok(Some(text)) = existing {
        if let Some(rec) = InviteRecord::decode(&text) {
            let revoker = rec.revoked.as_ref().map(|r| r.by);
            if rec.link.id() == id && rec.verify(&board) && crate::network::gossip::active_honors_invite(topic, rec.by, revoker) {
                match rec.status(now) {
                    InviteStatus::Live => {
                        let _ = wake.unbounded_send(());
                        return Ok(hex(&id));
                    }
                    InviteStatus::Revoked => return Err(JsValue::from_str("that invite was revoked")),
                    InviteStatus::Expired => return Err(JsValue::from_str("that invite has expired")),
                }
            }
        }
        // Undecodable, or not honored for this board: fall through and overwrite it with a fresh record.
    }
    let me = crate::sync::tree_sync::load_or_create_device();
    let rec = InviteRecord::create(&me, link, now).with_label(&me, target.as_deref(), title.as_deref().unwrap_or(""), by_name.as_deref().unwrap_or(""));
    save_record(topic, rec, &records, &wake).await?;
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
    let Some((topic, _, records, _)) = owner_handle() else { return "[]".into() };
    let me = crate::sync::tree_sync::load_or_create_device().id();
    let now = now_ms();
    let records = records.borrow();
    let mut live: Vec<&InviteRecord> = records.values().filter(|r| r.status(now) == InviteStatus::Live).collect();
    live.sort_by_key(|r| std::cmp::Reverse(r.created_ms));
    let items: Vec<serde_json::Value> = live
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
    let Some((topic, _, records, wake)) = owner_handle() else { return Ok(false) };
    let me = crate::sync::tree_sync::load_or_create_device();
    let now = now_ms();
    let Some(mut rec) = records.borrow().get(&id).cloned() else { return Ok(false) };
    if rec.status(now) != InviteStatus::Live || !crate::network::gossip::active_honors_invite(topic, rec.by, Some(me.id())) {
        return Ok(false);
    }
    rec.revoke(&me, now);
    save_record(topic, rec, &records, &wake).await?;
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
            .inbox
            .borrow()
            .pending()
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
        let pending = o.inbox.borrow().get(&device).cloned()?;
        let live = o.records.borrow().get(&pending.invite).is_some_and(|r| r.status(now_ms()) == InviteStatus::Live);
        live.then_some((pending, o.topic))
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
        let (invite, answer) = o.inbox.borrow_mut().answer(
            &me,
            &my_name,
            &device,
            |p| if approve { Verdict::Approve(seal_board_link(&link, &p.invite, &p.req)) } else { Verdict::Deny },
            now_ms(),
        )?;
        let channels = o.channels.borrow();
        let ch = channels.get(&invite)?;
        send(&ch.sender, &ch.cipher, &InviteMsg::Answer(answer));
        Some(())
    });
    notify();
    if answered.is_some() {
        crate::storage::events::log(
            if approve { "auth.invite.approve" } else { "auth.invite.deny" },
            serde_json::json!({ "target": device_hex }),
        );
    }
    Ok(answered.is_some())
}

/// The requester side: one pending request.
struct Asker {
    ask: Option<InviteAsk>,
    invite: InviteLink,
    outcome: Option<InviteOutcome>,
    /// Peers on the invite's channel right now.
    peers: Rc<Cell<usize>>,
    _rendezvous: Option<Rc<crate::network::rendezvous::Rendezvous>>,
    _stop: Option<futures_channel::oneshot::Sender<()>>,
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
                ask: None,
                invite,
                outcome: Some(InviteOutcome::Expired),
                peers: Rc::new(Cell::new(0)),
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
    let ask = InviteAsk::new(crate::sync::tree_sync::load_or_create_device(), &name, invite, nonce, now_ms());
    let safety = ask.safety_code();
    send(&mesh.sender, &cipher, &ask.message());
    let rendezvous = mesh.rendezvous.map(Rc::new);
    let peers = Rc::new(Cell::new(0));
    let (stop_tx, stop_rx) = futures_channel::oneshot::channel::<()>();
    {
        let sender = mesh.sender.clone();
        let mut receiver = mesh.receiver;
        let rendezvous = rendezvous.clone();
        let peers = peers.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let mut stop = stop_rx.fuse();
            let mut ticks = gloo_timers::future::IntervalStream::new(TICK_MS).fuse();
            loop {
                let ev = futures_util::select! {
                    _ = stop => break,
                    _ = ticks.next() => {
                        let now = now_ms();
                        if invite.expired(now) {
                            ASKER.with(|a| if let Some(a) = a.borrow_mut().as_mut() { a.outcome = Some(InviteOutcome::Expired) });
                            notify();
                            break;
                        }
                        let due = ASKER.with(|a| a.borrow_mut().as_mut().and_then(|a| a.ask.as_mut()?.due(now)));
                        if let Some(msg) = due {
                            send(&sender, &cipher, &msg);
                        }
                        // No owner device reached yet: look for one in the channel record (paced
                        // by its gate, `ResolveGate::channel`), so one that comes online is found
                        // within seconds.
                        if peers.get() == 0 {
                            if let Some(r) = &rendezvous {
                                r.want_peers();
                            }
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
                match ev {
                    Event::NeighborUp(_) | Event::NeighborDown(_) => {
                        let now_peers = receiver.neighbors().count();
                        let up = now_peers > peers.get();
                        peers.set(now_peers);
                        let nudge = up
                            .then(|| ASKER.with(|a| a.borrow_mut().as_mut().and_then(|a| a.ask.as_mut()?.nudge(now_ms()))))
                            .flatten();
                        if let Some(msg) = nudge {
                            send(&sender, &cipher, &msg);
                        }
                        notify();
                    }
                    Event::Received(m) => {
                        let Some(InviteMsg::Answer(answer)) = cipher.open(&m.content).and_then(|p| InviteMsg::decode(&p)) else {
                            continue;
                        };
                        let settled = ASKER.with(|a| {
                            let mut a = a.borrow_mut();
                            let a = a.as_mut()?;
                            let outcome = a.ask.as_ref()?.receive(&answer, topic_of_link)?;
                            a.outcome = Some(outcome);
                            Some(())
                        });
                        if settled.is_some() {
                            notify();
                            break;
                        }
                    }
                    _ => {}
                }
            }
        });
    }
    ASKER.with(|a| {
        *a.borrow_mut() = Some(Asker {
            ask: Some(ask),
            invite,
            outcome: None,
            peers,
            _rendezvous: rendezvous,
            _stop: Some(stop_tx),
        })
    });
    notify();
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
        let mut v = serde_json::json!({
            "state": "waiting",
            "board": hex(&a.invite.board),
            "expiresMs": a.invite.expires_ms,
            "safety": a.ask.as_ref().map(|k| k.safety_code()).unwrap_or_default(),
            "peers": a.peers.get(),
        });
        match &a.outcome {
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
        let records = Rc::new(RefCell::new(HashMap::new()));
        let (wake, _rx) = futures_channel::mpsc::unbounded();
        assert!(save_record(a, rec, &records, &wake).await.is_err(), "should reject a board that's no longer active");
        crate::storage::opfs::set_active_board(a);
        assert!(crate::storage::file::read_file(record_path(&id)).await.unwrap().is_none(), "no record written for the old board");
    }
}
