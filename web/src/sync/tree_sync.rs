//! Per-file tree sync over an established WebRTC link — the layer that turns
//! "runs in a browser" into "*collaborates* in a browser". The protocol + merge
//! state live in [`riftpipe_core::sync`] (shared with the native peer); this is
//! the browser binding: a WebRTC link, OPFS writes via `on_merged`, and the
//! `connectAndSync` entry the app calls.
//!
//! Decoupled from OPFS via `on_merged` (one page shares one OPFS, so a
//! storage-coupled test would be a confound).

use std::cell::RefCell;
use std::rc::Rc;

use futures_channel::mpsc::{unbounded, UnboundedSender};
use futures_util::StreamExt;
use riftpipe_core::{sync::recovery::Lookup, sync::{Change, SyncMsg, Syncer}};
use wasm_bindgen::prelude::*;

use crate::{network::webrtc::WebrtcLink, sync::recovery::SessionRebirths};

thread_local! {
    /// The active tree connection, if any (single-threaded wasm).
    static SYNC: RefCell<Option<TreeSync>> = const { RefCell::new(None) };
}

/// Connect to the peer sharing `room` (the connection id) via the signaling server,
/// then sync the file tree over the link: a peer's merged file lands in OPFS and
/// `on_change` fires so the UI refetches. Call once; the app's local edits are
/// pushed automatically thereafter (via [`push_text`] / [`push_lww`]).
#[wasm_bindgen(js_name = connectAndSync)]
pub async fn connect_and_sync(
    ws_url: String,
    room: String,
    on_change: js_sys::Function,
) -> Result<(), JsValue> {
    let link = crate::network::webrtc::connect_via_signaling(&ws_url, &room).await?;
    crate::network::gossip::clear_active();
    // No topic on this transport: the tree is this page's board (its link or
    // its own hosted board), the same one pre-connect reads used.
    let board = enter_board(page_board_topic()).await;
    let session = TreeSync::webrtc(link, Syncer::new(make_agent()), opfs_on_merged(on_change, board, true), Some(board));
    SYNC.with(|c| *c.borrow_mut() = Some(session));
    // As in the ordinary pair startup, saves can push before priming awaits OPFS.
    wasm_bindgen_futures::spawn_local(TreeSync::prime_pair(board));
    Ok(())
}

/// Use this pair session's history, or seed a fresh origin from the checked file.
/// Mesh records do not establish a pair's causal base, even when their bytes match.
async fn pair_text_base(
    topic: [u8; 32], path: &str, writer: String, cached: Option<riftpipe_core::sync::DurablePath>,
) -> Result<(Syncer, Lookup<String>), JsValue> {
    use crate::storage::opfs;
    let before = opfs::read_text_path_checked(&topic, path).await;
    let snapshot = match &before {
        Lookup::Found(text) => Some(text.as_str()),
        Lookup::Missing => None,
        Lookup::Unreadable(e) => return Err(JsValue::from_str(e)),
    };
    let matches_file = |scratch: &Syncer| match scratch.current_path_write(path).change {
        Some(Change::Write { bytes, .. }) => snapshot.is_some_and(|text| text.as_bytes() == bytes),
        _ => snapshot.is_none(),
    };
    let mut scratch = Syncer::new(writer.as_str());
    if let Some(record) = &cached {
        scratch.import_committed_text(record).map_err(JsValue::from_str)?;
        if matches_file(&scratch) { return Ok((scratch, before)); }
    }
    match snapshot {
        Some(text) => { scratch.local_text(path, text); }
        None => { scratch.local_delete(path); }
    }
    Ok((scratch, before))
}

/// A merge handler: lands a peer's [`Change`] (a merged write or a delete).
pub type OnChange = Rc<dyn Fn(Change)>;

/// A merge handler that lands the change in board `board`'s OPFS tree (the board
/// the link syncs — even if the page has switched since): writes the merged file or
/// removes the peer-deleted one, fires a per-path `riftpipe:file-changed` event (the
/// file API's `watch`), and nudges the UI to refetch via the legacy `on_change`
/// callback.
///
/// **Auto-capture invariant (Golden Rule):** Remote CRDT merges and peer deletes
/// land directly in OPFS via `opfs::queue_merged_file` / `opfs::queue_removed_file`
/// / `land_wal_merge` and MUST NEVER route through `storage::file::{write_file,
/// write_file_bytes, delete_file}` or `storage::capture`. The authoring peer
/// already captured its local mutation into its own device event log; re-capturing
/// on merge would cause N² event amplification and misattribute authorship.
fn opfs_on_merged(on_change: js_sys::Function, board: [u8; 32], text_installed: bool) -> OnChange {
    let on_change = Rc::new(on_change);
    Rc::new(move |change: Change| {
        let cb = on_change.clone();
        match change {
            Change::Write { path, bytes } => {
                let p = path.clone();
                let after = move || {
                    // Record the merge for history/debugging (coalesced) — but events/
                    // paths are skipped inside log_merge, or logging a merged log
                    // would recurse forever.
                    crate::storage::events::log_merge(&p);
                    dispatch_file_changed(&p);
                    let _ = cb.call0(&JsValue::NULL);
                };
                if riftpipe_core::sync::is_wal_path(&path) {
                    // A `.wal` log keeps no record: read-then-observe (spawned — it awaits the
                    // file), so a raw line appended meanwhile is framed, never overwritten.
                    let q = path.clone();
                    wasm_bindgen_futures::spawn_local(land_wal_merge(
                        board,
                        path,
                        bytes,
                        move |t| observe_wal_live(board, &q, t).map(|(_, out)| out),
                        after,
                    ));
                    return;
                }
                if text_installed && riftpipe_core::sync::is_text_path(&path) {
                    after(); // Text was installed before exposing the change.
                    return;
                }
                // Queued (not spawned) so the path's record, queued right after by the
                // mesh driver, is written AFTER this file — see `opfs::queue_merged_file`.
                crate::storage::opfs::queue_merged_file(board, path, bytes, after);
            }
            Change::WalAppend { path, bytes } => {
                let p = path.clone();
                let after = move || {
                    crate::storage::events::log_merge(&p);
                    dispatch_file_changed(&p);
                    let _ = cb.call0(&JsValue::NULL);
                };
                let q = path.clone();
                wasm_bindgen_futures::spawn_local(async move {
                    let full = observe_wal_live(board, &q, "")
                        .map(|(_, out)| out.into_bytes())
                        .unwrap_or(bytes);
                    let q2 = q.clone();
                    land_wal_merge(
                        board,
                        path,
                        full,
                        move |t| observe_wal_live(board, &q2, t).map(|(_, out)| out),
                        after,
                    )
                    .await;
                });
            }
            Change::Remove { path } => {
                let p = path.clone();
                let after = move || {
                    crate::storage::events::log_delete(&p);
                    dispatch_file_changed(&p);
                    let _ = cb.call0(&JsValue::NULL);
                };
                if text_installed && riftpipe_core::sync::is_text_path(&path) { after(); }
                else { crate::storage::opfs::queue_removed_file(board, path, after); }
            }
        }
    })
}

/// Fire a `riftpipe:file-changed` CustomEvent on `window` (detail: the path), so
/// an app can `watch` the synced tree per path — nothing app-specific here.
pub(crate) fn dispatch_file_changed(path: &str) {
    if let Some(w) = web_sys::window() {
        let init = web_sys::CustomEventInit::new();
        init.set_detail(&JsValue::from_str(path));
        if let Ok(ev) = web_sys::CustomEvent::new_with_event_init_dict("riftpipe:file-changed", &init) {
            let _ = w.dispatch_event(&ev);
        }
    }
}

/// Once `node` has a dialable (relay) address, fire a `riftpipe:host-ticket` CustomEvent on
/// `window` (detail: board `secret`'s ticket with that address), so the app replaces the
/// address-less link it was handed. Gives up when the page leaves board `topic`.
async fn announce_host_ticket(node: crate::network::gossip::Node, board: riftpipe_core::security::crypto::BoardSecret, exts: Vec<(u8, Vec<u8>)>, topic: [u8; 32]) {
    loop {
        gloo_timers::future::TimeoutFuture::new(250).await;
        if crate::storage::opfs::active_board() != topic {
            return;
        }
        let addr = node.addr();
        if addr.addrs.is_empty() {
            continue;
        }
        if let Some(w) = web_sys::window() {
            let init = web_sys::CustomEventInit::new();
            init.set_detail(&JsValue::from_str(&crate::network::iroh_link::ticket_of(&board, &addr, &exts)));
            if let Ok(ev) = web_sys::CustomEvent::new_with_event_init_dict("riftpipe:host-ticket", &init) {
                let _ = w.dispatch_event(&ev);
            }
        }
        return;
    }
}

thread_local! {
    /// The page's one iroh endpoint (see `gossip::Node`).
    static NODE: RefCell<Option<crate::network::gossip::Node>> = const { RefCell::new(None) };
}

/// The page's `Node` for `sk`: the bound one if it is `sk`'s, else bind and keep it.
/// A different key only happens after "New board", which reloads the page anyway.
pub(crate) async fn page_node(sk: iroh::SecretKey) -> Result<crate::network::gossip::Node, String> {
    let bound = NODE.with(|c| c.borrow().clone());
    if let Some(node) = bound.filter(|n| n.id() == sk.public()) {
        return Ok(node);
    }
    let node = crate::network::gossip::Node::bind(sk).await?;
    NODE.with(|c| *c.borrow_mut() = Some(node.clone()));
    Ok(node)
}

/// Connect + sync a file tree over **iroh** — no signaling server, no host you run
/// (traffic rides n0's relays). With an empty `ticket`, this peer becomes the
/// host: it binds, returns its ticket at once (put it in the share link; one with
/// the relay address follows as `riftpipe:host-ticket` when it had none), and
/// accepts a peer. With a ticket, this peer joins that host. Returns the host ticket (host)
/// or null (joiner). The app's pushes sync automatically thereafter.
fn ticket_is_host(
    parsed: Option<&crate::network::iroh_link::DecodedTicket>,
    my_id: iroh::EndpointId,
    my_device_id: riftpipe_core::security::identity::DeviceId,
) -> bool {
    match parsed {
        Some(t) => t.addr.id == my_id && t.board.creator().is_none_or(|c| c == my_device_id),
        None => true,
    }
}

