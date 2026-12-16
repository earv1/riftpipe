//! Knock for the browser: request access to a board from a link that holds no secret
//! (`riftpipe_core::knock`, `docs/planned/knock.md`).
//!
//! **Owner side.** While a board is open ([`listen`], started by `irohConnect`, stopped
//! with the session), the page sits on the board's knock channel and lists itself in
//! the knock record. Requests land in a [`KnockInbox`]; `knockRequests()` lists them
//! (only on a device that may answer: an Admin of a claimed board, anyone on an open
//! one) and `answerKnock()` approves (grant + invite sealed to the requester) or denies.
//!
//! **Requester side.** `knockBoard(knockId, name)` joins that board's knock channel,
//! sends the request and keeps re-sending it while the page is open; `knockState()`
//! reports waiting / invited (with the board's link) / denied.
//!
//! Both sides fire a `riftpipe:knock` window event when their state changes.

use std::cell::RefCell;
use std::rc::Rc;

use futures_util::{FutureExt, StreamExt};
use iroh_gossip::{Event, GossipSender};
use riftpipe_core::crypto::MeshCipher;
use riftpipe_core::knock::{
    knock_id_of, knock_secret, seal_invite, KnockAsk, KnockId, KnockInbox, KnockMsg, KnockOutcome, Offered, Verdict,
};
use wasm_bindgen::prelude::*;

/// How often the owner side drops expired requests and the requester side checks
/// whether a re-send is due.
const KNOCK_TICK_MS: u32 = 1_000;

thread_local! {
    static LISTENER: RefCell<Option<Listener>> = const { RefCell::new(None) };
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
        if let Ok(ev) = web_sys::Event::new("riftpipe:knock") {
            let _ = w.dispatch_event(&ev);
        }
    }
}

/// Seal and broadcast `msg` on a knock channel (in the background: callers hold borrows).
fn send(sender: &GossipSender, cipher: &MeshCipher, msg: &KnockMsg) {
    let bytes = cipher.seal(&msg.encode());
    let sender = sender.clone();
    wasm_bindgen_futures::spawn_local(async move {
        if let Err(e) = sender.broadcast(bytes.into()).await {
            web_sys::console::warn_1(&format!("[knock] send failed: {e}").into());
        }
    });
}

/// The board whose link a sealed invite carries: its topic. Accepts a bare ticket or a
/// URL ending in `#<ticket>`.
fn topic_of_link(link: &str) -> Option<[u8; 32]> {
    let ticket = link.rsplit_once('#').map_or(link, |(_, t)| t);
    let (secret, _) = crate::iroh_link::parse_ticket(ticket).ok()?;
    Some(riftpipe_core::crypto::topic_from_secret(&secret))
}

/// The owner side for the open board.
struct Listener {
    topic: [u8; 32],
    id: KnockId,
    secret: [u8; 32],
    node: crate::gossip::Node,
    sender: GossipSender,
    cipher: Rc<MeshCipher>,
    inbox: Rc<RefCell<KnockInbox>>,
    _rendezvous: Option<crate::rendezvous::Rendezvous>,
    _stop: futures_channel::oneshot::Sender<()>,
}

/// Start listening for knocks on the open board (`secret`, gossip `topic`), replacing
/// any listener for another board. Failing to join only logs: the board works without.
pub(crate) async fn listen(node: crate::gossip::Node, secret: [u8; 32], topic: [u8; 32]) {
    stop_listening();
    let id = knock_id_of(&topic);
    let ks = knock_secret(&id);
    let mesh = match node.join_knock(ks, true).await {
        Ok(m) => m,
        Err(e) => {
            web_sys::console::warn_1(&format!("[knock] couldn't listen for requests: {e}").into());
            return;
        }
    };
    // The session may have moved on while we joined.
    if crate::opfs::active_board() != topic {
        return;
    }
    let cipher = Rc::new(MeshCipher::from_secret(&ks));
    let inbox = Rc::new(RefCell::new(KnockInbox::default()));
    let (stop_tx, stop_rx) = futures_channel::oneshot::channel::<()>();
    let mut receiver = mesh.receiver;
    {
        let (sender, cipher, inbox) = (mesh.sender.clone(), cipher.clone(), inbox.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let mut stop = stop_rx.fuse();
            let mut ticks = gloo_timers::future::IntervalStream::new(KNOCK_TICK_MS).fuse();
            loop {
                let ev = futures_util::select! {
                    _ = stop => break,
                    _ = ticks.next() => {
                        if inbox.borrow_mut().prune(now_ms()) {
                            notify();
                        }
                        continue;
                    }
                    ev = receiver.next().fuse() => ev,
                };
                let Some(Ok(Event::Received(m))) = ev else {
                    if ev.is_none() {
                        break;
                    }
                    continue;
                };
                let Some(msg) = cipher.open(&m.content).and_then(|p| KnockMsg::decode(&p)) else { continue };
                match msg {
                    KnockMsg::Ask(k) => {
                        if !crate::gossip::active_may_answer_knock(topic, None) {
                            continue;
                        }
                        let offered = inbox.borrow_mut().offer(k, &id, now_ms());
                        match offered {
                            Offered::Shown => notify(),
                            Offered::Answered(a) => send(&sender, &cipher, &KnockMsg::Answer(*a)),
                            Offered::Pending | Offered::Dropped => {}
                        }
                    }
                    KnockMsg::Answer(a) => {
                        // Another owner device answered: clear the request here too.
                        if a.verify(&id) && crate::gossip::active_may_answer_knock(topic, Some(a.by)) && inbox.borrow_mut().settle(a, now_ms()) {
                            notify();
                        }
                    }
                }
            }
        });
    }
    LISTENER.with(|l| {
        *l.borrow_mut() = Some(Listener {
            topic,
            id,
            secret,
            node,
            sender: mesh.sender,
            cipher,
            inbox,
            _rendezvous: mesh.rendezvous,
            _stop: stop_tx,
        })
    });
    notify();
}