#[wasm_bindgen(js_name = irohConnect)]
pub async fn iroh_connect(ticket: String, on_change: js_sys::Function) -> Result<JsValue, JsValue> {
    use crate::network::gossip::GossipTreeSync;
    use crate::network::iroh_link::{parse_ticket, ticket_of};
    let sk = load_or_create_secret_key();
    let my_id = sk.public();

    // Tear down any prior mesh session. The endpoint is reused (never rebound).
    crate::network::gossip::clear_active();

    // Parse an incoming link into (board secret, host address). We host when
    // there's no link, OR the link is our OWN (its address is us — a reloaded
    // host recognizing its share link). The board SECRET — not our endpoint id —
    // now defines the topic + frame cipher.
    let parsed = if ticket.is_empty() {
        None
    } else {
        Some(parse_ticket(&ticket).map_err(|e| JsValue::from_str(&format!("not a board link: {e}")))?)
    };
    let device = load_or_create_device();
    let is_host = ticket_is_host(parsed.as_ref(), my_id, device.id());

    // Our own link is authoritative for the secret if present (survives a
    // localStorage wipe that kept the URL); else persist-or-mint one. A joiner's
    // link carries the secret and the host to dial.
    let (board, exts) = match &parsed {
        Some(t) => (t.board, t.exts.clone()),
        None => (load_or_create_board_secret(), Vec::new()),
    };
    if is_host {
        persist_board_secret(&board);
    }
    // Scope the file tree to this board BEFORE joining (a failed join still
    // works solo on the right tree).
    let binding = riftpipe_core::security::identity::BoardBinding::from_secret(&board);
    let topic = enter_board(binding.topic).await;
    let on_merged = opfs_on_merged(on_change, topic, true);
    // Device-linking auth: always carry this device's identity + the trust log
    // and epoch announces persisted for this board (its topic). The board is
    // "open" until someone locks it (adds a genesis); `lockBoard()` does that
    // live. See `web::gossip::Auth`.
    let claimed = crate::storage::opfs::board_claimed(&topic).await;
    let writer = crate::network::gossip::device_gossip_agent(&device);
    let auth = crate::network::gossip::Auth::load_authoritative(device, binding, claimed).await?;
    // Bootstrap and the live text lane share one writer identity and rebirth order.
    let rebirths = SessionRebirths::default();
    let mut syncer = crate::storage::opfs::restore_syncer_with_rebirths(topic, writer, &rebirths).await;
    let node = page_node(sk).await.map_err(|e| JsValue::from_str(&e))?;
    // Peers seen on this board before: dialed now too (a reloaded host has no
    // bootstrap of its own — this is how it finds its joiners again).
    let known: Vec<iroh::EndpointId> = crate::network::gossip::load_peer_book(&topic)
        .ids()
        .iter()
        .filter_map(|b| iroh::EndpointId::from_bytes(b).ok())
        .collect();

    let server_hint = parsed.as_ref().and_then(|t| t.server_hint(crate::wake::allow_dev_urls()));
    let fresh_invite = !is_host && server_hint.is_some();
    let (mesh, my_ticket) = if is_host {
        let mesh = node.join(board, None, &known).await.map_err(|e| JsValue::from_str(&e))?;
        // The board is usable before the endpoint reaches a relay (offline, or a slow relay):
        // the ticket carries what the endpoint has now — an id alone still dials through
        // discovery — and the one with the relay address follows as `riftpipe:host-ticket`.
        let addr = node.addr();
        if addr.addrs.is_empty() {
            wasm_bindgen_futures::spawn_local(announce_host_ticket(node.clone(), board, exts.clone(), topic));
        }
        let host_ticket = if let Some(spec) = auth.trust().server() {
            crate::network::iroh_link::ticket_of_with_server(
                &board,
                &addr,
                Some(spec),
                crate::wake::allow_dev_urls(),
            )
        } else {
            ticket_of(&board, &addr, &exts)
        };
        (mesh, Some(host_ticket))
    } else {
        let addr = parsed.unwrap().addr;
        let mesh = node.join(board, Some(addr), &known).await.map_err(|e| JsValue::from_str(&e))?;
        (mesh, None)
    };

    // Under the board's `.wal` lock: read the `.wal` files, go live, then re-observe them —
    // a `walAppend` made offline since `restore_syncer` read them is framed and sent.
    let wal_lock = crate::storage::opfs::wal_lock(topic).await;
    let wal_files = crate::storage::opfs::wal_files(topic).await;
    // Files written or deleted with no session up (after the restore read the tree) join the
    // Syncer before any merge can land; no await between this and going live.
    apply_unsent(topic, &mut syncer, &rebirths).await;
    crate::network::gossip::set_active(GossipTreeSync::with_options(
        mesh,
        syncer,
        on_merged,
        auth,
        rebirths,
        Some(board),
        server_hint,
        fresh_invite,
        is_host,
    ));
    // Listen for requests on the board's invite links while the board is open.
    wasm_bindgen_futures::spawn_local(crate::security::invite::listen(node.clone(), board, exts, topic));
    // Event lines whose batched push found no session (appended after the restore read the tree).
    wasm_bindgen_futures::spawn_local(crate::storage::events::push_unsynced(topic));
    reobserve_wal_files(topic, wal_files, |p, t| crate::network::gossip::try_observe_wal(topic, p, t)).await;
    drop(wal_lock);

    Ok(my_ticket.map(|t| JsValue::from_str(&t)).unwrap_or(JsValue::NULL))
}

/// The board this page is for: its link's (`location.hash`) secret, else this
/// browser's own hosted board (minting one, as connecting would) — the same
/// choice [`iroh_connect`] makes, so the file API reads the right tree even
/// before the page connects.
pub(crate) fn page_board_topic() -> [u8; 32] {
    let hash = web_sys::window().and_then(|w| w.location().hash().ok()).unwrap_or_default();
    let ticket = hash.trim_start_matches('#');
    let board = match crate::network::iroh_link::parse_ticket(ticket) {
        Ok(t) if !ticket.is_empty() => t.board,
        _ => load_or_create_board_secret(),
    };
    board.topic()
}

/// Scope the file tree to board `topic`, upgrade a pre-scoping OPFS root once,
/// and nudge the UI to re-read (the page may have read another board's tree).
async fn enter_board(topic: [u8; 32]) -> [u8; 32] {
    crate::storage::opfs::set_active_board(topic);
    if crate::storage::opfs::has_legacy_root().await {
        match legacy_root_decision(&topic) {
            LegacyRoot::Adopt(board) => crate::storage::opfs::adopt_legacy_root(&board).await,
            LegacyRoot::Quarantine => crate::storage::opfs::quarantine_legacy_root().await,
        };
    }
    dispatch_file_changed("");
    topic
}

/// What happens to a pre-scoping OPFS root (one tree shared by every board this
/// browser opened).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LegacyRoot {
    /// Move it into this board's tree.
    Adopt([u8; 32]),
    /// Move it into `.legacy-root/`: kept, never synced, adopted, or wiped.
    Quarantine,
}

/// localStorage: the legacy-root decision, made once (`board:<hex>` or
/// `quarantine`) so a retry of a partial move, or a later page with a different
/// hosted board / link, never sends the tree elsewhere.
const LEGACY_ROOT_DECISION_KEY: &str = "riftpipe:legacy-root";

/// The (sticky) legacy-root decision; decided on first use with
/// [`decide_legacy_root`] and stored.
fn legacy_root_decision(opening: &[u8; 32]) -> LegacyRoot {
    let storage = web_sys::window().and_then(|w| w.local_storage().ok().flatten());
    let stored = storage.as_ref().and_then(|s| s.get_item(LEGACY_ROOT_DECISION_KEY).ok().flatten());
    if let Some(d) = stored.as_deref().and_then(parse_legacy_root) {
        return d;
    }
    let d = decide_legacy_root(
        persisted_board_secret().map(|s| s.topic()),
        crate::network::gossip::legacy_trust_founder(),
        load_or_create_device().id(),
        *opening,
    );
    if let Some(s) = &storage {
        let v = match d {
            LegacyRoot::Adopt(b) => format!("board:{}", to_hex(&b)),
            LegacyRoot::Quarantine => "quarantine".to_string(),
        };
        let _ = s.set_item(LEGACY_ROOT_DECISION_KEY, &v);
    }
    d
}

fn parse_legacy_root(v: &str) -> Option<LegacyRoot> {
    if v == "quarantine" {
        return Some(LegacyRoot::Quarantine);
    }
    v.strip_prefix("board:").and_then(hex32).map(LegacyRoot::Adopt)
}

/// Where a pre-scoping root tree may safely go. It is the union of everything
/// this browser opened, so it may hold claimed content. Adopt it only if no
/// other device's claim was ever seen here — no legacy trust log, or one this
/// device founded (that log then migrates into the same hosted board, so the
/// adopted files stay claimed):
/// - into this browser's own hosted board, if it has one;
/// - else, with no legacy log at all (all of it was open-board content), into
///   the board being opened;
/// - otherwise quarantine.
fn decide_legacy_root(
    hosted: Option<[u8; 32]>,
    legacy_founder: Option<Option<[u8; 32]>>,
    me: [u8; 32],
    opening: [u8; 32],
) -> LegacyRoot {
    let no_foreign_claim = match legacy_founder {
        None => true,
        Some(founder) => founder == Some(me),
    };
    match (hosted, legacy_founder) {
        (Some(h), _) if no_foreign_claim => LegacyRoot::Adopt(h),
        (None, None) => LegacyRoot::Adopt(opening),
        _ => LegacyRoot::Quarantine,
    }
}

/// This device's persisted signing identity (secret `riftpipe:device`, sealed at
/// rest — see [`crate::security::secrets`]), or a freshly minted + stored one. The seed is
/// secret; only the id is shared.
pub(crate) fn load_or_create_device() -> riftpipe_core::security::identity::DeviceKey {
    use riftpipe_core::security::identity::DeviceKey;
    const STORE_KEY: &str = "riftpipe:device";
    if let Some(seed) = crate::security::secrets::get(STORE_KEY).as_deref().and_then(hex32) {
        return DeviceKey::from_seed(&seed);
    }
    let key = DeviceKey::generate();
    crate::security::secrets::set(STORE_KEY, &to_hex(&key.seed()));
    key
}