/// Stop listening (the board session ended).
pub(crate) fn stop_listening() {
    if LISTENER.with(|l| l.borrow_mut().take()).is_some() {
        notify();
    }
}

/// The public knock id of the board with gossip topic `topic_hex` (64 hex), as 32 hex —
/// what a name-only link carries (`null` for a malformed topic).
#[wasm_bindgen(js_name = knockIdOf)]
pub fn knock_id_of_topic(topic_hex: String) -> Option<String> {
    parse_hex::<32>(&topic_hex).map(|t| hex(&knock_id_of(&t)))
}

/// Requests waiting on the open board, as a JSON array of `{device, name, safety}` —
/// `safety` is the requester's safety code (`JoinRequest::safety_code`, the code its
/// page shows). `[]` on a device that may not answer them.
#[wasm_bindgen(js_name = knockRequests)]
pub fn knock_requests() -> String {
    LISTENER.with(|l| {
        let l = l.borrow();
        let Some(l) = l.as_ref().filter(|l| crate::gossip::active_may_answer_knock(l.topic, None)) else {
            return "[]".into();
        };
        let items: Vec<serde_json::Value> = l
            .inbox
            .borrow()
            .pending()
            .map(|k| {
                serde_json::json!({
                    "device": hex(&k.request.device_id),
                    "name": k.request.name,
                    "safety": k.request.safety_code(),
                })
            })
            .collect();
        serde_json::to_string(&items).unwrap_or_else(|_| "[]".into())
    })
}

/// Answer device `device_hex`'s request on the open board, signing as this device named
/// `my_name` (shown to the requester). Approve: on a claimed board grant it Member access
/// first, then send it the board's invite link sealed to its key. Deny: tell it so.
/// `false` if there's no such request or this device may not answer it.
#[wasm_bindgen(js_name = answerKnock)]
pub async fn answer_knock(device_hex: String, approve: bool, my_name: String) -> Result<bool, JsValue> {
    let Some(device) = parse_hex::<32>(&device_hex) else { return Ok(false) };
    let found = LISTENER.with(|l| {
        l.borrow().as_ref().and_then(|l| l.inbox.borrow().get(&device).cloned().map(|k| (k, l.topic)))
    });
    let Some((knock, topic)) = found else { return Ok(false) };
    if !crate::gossip::active_may_answer_knock(topic, None) {
        return Ok(false);
    }
    if approve && crate::gossip::active_locked(topic) && !crate::gossip::active_approve_knock(topic, knock.request.clone()).await? {
        return Ok(false);
    }
    let me = crate::tree_sync::load_or_create_device();
    let answered = LISTENER.with(|l| {
        let l = l.borrow();
        let l = l.as_ref().filter(|l| l.topic == topic)?;
        let link = crate::iroh_link::ticket_of(&l.secret, &l.node.addr());
        let id = l.id;
        let answer = l.inbox.borrow_mut().answer(
            &me,
            &my_name,
            &id,
            &device,
            |k| if approve { Verdict::Invite(seal_invite(&link, &id, k)) } else { Verdict::Deny },
            now_ms(),
        )?;
        send(&l.sender, &l.cipher, &KnockMsg::Answer(answer));
        Some(())
    });
    notify();
    if answered.is_some() {
        crate::events::log(
            if approve { "auth.knock.approve" } else { "auth.knock.deny" },
            serde_json::json!({ "target": device_hex }),
        );
    }
    Ok(answered.is_some())
}