/// This browser's device id (hex), creating + persisting the identity if needed.
/// Share it so a board's author can authorize (grant) this device.
#[wasm_bindgen(js_name = deviceId)]
pub fn device_id() -> String {
    load_or_create_device().id().iter().map(|b| format!("{b:02x}")).collect()
}

/// **Lock this board**: become its author (the first opener locks it). Broadcasts
/// the genesis live so every peer starts enforcing. Returns `true` if it locked,
/// `false` if the board already has an author. On a board this device joined by a
/// link it rejects ("Board still syncing…") until it has caught up with the link's
/// host or another member holding the board's full auth log, so a claim can't race an
/// owner's claim that hasn't arrived yet.
#[wasm_bindgen(js_name = lockBoard)]
pub async fn lock_board() -> Result<bool, JsValue> {
    let ok = crate::network::gossip::active_lock().await?;
    if ok {
        crate::storage::events::log("auth.claim", serde_json::json!({}));
    }
    Ok(ok)
}

/// **Grant** a device (its hex id) write access on this board. Only the author
/// (Admin) can; broadcasts the grant live. `false` if we can't grant or the id
/// is malformed.
#[wasm_bindgen(js_name = grantDevice)]
pub async fn grant_device(hex_id: String) -> Result<bool, JsValue> {
    match hex32(&hex_id) {
        Some(id) => {
            let ok = crate::network::gossip::active_grant(id).await?;
            if ok {
                crate::storage::events::log("auth.grant", serde_json::json!({ "target": hex_id }));
            }
            Ok(ok)
        }
        None => Ok(false),
    }
}

/// **Remove** a device (hex id): signed revoke + read-key rotation — it can't decrypt
/// anything new. Owner/Admin only; the founder can't be removed. `false` if we
/// can't remove it or the id is malformed.
#[wasm_bindgen(js_name = revokeDevice)]
pub async fn revoke_device(hex_id: String) -> Result<bool, JsValue> {
    match hex32(&hex_id) {
        Some(id) => {
            let ok = crate::network::gossip::active_revoke(id).await?;
            if ok {
                crate::storage::events::log("auth.revoke", serde_json::json!({ "target": hex_id }));
            }
            Ok(ok)
        }
        None => Ok(false),
    }
}

/// **General access**: move this board's dial to `mode` — `"restricted"` (only approved
/// devices read or write), `"viewer"` (anyone with the link reads; members write) or
/// `"editor"` (anyone with the link reads and writes). Admin only; `"restricted"` from a
/// link mode rotates the read key. `false` if we can't or `mode` is unknown.
#[wasm_bindgen(js_name = setBoardAccess)]
pub async fn set_board_access(mode: String) -> Result<bool, JsValue> {
    let Some(m) = riftpipe_core::security::epoch::AccessMode::parse(&mode) else { return Ok(false) };
    let ok = crate::network::gossip::active_set_access(m).await?;
    if ok {
        crate::storage::events::log("auth.access", serde_json::json!({ "mode": m.as_str() }));
    }
    Ok(ok)
}

/// Authorized devices as JSON `[{device, role, founder, me}]` (`role` is
/// `"admin"` or `"member"`) — the owner's members list.
#[wasm_bindgen(js_name = boardMembers)]
pub fn board_members() -> String {
    crate::network::gossip::active_members()
}

/// **Ask for access**: request write access on a locked board. Broadcasts a
/// join request signed with display `name` (optional, like the CLI's `--name`;
/// trimmed, control/format characters replaced, capped) so the author sees it in
/// their approval inbox; `authState().myRequest` then carries its safety code.
/// `true` if a request went out, `false` if the board is open or we're already
/// authorized.
#[wasm_bindgen(js_name = requestAccess)]
pub fn request_access(name: Option<String>) -> bool {
    let ok = crate::network::gossip::active_request_access(name.as_deref().unwrap_or(""));
    if ok {
        crate::storage::events::log("auth.request", serde_json::json!({}));
    }
    ok
}

/// Pending access requests awaiting this device's approval, as a JSON array of
/// `{device, name, safety}` — the author's "someone asked" inbox.
#[wasm_bindgen(js_name = pendingRequests)]
pub fn pending_requests() -> String {
    crate::network::gossip::active_pending_requests()
}

/// Auth state of the active board as JSON:
/// `{locked, device, authorized, isAuthor, author, requested, myRequest, canRead, canWrite,
/// access, epoch, isAdmin, passkeys, passkeyHere}` — what the login UI renders.
/// `myRequest` is `{name, safety}` while our access request waits (the safety code
/// to compare with the one the owner sees), else null.
/// `canRead` is false on a Restricted board until this device is wrapped into the
/// latest epoch (or once it was removed); `access` is the general-access dial
/// (`"restricted"` | `"viewer"` | `"editor"`); `canWrite` is whether this device's
/// edits go out (false for a non-member on a Viewer or Restricted board); `epoch` is the latest epoch seq this device holds
/// (0 = none); `passkeys` is how many registered passkeys can link a device
/// from this page's relying party (hostname; their registrant still an
/// Admin); `passkeyHere` is `passkeys > 0`.
#[wasm_bindgen(js_name = authState)]
pub fn auth_state() -> String {
    crate::network::gossip::active_auth_state()
}
/// Enroll the active board on an on-demand board server (`GET /info` -> trust update -> `POST /admin/boards`).
#[wasm_bindgen(js_name = addServer)]
pub async fn add_server(wake_url: String, admin_token: String) -> Result<String, JsValue> {
    crate::network::gossip::active_add_server(wake_url, admin_token).await
}

/// Remove the active board's configured server (clears `TrustEntry::Server`, revokes server device,
/// and optionally calls `DELETE /admin/boards/{topic}` when `admin_token` is supplied).
#[wasm_bindgen(js_name = removeServer)]
pub async fn remove_server(admin_token: Option<String>) -> Result<bool, JsValue> {
    crate::network::gossip::active_remove_server(admin_token).await
}

/// Inspect the active board's server configuration and head-check status as JSON.
#[wasm_bindgen(js_name = serverStatus)]
pub async fn server_status() -> Result<String, JsValue> {
    crate::network::gossip::active_server_status().await
}

/// Load the browser's persisted iroh identity (secret `riftpipe:iroh_sk`), or
/// generate + store one. A stable identity means a host's shareable ticket survives reloads.
pub(crate) fn load_or_create_secret_key() -> iroh::SecretKey {
    const STORE_KEY: &str = "riftpipe:iroh_sk";
    if let Some(bytes) = crate::security::secrets::get(STORE_KEY).as_deref().and_then(hex32) {
        return iroh::SecretKey::from_bytes(&bytes);
    }
    let sk = iroh::SecretKey::generate();
    crate::security::secrets::set(STORE_KEY, &to_hex(&sk.to_bytes()));
    sk
}

/// Secret key of the persisted board secret.
const BOARD_SECRET_KEY: &str = "riftpipe:board_secret";