/// The requester side: one pending knock.
struct Asker {
    ask: KnockAsk,
    outcome: Option<KnockOutcome>,
    /// Peers on the knock channel right now.
    peers: usize,
    _rendezvous: Option<Rc<crate::rendezvous::Rendezvous>>,
    _stop: futures_channel::oneshot::Sender<()>,
}

/// Ask for an invite to the board with knock id `knock_id_hex` (32 hex), as `name`.
/// Replaces any pending knock. Returns the safety code both screens show.
#[wasm_bindgen(js_name = knockBoard)]
pub async fn knock_board(knock_id_hex: String, name: String) -> Result<String, JsValue> {
    let id = parse_hex::<16>(&knock_id_hex).ok_or_else(|| JsValue::from_str("not a knock id"))?;
    cancel_knock();
    let node = crate::tree_sync::page_node(crate::tree_sync::load_or_create_secret_key())
        .await
        .map_err(|e| JsValue::from_str(&e))?;
    let ks = knock_secret(&id);
    let mesh = node.join_knock(ks, false).await.map_err(|e| JsValue::from_str(&e))?;
    let cipher = Rc::new(MeshCipher::from_secret(&ks));
    let nonce: [u8; 16] = riftpipe_core::crypto::generate_secret()[..16].try_into().expect("16 bytes");
    let ask = KnockAsk::new(crate::tree_sync::load_or_create_device(), &name, id, nonce, now_ms());
    let safety = ask.safety_code();
    send(&mesh.sender, &cipher, &ask.message());
    let rendezvous = mesh.rendezvous.map(Rc::new);
    let (stop_tx, stop_rx) = futures_channel::oneshot::channel::<()>();
    {
        let sender = mesh.sender.clone();
        let mut receiver = mesh.receiver;
        let rendezvous = rendezvous.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let mut stop = stop_rx.fuse();
            let mut ticks = gloo_timers::future::IntervalStream::new(KNOCK_TICK_MS).fuse();
            loop {
                let ev = futures_util::select! {
                    _ = stop => break,
                    _ = ticks.next() => {
                        let due = ASKER.with(|a| a.borrow_mut().as_mut().and_then(|a| {
                            let msg = a.ask.due(now_ms())?;
                            Some((msg, a.peers))
                        }));
                        if let Some((msg, peers)) = due {
                            send(&sender, &cipher, &msg);
                            if peers == 0 {
                                if let Some(r) = &rendezvous {
                                    r.want_peers();
                                }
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
                        let peers = receiver.neighbors().count();
                        let nudge = ASKER.with(|a| {
                            let mut a = a.borrow_mut();
                            let a = a.as_mut()?;
                            let up = peers > a.peers;
                            a.peers = peers;
                            up.then(|| a.ask.nudge(now_ms())).flatten()
                        });
                        if let Some(msg) = nudge {
                            send(&sender, &cipher, &msg);
                        }
                        notify();
                    }
                    Event::Received(m) => {
                        let Some(KnockMsg::Answer(answer)) = cipher.open(&m.content).and_then(|p| KnockMsg::decode(&p)) else {
                            continue;
                        };
                        let settled = ASKER.with(|a| {
                            let mut a = a.borrow_mut();
                            let a = a.as_mut()?;
                            let outcome = a.ask.receive(&answer, topic_of_link)?;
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
        *a.borrow_mut() = Some(Asker { ask, outcome: None, peers: 0, _rendezvous: rendezvous, _stop: stop_tx })
    });
    notify();
    Ok(safety)
}

/// The pending knock, as JSON: `{"state":"idle"}`, or `{"state":"waiting"|"invited"|"denied",
/// "knockId", "safety", "peers"}` plus `"link"` (the board's invite link) and `"by"` (the
/// approving device's name) once invited, `"by"` once denied.
#[wasm_bindgen(js_name = knockState)]
pub fn knock_state() -> String {
    ASKER.with(|a| {
        let a = a.borrow();
        let Some(a) = a.as_ref() else { return r#"{"state":"idle"}"#.to_string() };
        let mut v = serde_json::json!({
            "state": "waiting",
            "knockId": hex(a.ask.knock_id()),
            "safety": a.ask.safety_code(),
            "peers": a.peers,
        });
        match &a.outcome {
            None => {}
            Some(KnockOutcome::Invited { link, by_name }) => {
                v["state"] = "invited".into();
                v["link"] = link.clone().into();
                v["by"] = by_name.clone().into();
            }
            Some(KnockOutcome::Denied { by_name }) => {
                v["state"] = "denied".into();
                v["by"] = by_name.clone().into();
            }
        }
        v.to_string()
    })
}

/// Stop asking (leave the knock channel) and forget the pending knock.
#[wasm_bindgen(js_name = cancelKnock)]
pub fn cancel_knock() {
    if ASKER.with(|a| a.borrow_mut().take()).is_some() {
        notify();
    }
}