/// Load the host's persisted board secret, or mint + store
/// one. Persisting it keeps the board's topic (`H(secret)`) — and so the share
/// link — stable across reloads, exactly as [`load_or_create_secret_key`] keeps
/// the endpoint identity stable.
pub(crate) fn load_or_create_board_secret() -> riftpipe_core::security::crypto::BoardSecret {
    if let Some(board) = persisted_board_secret() {
        return board;
    }
    let board = riftpipe_core::security::crypto::BoardSecret::generate_bound(load_or_create_device().id());
    persist_board_secret(&board);
    board
}
pub(crate) fn persisted_board_secret() -> Option<riftpipe_core::security::crypto::BoardSecret> {
    let raw = crate::security::secrets::get(BOARD_SECRET_KEY)?;
    if let Some(rest) = raw.strip_prefix("v2:") {
        let (n, c) = rest.split_once(':')?;
        return Some(riftpipe_core::security::crypto::BoardSecret::CreatorBound {
            nonce: hex32(n)?,
            creator: hex32(c)?,
        });
    }
    hex32(&raw).map(riftpipe_core::security::crypto::BoardSecret::Legacy)
}
/// Persist `board` as the board secret (so a reloaded host keeps the same
/// topic + link).
pub(crate) fn persist_board_secret(board: &riftpipe_core::security::crypto::BoardSecret) {
    let encoded = match board {
        riftpipe_core::security::crypto::BoardSecret::Legacy(s) => to_hex(s),
        riftpipe_core::security::crypto::BoardSecret::CreatorBound { nonce, creator } => {
            format!("v2:{}:{}", to_hex(nonce), to_hex(creator))
        }
    };
    crate::security::secrets::set(BOARD_SECRET_KEY, &encoded);
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn hex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// Push one file's new content to peers — mesh if active, else the
/// point-to-point link (no-op if neither is connected). THE app-facing entry:
/// the text / image / LWW channel is chosen by the library's single classification
/// rule (`core::sync::is_text_path` / `is_image_path`), the same one the native CLI and
/// `prime_pair_nontext` use — an app never picks a channel, so it can never diverge
/// from what a UI-less CLI peer does with the same path. `false` when the content won't sync:
/// a `.png` that isn't a decodable PNG within the image caps (kept locally, never sent).
pub fn push(path: &str, bytes: &[u8]) -> bool {
    if riftpipe_core::sync::is_wal_path(path) {
        push_wal_snapshot(path, &String::from_utf8_lossy(bytes));
        return true;
    }
    note_unsent(path);
    if riftpipe_core::sync::is_text_path(path) {
        push_text(path, &String::from_utf8_lossy(bytes));
        true
    } else if riftpipe_core::sync::is_image_path(path) {
        push_image(path, bytes)
    } else {
        push_lww(path, bytes);
        true
    }
}

thread_local! {
    /// `(board, path)` of each local write or delete whose push found no session up (see
    /// [`note_unsent`]); [`apply_unsent`] applies a board's to its Syncer before the session goes live.
    static UNSENT: RefCell<std::collections::HashSet<([u8; 32], String)>> = RefCell::new(Default::default());
}

/// Note `path` on the active board when no session (mesh or link) is up to take its push.
/// Restoring a session's Syncer reads the tree, but a write landing after that read and before
/// the session goes live (e.g. a file the app creates while connecting) would otherwise never
/// reach the Syncer, so peers would never be sent it.
pub(crate) fn note_unsent(path: &str) {
    if crate::network::gossip::is_active() || SYNC.with(|c| c.borrow().is_some()) {
        return;
    }
    let board = crate::storage::opfs::active_board();
    UNSENT.with(|u| u.borrow_mut().insert((board, path.to_string())));
}

/// Apply board `topic`'s noted unsent paths ([`note_unsent`]) to `syncer` as local changes,
/// BEFORE the session that owns it goes live: a file's current bytes, or a delete of a file it
/// still holds. A path the restore already read (written before it) is held and skipped. Done
/// before going live so a peer's merge can't land first: merged against a Syncer that lacks the
/// local write, it would overwrite the file (or bring back a deleted one). Nothing is sent here
/// — the catch-up ships the Syncer's whole state. Loops until no path is left, and returns with
/// none noted, so the caller can go live (synchronously) before any other write is noted.
pub(crate) async fn apply_unsent(topic: [u8; 32], syncer: &mut Syncer, rebirths: &SessionRebirths) {
    let Ok(root) = crate::storage::opfs::board_root(&topic).await else { return };
    loop {
        let mut paths: Vec<String> = UNSENT.with(|u| {
            let mut u = u.borrow_mut();
            let mine = u.iter().filter(|k| k.0 == topic).map(|k| k.1.clone()).collect();
            u.retain(|k| k.0 != topic);
            mine
        });
        if paths.is_empty() {
            return;
        }
        paths.sort();
        for path in paths {
            if riftpipe_core::sync::is_text_path(&path) {
                crate::storage::opfs::restore_text_path(topic, syncer, path, rebirths).await;
                continue;
            }
            crate::storage::opfs::writes_settled(topic, Some(&path)).await;
            let bytes = crate::storage::opfs::read_path_bytes_under(&root, &path).await;
            let exists = bytes.is_some() || crate::storage::opfs::file_exists_in(&root, &path).await;
            let held = syncer.durable(&path).map(|d| d.disk);
            match bytes {
                Some(b) if held != Some(*blake3::hash(&b).as_bytes()) => {
                    if riftpipe_core::sync::is_image_path(&path) {
                        let _ = syncer.local_image(&path, &b);
                    } else {
                        let _ = syncer.local_lww(&path, b.clone(), js_sys::Date::now() as u64);
                    }
                    if let Some(rec) = syncer.durable(&path) {
                        crate::storage::opfs::queue_local_record(topic, &rec, &b);
                    }
                }
                None if !exists
                    && held.is_some()
                    && !syncer.is_tombstoned(&path)
                    && syncer.local_delete(&path).is_some() =>
                {
                    if let Some(rec) = syncer.durable(&path) {
                        crate::storage::opfs::queue_local_delete_record(topic, &rec);
                    }
                }
                _ => {}
            }
        }
    }
}

/// Image-channel push (mesh if active, else link): the changed tiles of a `.png`. `false` if
/// the bytes aren't a decodable PNG: nothing syncs, a warning goes to the console, and merges
/// from peers won't overwrite that file until a decodable version is written again.
/// Crate-internal: callers go through [`push`] so classification stays single-sourced.
pub(crate) fn push_image(path: &str, bytes: &[u8]) -> bool {
    // Each push notes decodability BEFORE landing any write-back (a decodable save after an
    // undecodable one must re-arm writes first).
    match crate::network::gossip::try_push_image(path, bytes) {
        Some(d) => d,
        None => SYNC.with(|c| match c.borrow().as_ref() {
            Some(s) => s.push_image(path, bytes),
            None => {
                let d = riftpipe_core::file_types::binary::image::decode_rgba(bytes).is_some();
                crate::storage::opfs::note_image_decodable(crate::storage::opfs::active_board(), path, d);
                d
            }
        }),
    }
}

/// Text-channel push (mesh if active, else link). Crate-internal: callers go
/// through [`push`] so classification stays single-sourced.
pub(crate) fn push_text(path: &str, content: &str) {
    if crate::network::gossip::try_push_text(path, content) {
        return;
    }
    SYNC.with(|c| {
        if let Some(s) = c.borrow().as_ref() {
            s.push_text(path, content);
        }
    });
}

/// LWW-channel push (mesh if active, else link). Crate-internal: callers go
/// through [`push`] so classification stays single-sourced.
pub(crate) fn push_lww(path: &str, bytes: &[u8]) {
    if crate::network::gossip::try_push_lww(path, bytes) {
        return;
    }
    SYNC.with(|c| {
        if let Some(s) = c.borrow().as_ref() {
            s.push_lww(path, bytes);
        }
    });
}

/// `.wal` snapshot push (mesh if active, else link): the app wrote the log's file —
/// frame its raw lines and sync the new frames. Crate-internal: callers go through [`push`].
pub(crate) fn push_wal_snapshot(path: &str, text: &str) {
    if crate::network::gossip::try_push_wal_snapshot(path, text) {
        return;
    }
    SYNC.with(|c| {
        if let Some(s) = c.borrow().as_ref() {
            s.push_wal_snapshot(path, text);
        }
    });
}

/// Append `payload` to the `.wal` log `path` (see [`crate::storage::file::wal_append`]): framed and
/// sent live when a session is up (`true`), else written to OPFS as a raw line that the
/// next connect frames (`false`).
pub(crate) async fn wal_append(path: String, payload: String) -> Result<bool, JsValue> {
    if !riftpipe_core::sync::is_wal_path(&path) {
        return Err(JsValue::from_str("walAppend: not a .wal path"));
    }
    if path.split('/').any(|c| c.starts_with('.')) {
        return Err(JsValue::from_str("walAppend: dot-paths never sync"));
    }
    if !riftpipe_core::file_types::wal::valid_payload(payload.as_bytes()) {
        return Err(JsValue::from_str("walAppend: a payload is one line of UTF-8, at most 16 KiB"));
    }
    let live = || {
        crate::network::gossip::try_push_wal(&path, &payload)
            .or_else(|| SYNC.with(|c| c.borrow().as_ref().map(|s| s.push_wal(&path, &payload))))
    };
    if let Some(ok) = live() {
        return Ok(ok);
    }
    // Offline: a raw line, read-modify-written under the board's `.wal` lock (a restore or a
    // sync going live may be rewriting this file); re-check liveness once we hold it.
    let topic = crate::storage::opfs::active_board();
    let _wal = crate::storage::opfs::wal_lock(topic).await;
    if let Some(ok) = live() {
        return Ok(ok);
    }
    crate::storage::opfs::writes_settled(topic, Some(&path)).await;
    let mut next = crate::storage::opfs::read_path(&path).await.unwrap_or_default();
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    next.push_str(&riftpipe_core::file_types::wal::raw_line(&payload));
    next.push('\n');
    crate::storage::opfs::write_path(&path, next.as_bytes()).await?;
    dispatch_file_changed(&path);
    Ok(false)
}

/// Observe board `topic`'s `.wal` file `path` (its current `text`) against the live sync for
/// that board — the mesh, else the link — sending any new frames: `(rewrite, the text the file
/// should hold)`, or `None` if no sync is live for the board.
pub(crate) fn observe_wal_live(topic: [u8; 32], path: &str, text: &str) -> Option<(bool, String)> {
    crate::network::gossip::try_observe_wal(topic, path, text).or_else(|| {
        // No link session: nothing to ask the page for (the page may have no board link in its
        // URL, and asking would mint a hosted board's secret).
        if !link_sync_up() || topic != page_board_topic() {
            return None;
        }
        SYNC.with(|c| c.borrow().as_ref().map(|s| s.observe_wal(path, text)))
    })
}

/// Land a merged `.wal` write for board `topic` the way the native driver does: under the
/// board's `.wal` lock, read the file as it is NOW and `observe` it (raw lines appended but
/// not yet framed are framed and sent, not overwritten), then write what that returns —
/// `merged` if there is no file or no live sync. `after` runs once the file has landed.
pub(crate) async fn land_wal_merge(
    topic: [u8; 32],
    path: String,
    merged: Vec<u8>,
    observe: impl FnOnce(&str) -> Option<String>,
    after: impl FnOnce() + 'static,
) {
    let _wal = crate::storage::opfs::wal_lock(topic).await;
    crate::storage::opfs::writes_settled(topic, Some(&path)).await;
    let current = crate::storage::opfs::read_path_in(&topic, &path).await;
    let bytes = current.and_then(|t| observe(&t)).map(String::into_bytes).unwrap_or(merged);
    crate::storage::opfs::queue_merged_file(topic, path.clone(), bytes, after);
    crate::storage::opfs::writes_settled(topic, Some(&path)).await;
}

/// Re-observe board `topic`'s `.wal` `files` (read under the `.wal` lock the caller holds,
/// before its sync went live) against that now-live sync: raw lines appended offline since
/// the restore are framed and sent, and rewritten files land before this returns.
pub(crate) async fn reobserve_wal_files(
    topic: [u8; 32],
    files: Vec<(String, String)>,
    observe: impl Fn(&str, &str) -> Option<(bool, String)>,
) {
    for (path, text) in files {
        if let Some((true, out)) = observe(&path, &text) {
            let p = path.clone();
            crate::storage::opfs::queue_merged_file(topic, path, out.into_bytes(), move || dispatch_file_changed(&p));
        }
    }
    crate::storage::opfs::writes_settled(topic, None).await;
}

fn wal_entry_json(writer: &str, seq: serde_json::Value, payload: &[u8]) -> serde_json::Value {
    serde_json::json!({ "writer": writer, "seq": seq, "payload": String::from_utf8_lossy(payload) })
}

/// The `.wal` log `path`'s entries on board `topic` parsed from OPFS (frames, then raw lines
/// as `writer: "", seq: -1`), as JSON. `"[]"` if the log doesn't exist.
pub(crate) async fn wal_entries_json_in(topic: [u8; 32], path: String) -> String {
    let text = crate::storage::opfs::read_path_bytes_in(&topic, &path)
        .await
        .and_then(|b| String::from_utf8(b).ok())
        .unwrap_or_default();
    let parsed = riftpipe_core::file_types::wal::parse_lines(&text);
    let out: Vec<serde_json::Value> = parsed
        .frames
        .iter()
        .map(|f| wal_entry_json(&f.writer, f.seq.into(), &f.payload))
        .chain(parsed.raw.iter().map(|r| wal_entry_json("", (-1).into(), r.as_bytes())))
        .collect();
    serde_json::to_string(&out).unwrap_or_else(|_| "[]".into())
}

/// The `.wal` log `path`'s entries as JSON (see [`crate::storage::file::wal_entries`]): the live mesh
/// sync's agreed frames when one is up for the active board, else parsed from the OPFS file
/// (frames, then raw lines as `writer: "", seq: -1`).
pub(crate) async fn wal_entries_json(path: String) -> String {
    match crate::network::gossip::try_wal_entries(crate::storage::opfs::active_board(), &path) {
        Some(frames) => {
            let out: Vec<serde_json::Value> = frames
                .iter()
                .map(|f| wal_entry_json(&f.writer, f.seq.into(), &f.payload))
                .collect();
            serde_json::to_string(&out).unwrap_or_else(|_| "[]".into())
        }
        None => wal_entries_json_in(crate::storage::opfs::active_board(), path).await,
    }
}

/// Delete push (mesh if active, else link): tombstone `path` and sync the `Delete`.
/// The caller ([`crate::storage::file::delete_file`]) has already removed the file.
pub(crate) fn delete(path: &str) {
    note_unsent(path);
    if crate::network::gossip::try_push_delete(path) {
        return;
    }
    SYNC.with(|c| {
        if let Some(s) = c.borrow().as_ref() {
            s.push_delete(path);
        }
    });
}

/// Whether the live sync for the active board holds a tombstone for `path` (`None` if no session
/// is up — then the durable record decides, see [`crate::storage::file::is_deleted`]).
pub(crate) fn is_tombstoned(path: &str) -> Option<bool> {
    let topic = crate::storage::opfs::active_board();
    if let Some(t) = crate::network::gossip::try_is_tombstoned(topic, path) {
        return Some(t);
    }
    if !link_sync_up() || topic != page_board_topic() {
        return None;
    }
    SYNC.with(|c| c.borrow().as_ref().map(|s| s.syncer.borrow().is_tombstoned(path)))
}

/// Whether a signaling-link session ([`connect_and_sync`]) is up.
pub(crate) fn link_sync_up() -> bool {
    SYNC.with(|c| c.borrow().is_some())
}

/// Retry the checked observation if a save straddled pair activation.
pub(crate) async fn try_observe_pair_save(board: [u8; 32], path: String) -> Option<Result<(), JsValue>> {
    try_observe_pair_text(board, path, &[25, 100]).await
}

/// Never replay bytes captured before the board lock.
async fn try_observe_pair_text(
    board: [u8; 32], path: String, retry_delays_ms: &[u32],
) -> Option<Result<(), JsValue>> {
    let (syncer, outbound) = SYNC.with(|c| {
        let active = c.borrow();
        let session = active.as_ref().filter(|s| s.board == Some(board))?;
        Some((session.syncer.clone(), session.outbound.clone()))
    })?;
    let activation = crate::storage::opfs::active_board_activation();
    if activation.topic != board { return Some(Ok(())); }
    let device = load_or_create_device().id();
    let mut retry_delays = retry_delays_ms.iter().copied();
    loop {
        if !is_live_pair(activation, &syncer) { return Some(Ok(())); }
        let result = crate::sync::recovery::with_recovery_lock(board, {
            let (path, syncer, outbound) = (path.clone(), syncer.clone(), outbound.clone());
            move |lock| async move {
                if !is_live_pair(activation, &syncer) { return Ok(()); }
                lock.require_unreserved_text(device, &path).await?;
                let checkout = crate::storage::opfs::read_text_path_checked(&board, &path).await;
                if !is_live_pair(activation, &syncer) { return Ok(()); }
                let message = match checkout {
                    Lookup::Found(text) => syncer.borrow_mut().local_text(&path, &text),
                    Lookup::Missing => syncer.borrow_mut().local_delete(&path),
                    Lookup::Unreadable(e) => return Err(JsValue::from_str(&e)),
                };
                if let Some(bytes) = message.and_then(|msg| postcard::to_allocvec(&msg).ok()) {
                    let _ = outbound.unbounded_send(bytes);
                }
                Ok(())
            }
        }).await;
        if result.is_ok() || !is_live_pair(activation, &syncer) { return Some(Ok(())); }
        let Some(delay_ms) = retry_delays.next() else { return Some(result); };
        // Release the board lock between attempts. The next attempt reads the
        // current path again, without carrying a snapshot across the delay.
        gloo_timers::future::TimeoutFuture::new(delay_ms).await;
    }
}

fn is_live_pair(activation: crate::storage::opfs::BoardActivation, syncer: &Rc<RefCell<Syncer>>) -> bool {
    crate::storage::opfs::active_board_activation() == activation && SYNC.with(|c| {
        c.borrow().as_ref().is_some_and(|s| Rc::ptr_eq(&s.syncer, syncer))
    })
}

/// 64 random bits from two `Math.random` draws (32 bits each). Session agents use it: they
/// are also WAL writer ids, which stay in a log forever, so two sessions colliding (an
/// accidental equivocation) must be negligible.
pub(crate) fn random_u64() -> u64 {
    let half = || (js_sys::Math::random() * 4_294_967_296.0) as u64;
    (half() << 32) | half()
}

/// A unique per-peer agent id (a shared id would corrupt the CRDT).
/// 64-bit (see [`random_u64`]).
fn make_agent() -> String {
    format!("p{:016x}", random_u64())
}

/// Syncs a file tree over *either* transport. Local pushes are serialized to
/// an outbound channel that a transport-specific send loop drains; a recv loop
/// applies remote messages and fires `on_merged(change)` (the app writes/removes OPFS
/// + refreshes; a test captures bytes). Same protocol regardless of transport.
pub struct TreeSync {
    outbound: UnboundedSender<Vec<u8>>,
    syncer: Rc<RefCell<Syncer>>,
    board: Option<[u8; 32]>,
    /// Lands a local stale image re-save's merged bytes (as a merge would).
    on_merged: OnChange,
}

impl TreeSync {
    /// Over a WebRTC link.
    pub fn new(link: WebrtcLink, on_merged: OnChange) -> TreeSync {
        Self::webrtc(link, Syncer::new(make_agent()), on_merged, None)
    }

    fn webrtc(link: WebrtcLink, syncer: Syncer, on_merged: OnChange, board: Option<[u8; 32]>) -> TreeSync {
        let syncer = Rc::new(RefCell::new(syncer));
        let keep = on_merged.clone();
        let (outbound, mut rx) = unbounded::<Vec<u8>>();
        let sender = link.sender();
        wasm_bindgen_futures::spawn_local(async move {
            while let Some(bytes) = rx.next().await {
                let _ = sender.send(&bytes);
            }
        });
        let sy = syncer.clone();
        let ob = outbound.clone();
        wasm_bindgen_futures::spawn_local(async move {
            let mut link = link;
            while let Some(bytes) = link.recv().await {
                let Ok(msg) = postcard::from_bytes(&bytes) else { continue; };
                if let Some(board) = board {
                    if let Err(e) = Self::apply_board_inbound(board, &sy, msg, &on_merged, &ob).await {
                        web_sys::console::warn_1(&e);
                    }
                } else {
                    Self::apply_inbound(&sy, msg, &on_merged, &ob);
                }
            }
        });
        Self::greet(&syncer, &outbound);
        TreeSync { outbound, syncer, board, on_merged: keep }
    }

    async fn prime_pair(board: [u8; 32]) {
        match crate::storage::opfs::recovery_text_paths(board).await {
            Ok(paths) => for path in paths {
                let Some(result) = try_observe_pair_text(board, path, &[]).await else { return };
                if let Err(e) = result { web_sys::console::warn_1(&e); }
            },
            Err(e) => web_sys::console::warn_1(&e),
        }
        crate::storage::opfs::prime_pair_nontext(board).await;
    }

    /// Over a relay-brokered iroh link (no signaling server, no host).
    pub fn over_iroh(
        link: crate::network::iroh_link::IrohLink,
        on_merged: OnChange,
    ) -> TreeSync {
        let syncer = Rc::new(RefCell::new(Syncer::new(make_agent())));
        let keep = on_merged.clone();
        let (outbound, mut rx) = unbounded::<Vec<u8>>();
        let (mut sink, mut source) = link.into_halves();
        wasm_bindgen_futures::spawn_local(async move {
            while let Some(bytes) = rx.next().await {
                let _ = sink.send(&bytes).await;
            }
        });
        let sy = syncer.clone();
        let ob = outbound.clone();
        wasm_bindgen_futures::spawn_local(async move {
            while let Some(bytes) = source.recv().await {
                if let Ok(msg) = postcard::from_bytes(&bytes) {
                    Self::apply_inbound(&sy, msg, &on_merged, &ob);
                }
            }
        });
        Self::greet(&syncer, &outbound);
        TreeSync { outbound, syncer, board: None, on_merged: keep }
    }

    /// Send the connect handshake — advertises our version vectors so the peer
    /// replies with anything we lack. On iroh this first frame also opens the
    /// bi-stream (it replaces the old empty-frame kick).
    fn greet(syncer: &Rc<RefCell<Syncer>>, outbound: &UnboundedSender<Vec<u8>>) {
        if let Ok(bytes) = postcard::to_allocvec(&syncer.borrow().hello()) {
            let _ = outbound.unbounded_send(bytes);
        }
    }

    fn apply_inbound(syncer: &RefCell<Syncer>, msg: SyncMsg, on_merged: &OnChange, outbound: &UnboundedSender<Vec<u8>>) {
        let applied = syncer.borrow_mut().receive(msg);
        Self::deliver(applied, on_merged, outbound);
    }

    async fn apply_board_inbound(
        board: [u8; 32], syncer: &Rc<RefCell<Syncer>>, msg: SyncMsg, on_merged: &OnChange, outbound: &UnboundedSender<Vec<u8>>,
    ) -> Result<(), JsValue> {
        let Some(path) = msg.path().filter(|p| crate::storage::opfs::addresses_text(p)).map(str::to_owned) else {
            Self::apply_inbound(syncer, msg, on_merged, outbound);
            return Ok(());
        };
        if msg.is_read_request() {
            Self::apply_inbound(syncer, msg, on_merged, outbound);
            return Ok(());
        }
        if !matches!(msg, SyncMsg::TextDelta { .. } | SyncMsg::Delete { .. } | SyncMsg::Restore { .. }) {
            return Ok(());
        }
        let device = load_or_create_device().id();
        let live = syncer.clone();
        let applied = crate::sync::recovery::with_recovery_lock(board, move |lock| async move {
            lock.require_unreserved_text(device, &path).await?;
            let (writer, cached) = {
                let sy = live.borrow();
                (sy.agent().to_owned(), sy.durable(&path))
            };
            let (mut scratch, before) = pair_text_base(board, &path, writer, cached).await?;
            if scratch.durable(&path) == live.borrow().durable(&path) {
                scratch.copy_text_resync(&path, &live.borrow());
            }
            let applied = scratch.receive(msg);
            if let Some(change) = &applied.change {
                crate::storage::opfs::install_pair_text(&lock, board, change, &before).await?;
            }
            // Only install the pair's in-memory tip after the checked file
            // projection. This transport does not own the mesh's causal records.
            let mut sy = live.borrow_mut();
            if let Some(record) = scratch.durable(&path) {
                sy.import_committed_text(&record).map_err(JsValue::from_str)?;
            }
            sy.copy_text_resync(&path, &scratch);
            Ok(applied)
        }).await?;
        Self::deliver(applied, on_merged, outbound);
        Ok(())
    }

    fn deliver(applied: riftpipe_core::sync::Applied, on_merged: &OnChange, outbound: &UnboundedSender<Vec<u8>>) {
        if let Some(change) = applied.change { on_merged(change); }
        for reply in applied.replies {
            if let Ok(bytes) = postcard::to_allocvec(&reply) {
                let _ = outbound.unbounded_send(bytes);
            }
        }
    }

    pub fn push_text(&self, path: &str, content: &str) {
        if let Some(msg) = self.syncer.borrow_mut().local_text(path, content) {
            self.send(&msg);
        }
    }

    pub fn push_lww(&self, path: &str, bytes: &[u8]) {
        let now = js_sys::Date::now() as u64;
        let msg = self.syncer.borrow_mut().local_lww(path, bytes.to_vec(), now);
        self.send(&msg);
    }

    /// A local `.png` write: send its changed tiles (and write the merge back over a stale
    /// copy). `false` if the bytes aren't a decodable PNG.
    pub fn push_image(&self, path: &str, bytes: &[u8]) -> bool {
        let out = self.syncer.borrow_mut().local_image_outcome(path, bytes);
        crate::storage::opfs::note_image_decodable(crate::storage::opfs::active_board(), path, !out.undecodable);
        for msg in &out.msgs {
            self.send(msg);
        }
        if let Some(merged) = out.write_back {
            (self.on_merged)(Change::Write { path: path.to_string(), bytes: merged });
        }
        !out.undecodable
    }

    pub fn push_delete(&self, path: &str) {
        let msg = self.syncer.borrow_mut().local_delete(path);
        if let Some(msg) = msg {
            self.send(&msg);
        }
    }

    /// Append `payload` to the `.wal` log `path` as one frame; send it and rewrite the file
    /// from the frames. `false` if it isn't a valid append.
    pub fn push_wal(&self, path: &str, payload: &str) -> bool {
        let msg = self.syncer.borrow_mut().local_wal(path, &[payload]);
        let Some(msg) = msg else { return false };
        self.send(&msg);
        let text = self.syncer.borrow().wal_text(path).unwrap_or_default();
        self.queue_wal_file(path, text);
        true
    }

    /// The app wrote the `.wal` file `path` as `text`: frame its raw lines, rewrite the file
    /// if that changed it, and send any new frames.
    pub fn push_wal_snapshot(&self, path: &str, text: &str) {
        let (rewrite, out) = self.observe_wal(path, text);
        if rewrite {
            self.queue_wal_file(path, out);
        }
    }

    /// Observe `.wal` file `path`'s current `text`: send any new frames and return
    /// `(rewrite, the text the file should hold)`.
    pub fn observe_wal(&self, path: &str, text: &str) -> (bool, String) {
        let obs = self.syncer.borrow_mut().wal_observe(path, text);
        if let Some(msg) = obs.msg {
            self.send(&msg);
        }
        (obs.rewrite, obs.text)
    }

    fn queue_wal_file(&self, path: &str, text: String) {
        let p = path.to_string();
        crate::storage::opfs::queue_merged_file(crate::storage::opfs::active_board(), path.into(), text.into_bytes(), move || {
            dispatch_file_changed(&p)
        });
    }

    fn send(&self, msg: &SyncMsg) {
        if let Ok(bytes) = postcard::to_allocvec(msg) {
            let _ = self.outbound.unbounded_send(bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wasm_bindgen_test::*;

    /// A persisted iroh identity is stable across "reloads" (a second call reads the
    /// stored key), so a host's shareable ticket survives a page reload. No network.
    #[wasm_bindgen_test]
    fn persisted_iroh_identity_is_stable() {
        crate::security::secrets::remove("riftpipe:iroh_sk");
        let id1 = crate::sync::tree_sync::load_or_create_secret_key().public();
        let id2 = crate::sync::tree_sync::load_or_create_secret_key().public();
        assert_eq!(id1, id2, "second call returns the persisted identity");
    }

    #[wasm_bindgen_test]
    async fn recovery_web_review_pair_seeds_before_admitting_text() {
        use crate::storage::opfs;
        let topic = riftpipe_core::security::crypto::generate_secret();
        let path = "card.md";
        let mut peer = Syncer::new("z-peer");
        peer.local_text(path, "x\n").unwrap();
        opfs::write_text_path_checked(&topic, path, "x\n").await.unwrap();
        peer.local_text(path, "x\nteammate\n").unwrap();
        let incoming = peer.current_path_reply(path).into_iter().find(|msg| matches!(msg, SyncMsg::TextDelta { .. })).unwrap();
        let incoming = postcard::to_allocvec(&incoming).unwrap();
        let pair = Rc::new(RefCell::new(Syncer::new("a-pair")));
        let land: OnChange = Rc::new(|_| {});
        let (out, mut sent) = unbounded();
        opfs::inject_recovery_io(topic, path, opfs::RecoveryIo::WriteText);
        assert!(TreeSync::apply_board_inbound(topic, &pair, postcard::from_bytes(&incoming).unwrap(), &land, &out).await.is_err());
        assert!(pair.borrow().durable(path).is_none(), "a failed checked write must not advance the pair tip");
        use futures_util::FutureExt;
        assert!(sent.next().now_or_never().is_none(), "no replies to a failed checked write");
        TreeSync::apply_board_inbound(topic, &pair, postcard::from_bytes(&incoming).unwrap(), &land, &out).await.unwrap();
        assert_eq!(opfs::read_text_path_checked(&topic, path).await, Lookup::Found("x\nteammate\n".into()),
            "pair admission before priming must not lose the teammate's text");
    }

    #[wasm_bindgen_test]
    async fn recovery_web_review_pair_without_record_uses_ordinary_origin_order() {
        use crate::storage::opfs;
        for (local, remote) in [("pair-z", "pair-a"), ("pair-a", "pair-z")] {
            let topic = riftpipe_core::security::crypto::generate_secret();
            let path = "card.md";
            opfs::write_text_path_checked(&topic, path, "x\n").await.unwrap();
            assert_eq!(opfs::read_record_checked(&topic, path).await, Lookup::Missing);
            let mut peer = Syncer::new(remote);
            peer.local_text(path, "x\n").unwrap();
            peer.local_text(path, "x\nteammate\n").unwrap();
            let incoming = peer.current_path_reply(path).into_iter().find(|msg| matches!(msg, SyncMsg::TextDelta { .. })).unwrap();
            let bytes = postcard::to_allocvec(&incoming).unwrap();

            // origin/HEAD (3925e4a5): prime_all -> push -> push_text seeds
            // via local_text, then apply_inbound receives on that Syncer.
            let mut ordinary = Syncer::new(local);
            ordinary.local_text(path, "x\n").unwrap();
            ordinary.receive(postcard::from_bytes(&bytes).unwrap());
            let Some(Change::Write { bytes: expected, .. }) = ordinary.current_path_write(path).change else { panic!("ordinary text checkout") };

            let pair = Rc::new(RefCell::new(Syncer::new(local)));
            let (out, _) = unbounded();
            let notify: OnChange = Rc::new(|_| {});
            TreeSync::apply_board_inbound(topic, &pair, incoming, &notify, &out).await.unwrap();
            assert_eq!(opfs::read_text_path_checked(&topic, path).await, Lookup::Found(String::from_utf8(expected).unwrap()));
            assert_eq!(pair.borrow().durable(path), ordinary.durable(path));
            assert_eq!(opfs::read_record_checked(&topic, path).await, Lookup::Missing,
                "ordinary pair projection must not create a mesh record");
        }
    }

    #[wasm_bindgen_test]
    async fn recovery_web_pair_reconnect_does_not_reauthor_a_sent_append() {
        use crate::storage::opfs;
        let topic = riftpipe_core::security::crypto::generate_secret();
        let path = "card.md";
        let mut peer = Syncer::new("z-peer");
        peer.local_text(path, "x\n").unwrap();
        let before_append = peer.durable(path).unwrap();
        opfs::write_record_checked(&topic, &before_append).await.unwrap();
        let mut pair = Syncer::new("old-pair");
        pair.import_committed_text(&before_append).unwrap();
        peer.receive(pair.local_text(path, "x\nappend\n").unwrap());
        opfs::write_text_path_checked(&topic, path, "x\nappend\n").await.unwrap();

        let (reconnect, _) = pair_text_base(topic, path, "a-reconnect".into(), None).await.unwrap();
        for msg in reconnect.current_path_reply(path) {
            peer.receive(msg);
        }
        let Some(Change::Write { bytes, .. }) = peer.current_path_write(path).change else { panic!("peer lost the card") };
        assert_eq!(String::from_utf8(bytes).unwrap(), "x\nappend\n",
            "a reconnect must not re-author an already delivered append against a stale .rec");
    }

    #[wasm_bindgen_test]
    async fn recovery_web_pair_does_not_replace_a_sibling_recreation_record() {
        use crate::storage::opfs;
        let topic = riftpipe_core::security::crypto::generate_secret();
        let path = "card.md";
        let mut peer = Syncer::new("peer");
        peer.local_text(path, "x\n").unwrap();
        let mut pair = Syncer::new("pair");
        pair.import_committed_text(&peer.durable(path).unwrap()).unwrap();
        let mut sibling = Syncer::new("sibling");
        sibling.local_text(path, "x\n").unwrap();
        sibling.local_delete(path).unwrap();
        sibling.local_text(path, "x\n").unwrap();
        let recreated = sibling.durable(path).unwrap();
        assert_ne!(pair.durable(path), Some(recreated.clone()));
        opfs::write_record_checked(&topic, &recreated).await.unwrap();
        opfs::write_text_path_checked(&topic, path, "x\n").await.unwrap();
        let incoming = peer.local_text(path, "x\nold-pair edit\n").unwrap();
        let (out, _) = unbounded();
        let notify: OnChange = Rc::new(|_| {});
        TreeSync::apply_board_inbound(topic, &Rc::new(RefCell::new(pair)), incoming, &notify, &out).await.unwrap();
        assert_eq!(opfs::read_record_checked(&topic, path).await, Lookup::Found(recreated),
            "a pair projection must not replace the sibling's mesh history");
    }

    #[wasm_bindgen_test]
    async fn recovery_web_pair_primes_a_save_made_after_startup_read() {
        use crate::{storage::opfs, sync::recovery::with_recovery_lock};
        use futures_util::FutureExt;
        crate::network::gossip::clear_active();
        let previous = SYNC.with(|c| c.borrow_mut().take());
        for (straddles_activation, fail_post_save_read) in [(false, false), (true, false), (true, true)] {
            let topic = riftpipe_core::security::crypto::generate_secret();
            let path = "card.md";
            let saved_text = "old\nsaved during startup\n";
            opfs::set_active_board(topic);
            let mut seeded = Syncer::new("pair");
            let mut peer = Syncer::new("peer");
            if !fail_post_save_read {
                opfs::write_text_path_checked(&topic, path, "old\n").await.unwrap();
                peer.receive(seeded.local_text(path, "old\n").unwrap());
            }
            let (outbound, mut sent) = unbounded();
            let pair = TreeSync {
                outbound,
                board: Some(topic),
                syncer: Rc::new(RefCell::new(seeded)),
                on_merged: Rc::new(|_| {}),
            };
            let mut save = Box::pin(crate::storage::file::write_file(path.into(), saved_text.into()));
            if fail_post_save_read {
                let (save, inject) = with_recovery_lock(topic, move |_| async move {
                    // Queue the offline save, then the fault, before either can acquire
                    // the lock. Priming the live pair sees an empty checkout.
                    assert!(futures_util::poll!(&mut save).is_pending());
                    let mut inject = Box::pin(with_recovery_lock(topic, move |_| async move {
                        assert_eq!(opfs::read_text_path_checked(&topic, path).await, Lookup::Found(saved_text.into()));
                        opfs::inject_recovery_io(topic, path, opfs::RecoveryIo::ReadText);
                        Ok(())
                    }));
                    assert!(futures_util::poll!(&mut inject).is_pending());
                    SYNC.with(|c| *c.borrow_mut() = Some(pair));
                    TreeSync::prime_pair(topic).await;
                    Ok((save, inject))
                }).await.unwrap();
                let (saved, injected) = futures_util::join!(save, inject);
                saved.unwrap();
                injected.unwrap();
                // The checkout is present and the post-save observation consumed the fault.
                assert_eq!(opfs::read_text_path_checked(&topic, path).await, Lookup::Found(saved_text.into()));
            } else if straddles_activation {
                // The save chose the offline lane; the connection becomes live
                // before it returns. Do not give it a second chance by priming.
                assert!(futures_util::poll!(&mut save).is_pending());
                SYNC.with(|c| *c.borrow_mut() = Some(pair));
                save.await.unwrap();
            } else {
                save.await.unwrap();
                SYNC.with(|c| *c.borrow_mut() = Some(pair));
                TreeSync::prime_pair(topic).await;
            }
            SYNC.with(|c| c.borrow_mut().take());
            while let Some(Some(bytes)) = sent.next().now_or_never() {
                peer.receive(postcard::from_bytes::<SyncMsg>(&bytes).unwrap());
            }
            let visible = match peer.current_path_write(path).change {
                Some(Change::Write { bytes, .. }) => Some(String::from_utf8(bytes).unwrap()),
                other => { assert!(other.is_none()); None }
            };
            assert_eq!(visible.as_deref(), Some(saved_text),
                "pair startup must publish the committed save (activation race: {straddles_activation}, failed post-save read: {fail_post_save_read})");
        }
        SYNC.with(|c| *c.borrow_mut() = previous);
    }

    #[wasm_bindgen_test]
    async fn recovery_web_pair_priming_skips_blocked_text_without_retry() {
        use crate::storage::opfs;
        use futures_util::FutureExt;

        crate::network::gossip::clear_active();
        let topic = riftpipe_core::security::crypto::generate_secret();
        opfs::set_active_board(topic);
        opfs::write_text_path_checked(&topic, "a-blocked.md", "blocked").await.unwrap();
        opfs::write_text_path_checked(&topic, "b-next.md", "next").await.unwrap();
        let root = opfs::board_root(&topic).await.unwrap();
        opfs::write_bytes(&root, "next.bin", b"nontext").await.unwrap();

        let (outbound, mut sent) = unbounded();
        let pair = TreeSync {
            outbound,
            board: Some(topic),
            syncer: Rc::new(RefCell::new(Syncer::new("pair"))),
            on_merged: Rc::new(|_| {}),
        };
        let previous = SYNC.with(|c| c.borrow_mut().replace(pair));
        // A retry would succeed and send a-blocked.md before priming the other files.
        opfs::inject_recovery_io(topic, "a-blocked.md", opfs::RecoveryIo::ReadText);
        TreeSync::prime_pair(topic).await;
        SYNC.with(|c| *c.borrow_mut() = previous);

        let mut paths = Vec::new();
        while let Some(Some(bytes)) = sent.next().now_or_never() {
            let msg: SyncMsg = postcard::from_bytes(&bytes).unwrap();
            paths.push(msg.path().unwrap().to_owned());
        }
        assert_eq!(paths, ["b-next.md", "next.bin"],
            "priming must continue to the next text and non-text paths without retrying the blocked path");
    }

    #[wasm_bindgen_test]
    fn recovery_web_pair_observation_ends_on_board_switch() {
        use crate::storage::opfs;

        let topic = riftpipe_core::security::crypto::generate_secret();
        opfs::set_active_board(topic);
        let (outbound, _) = unbounded();
        let syncer = Rc::new(RefCell::new(Syncer::new("pair")));
        let pair = TreeSync {
            outbound,
            board: Some(topic),
            syncer: syncer.clone(),
            on_merged: Rc::new(|_| {}),
        };
        let previous = SYNC.with(|c| c.borrow_mut().replace(pair));
        let activation = opfs::active_board_activation();
        assert!(is_live_pair(activation, &syncer));
        opfs::set_active_board(riftpipe_core::security::crypto::generate_secret());
        opfs::set_active_board(topic);
        let old_is_live = is_live_pair(activation, &syncer);
        let resumed_is_live = is_live_pair(opfs::active_board_activation(), &syncer);
        SYNC.with(|c| *c.borrow_mut() = previous);

        assert!(!old_is_live, "returning to a board must not revive an old retry");
        assert!(resumed_is_live, "a fresh observation can use the active board");
    }

    /// The legacy-root decision: adopt only where no other device's claim was
    /// ever seen; otherwise quarantine.
    #[wasm_bindgen_test]
    fn legacy_root_goes_only_where_it_is_safe() {
        let (me, other, hosted, opening) = ([1; 32], [2; 32], [3; 32], [4; 32]);
        assert_eq!(decide_legacy_root(Some(hosted), None, me, opening), LegacyRoot::Adopt(hosted));
        assert_eq!(decide_legacy_root(Some(hosted), Some(Some(me)), me, opening), LegacyRoot::Adopt(hosted));
        assert_eq!(decide_legacy_root(Some(hosted), Some(Some(other)), me, opening), LegacyRoot::Quarantine,
            "a foreign founder's claim was seen: never into our (unclaimed) hosted board");
        assert_eq!(decide_legacy_root(Some(hosted), Some(None), me, opening), LegacyRoot::Quarantine);
        assert_eq!(decide_legacy_root(None, None, me, opening), LegacyRoot::Adopt(opening), "all open content");
        assert_eq!(decide_legacy_root(None, Some(Some(me)), me, opening), LegacyRoot::Quarantine,
            "joining another board: our claimed content must not go there");
        assert_eq!(decide_legacy_root(None, Some(Some(other)), me, opening), LegacyRoot::Quarantine);
    }

    /// Decided once: the stored answer wins over whatever the state is later
    /// (e.g. a hosted secret minted after the first visit).
    #[wasm_bindgen_test]
    fn legacy_root_decision_is_sticky() {
        let store = web_sys::window().unwrap().local_storage().unwrap().unwrap();
        let prior = store.get_item(LEGACY_ROOT_DECISION_KEY).unwrap();
        store.set_item(LEGACY_ROOT_DECISION_KEY, "quarantine").unwrap();
        assert_eq!(legacy_root_decision(&[9; 32]), LegacyRoot::Quarantine);
        let b = [7u8; 32];
        store.set_item(LEGACY_ROOT_DECISION_KEY, &format!("board:{}", to_hex(&b))).unwrap();
        assert_eq!(legacy_root_decision(&[9; 32]), LegacyRoot::Adopt(b));
        match prior {
            Some(p) => store.set_item(LEGACY_ROOT_DECISION_KEY, &p).unwrap(),
            None => store.remove_item(LEGACY_ROOT_DECISION_KEY).unwrap(),
        }
    }

    /// Session agents (the WAL writer ids, which stay in a log forever) are 64-bit random.
    #[wasm_bindgen_test]
    fn session_agents_are_64_bit() {
        for (a, prefix) in [(make_agent(), 'p'), (crate::network::gossip::gossip_agent(), 'g')] {
            assert_eq!(a.len(), 17, "{a}");
            assert!(a.starts_with(prefix) && a[1..].bytes().all(|b| b.is_ascii_hexdigit()), "{a}");
        }
        let device = load_or_create_device();
        let a = crate::network::gossip::device_gossip_agent(&device);
        assert_eq!(a.len(), 34, "{a}");
        let tag = riftpipe_core::security::provenance::device_tag(&device.id());
        assert_eq!(riftpipe_core::security::provenance::agent_tag(&a), Some(tag.as_str()), "{a}");
    }

    /// Offline (no mesh, no link) `walAppend` writes an escaped raw line to OPFS and resolves
    /// `false`; `walEntries` lists it as `writer: "", seq: -1`. Bad input is refused.
    #[wasm_bindgen_test]
    async fn offline_wal_append_writes_raw_lines_and_lists_them() {
        crate::network::gossip::clear_active();
        crate::storage::opfs::set_active_board(riftpipe_core::security::crypto::generate_secret());
        assert!(!wal_append("v.wal".into(), "@a".into()).await.unwrap());
        assert_eq!(crate::storage::opfs::read_path("v.wal").await.as_deref(), Some("\\@a\n"));
        let entries: serde_json::Value = serde_json::from_str(&wal_entries_json("v.wal".into()).await).unwrap();
        assert_eq!(entries, serde_json::json!([{ "writer": "", "seq": -1, "payload": "@a" }]));
        assert!(wal_append("v.md".into(), "x".into()).await.is_err());
        assert!(wal_append("v.wal".into(), "a\nb".into()).await.is_err());
        assert!(wal_append(".x/v.wal".into(), "a".into()).await.is_err());
    }

    /// A merged `.wal` write lands read-then-observe: a raw line appended offline (and not
    /// framed yet) survives the merge, is framed, and is sent — not overwritten.
    #[wasm_bindgen_test]
    async fn wal_merge_keeps_an_offline_raw_append() {
        crate::network::gossip::clear_active();
        let topic = riftpipe_core::security::crypto::generate_secret();
        crate::storage::opfs::set_active_board(topic);
        assert!(!wal_append("v.wal".into(), "y".into()).await.unwrap());

        let mut remote = Syncer::new("r");
        let m = remote.local_wal("v.wal", &["x"]).unwrap();
        let me = RefCell::new(Syncer::new("me"));
        let Some(Change::Write { bytes, .. }) = me.borrow_mut().receive(m).change else {
            panic!("a remote frame is a merged write")
        };
        let sent = RefCell::new(Vec::new());
        let observe = |t: &str| {
            let obs = me.borrow_mut().wal_observe("v.wal", t);
            sent.borrow_mut().extend(obs.msg);
            Some(obs.text)
        };
        land_wal_merge(topic, "v.wal".into(), bytes, observe, || {}).await;

        let text = crate::storage::opfs::read_path("v.wal").await.unwrap_or_default();
        assert_eq!(text.lines().filter(|l| l.starts_with('@')).count(), 2, "{text:?}");
        assert!(text.lines().any(|l| l.ends_with(" x")) && text.lines().any(|l| l.ends_with(" y")), "{text:?}");
        let sent_y = sent.borrow().iter().any(|m| match m {
            SyncMsg::WalFrames { frames, .. } => frames.iter().any(|f| f.payload == b"y"),
            _ => false,
        });
        assert!(sent_y, "the offline append is framed and sent");
    }

    /// Going live re-observes the board's `.wal` files: an append made offline after the
    /// restore read them is framed (and the file rewritten) instead of hidden from the view.
    #[wasm_bindgen_test]
    async fn going_live_frames_an_append_made_after_restore() {
        crate::network::gossip::clear_active();
        let topic = riftpipe_core::security::crypto::generate_secret();
        crate::storage::opfs::set_active_board(topic);
        let sy = RefCell::new(crate::storage::opfs::restore_syncer(topic, "me".into()).await);
        assert!(!wal_append("v.wal".into(), "late".into()).await.unwrap());

        let lock = crate::storage::opfs::wal_lock(topic).await;
        let files = crate::storage::opfs::wal_files(topic).await;
        reobserve_wal_files(topic, files, |p, t| {
            let obs = sy.borrow_mut().wal_observe(p, t);
            Some((obs.rewrite, obs.text))
        })
        .await;
        drop(lock);

        assert_eq!(sy.borrow().wal_entries("v.wal").len(), 1);
        let text = crate::storage::opfs::read_path("v.wal").await.unwrap_or_default();
        assert!(text.starts_with("@me 0 - late"), "{text:?}");
    }

    /// A file written and one deleted while connecting — after the restore read the tree, before
    /// the session went live — reach the session's Syncer once it is up; a file the restore
    /// already read is left as is.
    #[wasm_bindgen_test]
    async fn going_live_pushes_writes_and_deletes_made_after_restore() {
        use crate::network::gossip::{clear_active, gossip_agent, set_active, try_held_disk, try_is_tombstoned, Auth, GossipTreeSync, Mesh};
        let secret = riftpipe_core::security::crypto::generate_secret();
        let board = riftpipe_core::security::crypto::BoardSecret::Legacy(secret);
        let topic = board.topic();
        clear_active();
        crate::storage::opfs::set_active_board(topic);
        crate::storage::file::write_file("p/kept.md".into(), "# kept\n".into()).await.unwrap();
        crate::storage::file::write_file("p/gone.md".into(), "# gone\n".into()).await.unwrap();
        let rebirths = SessionRebirths::default();
        let mut syncer = crate::storage::opfs::restore_syncer_with_rebirths(topic, gossip_agent(), &rebirths).await;
        // Connecting: the restore has read the tree, no session is up yet.
        crate::storage::file::write_file("p/board.md".into(), "# Late\n\n- Todo\n".into()).await.unwrap();
        assert!(crate::storage::file::delete_file("p/gone.md".into()).await.unwrap());
        assert!(syncer.durable("p/board.md").is_none(), "the restored Syncer lacks the late file");
        let mesh = Mesh::join(iroh::SecretKey::generate(), board, None).await.expect("mesh");
        let device = load_or_create_device();
        apply_unsent(topic, &mut syncer, &rebirths).await;
        set_active(GossipTreeSync::with_rebirths(mesh, syncer, Rc::new(|_| {}), Auth::load(device, riftpipe_core::security::identity::BoardBinding::legacy(topic)), rebirths));
        let late = try_held_disk(topic, "p/board.md");
        let kept = try_held_disk(topic, "p/kept.md");
        let gone = try_is_tombstoned(topic, "p/gone.md");
        clear_active();
        assert_eq!(late, Some(Some(*blake3::hash(b"# Late\n\n- Todo\n").as_bytes())), "the session holds the late file");
        assert_eq!(kept, Some(Some(*blake3::hash(b"# kept\n").as_bytes())), "the restored file is unchanged");
        assert_eq!(gone, Some(true), "the late delete reached the session");
    }

    /// The race going live guards against: a peer's merge for a path written (or deleted) while
    /// connecting lands right as the session starts. The unsent write and delete are already
    /// local changes in the Syncer, so an older remote row doesn't overwrite the write, and the
    /// delete is a tombstone the catch-up ships (it is not silently dropped).
    #[wasm_bindgen_test]
    async fn going_live_keeps_unsent_changes_when_a_merge_lands_first() {
        crate::network::gossip::clear_active();
        let topic = riftpipe_core::security::crypto::generate_secret();
        crate::storage::opfs::set_active_board(topic);
        let row = "p/tickets/tk_1/row.toml";
        crate::storage::file::write_file(row.into(), "column = \"Todo\"\n".into()).await.unwrap();
        crate::storage::file::write_file("p/gone.json".into(), "{}".into()).await.unwrap();
        let mut syncer = crate::storage::opfs::restore_syncer(topic, "me".into()).await;
        // A peer moves the card (stamped after our restore, before our own late move).
        let mut remote = Syncer::new("r");
        let remote_row = remote.local_lww(row, b"column = \"Doing\"\n".to_vec(), js_sys::Date::now() as u64);
        gloo_timers::future::TimeoutFuture::new(5).await;
        // Connecting: this device moves the card and deletes a file; no session is up yet.
        crate::storage::file::write_file(row.into(), "column = \"Done\"\n".into()).await.unwrap();
        assert!(crate::storage::file::delete_file("p/gone.json".into()).await.unwrap());
        apply_unsent(topic, &mut syncer, &SessionRebirths::default()).await;
        assert!(UNSENT.with(|u| u.borrow().iter().all(|k| k.0 != topic)), "nothing is left unsent");

        // The peer's merge lands first.
        let merged = syncer.receive(remote_row).change;
        if let Some(Change::Write { bytes, .. }) = merged {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            assert!(text.contains("Done") && !text.contains("Doing"), "the older remote move overwrote the unsent one: {text:?}");
        }
        let ships_delete = syncer.full_state().iter().any(|m| {
            matches!(m, SyncMsg::Delete { path, .. } | SyncMsg::StratDelete { path, .. } if path == "p/gone.json")
        });
        assert!(syncer.is_tombstoned("p/gone.json"), "the unsent delete is a tombstone");
        assert!(ships_delete, "the catch-up ships the unsent delete");
    }

    #[wasm_bindgen_test]
    async fn iroh_connect_rejects_malformed_ticket_and_guards_is_host() {
        use crate::network::iroh_link::DecodedTicket;
        use riftpipe_core::security::crypto::{generate_secret, BoardSecret};

        let prior = crate::security::secrets::get(BOARD_SECRET_KEY);
        assert!(
            iroh_connect("t2.not-valid".into(), js_sys::Function::new_no_args(""))
                .await
                .is_err()
        );

        let my_id = load_or_create_secret_key().public();
        let my_device_id = load_or_create_device().id();
        let own_board = BoardSecret::generate_bound(my_device_id);
        persist_board_secret(&own_board);

        let addr = iroh::EndpointAddr::from_parts(my_id, []);
        let foreign = DecodedTicket {
            board: BoardSecret::generate_bound([0x99; 32]),
            addr: addr.clone(),
            exts: vec![],
        };
        assert!(!ticket_is_host(Some(&foreign), my_id, my_device_id));

        let own = DecodedTicket {
            board: own_board,
            addr: addr.clone(),
            exts: vec![],
        };
        assert!(ticket_is_host(Some(&own), my_id, my_device_id));

        let legacy = DecodedTicket {
            board: BoardSecret::Legacy(generate_secret()),
            addr,
            exts: vec![],
        };
        assert!(ticket_is_host(Some(&legacy), my_id, my_device_id));
        assert!(ticket_is_host(None, my_id, my_device_id));
        assert_eq!(persisted_board_secret(), Some(own_board));

        match prior {
            Some(v) => crate::security::secrets::set(BOARD_SECRET_KEY, &v),
            None => crate::security::secrets::remove(BOARD_SECRET_KEY),
        }
    }
}
