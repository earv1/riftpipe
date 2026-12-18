use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{interval, MissedTickBehavior};

use riftpipe_core::security::epoch::{Admit, OpenError, Writer};
use riftpipe_core::sync::recovery::valid_text_path;
use riftpipe_core::sync::{verify_inbox_overflow, MeshMsg, SyncMsg};

use crate::net::{Result, Sink, Source};

use super::auth::role_str;
use super::fs_watch::{prepare_dir, scan_files, watch, DELETE_CHECK};
use super::{Outbound, TreePeer};

impl TreePeer {
    /// Accept one content message (`Sync` / `SignedSync`, already opened if it
    /// arrived sealed) through the write gate (`AccessMode::admit`): a signed write
    /// whose signature doesn't verify is dropped; `Apply` applies + persists it;
    /// `ReadOnly` (a link-holder's read request on a Viewer board) is answered without
    /// trusting what it claims to hold; anything else is dropped. Returns replies
    /// already wrapped for the wire.
    pub(super) fn apply_content(&mut self, msg: MeshMsg, dir: &Path) -> Outbound {
        let (inner, writer, author) = match msg {
            MeshMsg::Sync(s) => (s, Writer::Unsigned, None),
            MeshMsg::SignedSync(sw) => {
                let Some(author) = sw.author_verified() else { return Outbound::default() };
                let Ok(m) = postcard::from_bytes::<SyncMsg>(&sw.payload) else { return Outbound::default() };
                (m, Writer::Signed { authorized: self.trust.is_authorized(&author) }, Some(author))
            }
            _ => return Outbound::default(),
        };
        let defer = self.view_only();
        self.syncer.set_defer_conflicts(defer);
        match self.mode().admit(&inner, writer) {
            Admit::Drop => Outbound::default(),
            Admit::ReadOnly => {
                let Some(inner) = self.publishable(inner) else { return Outbound::default() };
                let view_only = self.view_only();
                let hello = self.syncer.compare_hello(&inner).and_then(|c| c.from_reader(view_only));
                let replies = match &inner {
                    SyncMsg::Resync { path } if valid_text_path(path) => self.syncer.current_path_reply(path),
                    _ => self.syncer.receive_untrusted_read(inner).replies,
                };
                let (swarm_keys, swarm) = replies
                    .into_iter()
                    .filter_map(|r| {
                        let key = riftpipe_core::sync::outqueue::coalesce_key(&r);
                        self.sign_mesh(r).map(|m| (key, m))
                    })
                    .unzip();
                Outbound { swarm, swarm_keys, hello, author }
            }
            Admit::Apply => {
                let mut ob = self.apply_admitted(inner, dir);
                ob.author = author;
                ob
            }
        }
    }

    /// Apply + persist one admitted content message; replies wrapped for the wire.
    fn apply_admitted(&mut self, inner: SyncMsg, dir: &Path) -> Outbound {
        let hello = match &inner {
            SyncMsg::Hello { versions, lww_versions } => self
                .publishable(SyncMsg::Hello { versions: versions.clone(), lww_versions: lww_versions.clone() })
                .and_then(|m| self.syncer.compare_hello(&m)),
            _ => None,
        };
        let (swarm_keys, swarm) = self
            .apply_and_persist(inner, dir)
            .into_iter()
            .filter_map(|r| {
                let key = riftpipe_core::sync::outqueue::coalesce_key(&r);
                self.sign_mesh(r).map(|m| (key, m))
            })
            .unzip();
        Outbound { swarm, swarm_keys, hello, author: None }
    }

    /// Auth-aware receive for every mesh message the driver doesn't handle itself
    /// (`Trust` / `Epoch` / `Request` / `Sealed` / `Sync` / `SignedSync`). On a
    /// restricted board, reads are epoch-gated: only `Sealed` content is accepted,
    /// and only if we hold its epoch key. Returns messages to broadcast, already
    /// wrapped for the wire. `Presence`/`Version`/`Chunk` are handled by the driver.
    /// Persists auth-state changes before returning (so before anything is broadcast).
    pub(crate) fn authorize_and_apply(&mut self, msg: MeshMsg, dir: &Path) -> Outbound {
        if self.recovery_auth_blocked {
            return Outbound::default(); // the control tick retries the exact durable revoke first
        }
        let out = self.route(msg, dir);
        self.save_auth(dir);
        out
    }

    /// [`authorize_and_apply`](Self::authorize_and_apply) without the persist step.
    fn route(&mut self, msg: MeshMsg, dir: &Path) -> Outbound {
        match msg {
            MeshMsg::Trust(e) => {
                let (was_authorized, was_held) = (self.me_authorized(), self.writes_held());
                self.add_trust(e);
                let mut out = self.after_trust_change(dir, was_held);
                // Just approved but keyless: announce ourselves so an Admin wraps us in
                // (mirrors the browser's `accept(Trust)`).
                if !was_authorized && self.me_authorized() {
                    let role = self.device_id().and_then(|id| self.trust.role(&id)).map_or("member", role_str);
                    eprintln!("[auth] this device is authorized ({role})");
                    out.extend(self.read_request());
                }
                Outbound::swarm(out)
            }
            MeshMsg::Epoch(a) => {
                let was_held = self.writes_held();
                let Some(book) = self.epochs.as_mut() else { return Outbound::default() };
                let ing = book.ingest(a, &self.trust);
                Outbound::swarm(self.epoch_followups(ing, dir, was_held))
            }
            MeshMsg::Request(req) => {
                let requester = req.verify().then_some(req.device_id);
                self.ingest_request(req, dir);
                let mut out = self.maintenance();
                if let Some(requester) = requester {
                    out.extend(self.auth_resend(requester));
                }
                Outbound::swarm(out)
            }
            MeshMsg::Sealed(s) => {
                // Sealed content opens in any mode, so writes sealed before a switch
                // away from Restricted still land.
                let Some(book) = self.epochs.as_mut() else {
                    if !self.warned_restricted {
                        self.warned_restricted = true;
                        eprintln!("[epoch] this board is restricted — rejoin with --restricted to request access");
                    }
                    return Outbound::default();
                };
                match book.open(s) {
                    Ok(inner) => {
                        // Sealed content on a board we think is open: its author missed
                        // the switch away from Restricted (or we missed one back to it).
                        let repair = if self.mode().seals_content() { Vec::new() } else { self.access_repair(&inner) };
                        let mut out = self.apply_content(inner, dir);
                        out.swarm.extend(repair);
                        out
                    }
                    Err(OpenError::NoKey { seq }) => {
                        if self.no_key_reported.insert(seq) {
                            eprintln!("[epoch] dropped content sealed under epoch {seq} (no key)");
                        }
                        Outbound::default()
                    }
                    Err(OpenError::Invalid) => Outbound::default(),
                }
            }
            // Restricted: content travels sealed only — an unsealed write is dropped. If an
            // authorized member sent it, it missed the switch to Restricted and is leaking
            // unsealed content to link-holders: re-send it the board's access setting.
            MeshMsg::Sync(_) | MeshMsg::SignedSync(_) if self.mode().seals_content() => {
                Outbound::swarm(self.access_repair(&msg))
            }
            MeshMsg::Sync(_) | MeshMsg::SignedSync(_) => self.apply_content(msg, dir),
            MeshMsg::InboxOverflow { by, sig } => {
                if let Some(board_topic) = self.board {
                    if verify_inbox_overflow(&board_topic, &by, &sig, &self.trust) {
                        self.inbox_overflow = true;
                    }
                }
                Outbound::default()
            }
            _ => Outbound::default(), // Presence/Version/Chunk not routed here
        }
    }

    /// The whole tree as self-contained messages — how a mesh driver catches a
    /// new neighbor up (the link driver's `hello()` handshake does it lazily).
    pub(crate) fn full_state(&self) -> Vec<SyncMsg> {
        self.syncer.full_state().into_iter().filter_map(|m| self.publishable(m)).flat_map(|msg| match &msg {
            SyncMsg::TextDelta { path, .. } if self.syncer.durable(path).is_some_and(|r| {
                matches!(r.kind, riftpipe_core::sync::DurableKind::TextReborn { .. })
            }) => self.syncer.current_path_reply(path),
            _ => vec![msg],
        }).collect()
    }

    /// Version vectors + LWW inventory, no bodies — sent on `NeighborUp` so a
    /// one-sided reconnect becomes bidirectional (the peer replies with
    /// exactly what we lack).
    pub(crate) fn hello(&self) -> SyncMsg {
        self.publishable(self.syncer.hello()).expect("filtering Hello keeps the envelope")
    }
}

/// Send the still-publishable messages over the raw link, in order. Collecting
/// a batch can encounter a journal error after collecting an earlier reply.
pub(super) async fn send_all(peer: &mut TreePeer, msgs: Vec<SyncMsg>, sink: &mut dyn Sink) -> Result<()> {
    for msg in msgs {
        let Some(msg) = peer.publishable(msg) else { continue };
        if let Ok(b) = postcard::to_allocvec(&msg) {
            sink.send(b).await?;
        }
    }
    Ok(())
}

/// Sync the tree at `dir` both ways over an established link: one `select!`
/// loop over watcher events (`rx`), incoming messages, a once-a-second delete check, and — when
/// `poll` is set because the watcher failed, or once its channel closes — a slow rescan. Returns
/// when the link closes (`source.recv()` yields `Ok(None)` or an error is unrecoverable).
pub async fn run(
    peer: &mut TreePeer,
    rx: &mut UnboundedReceiver<PathBuf>,
    mut poll: bool,
    sink: &mut dyn Sink,
    source: &mut dyn Source,
    dir: &Path,
) -> Result<()> {
    let mut rescan = interval(Duration::from_secs(2));
    rescan.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut delete_tick = interval(DELETE_CHECK);
    delete_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut rx_open = true;

    // Files that predate the session must be in the syncer BEFORE the
    // handshake, or the hello advertises an empty tree. Share both writer
    // fences with mesh; the unbound journal has its own board-local lock.
    peer.lock_recovery_namespace(dir)?;
    peer.seed(dir);

    // Announce our protocol version, then the handshake: advertise our
    // version vectors so the peer sends what we lack.
    if let Ok(b) =
        postcard::to_allocvec(&SyncMsg::Version { proto: riftpipe_core::sync::PROTOCOL_VERSION })
    {
        sink.send(b).await?;
    }
    let hello = peer.hello();
    send_all(peer, vec![hello], sink).await?;

    loop {
        tokio::select! {
            // Native local edits → push (the watcher feeds paths into `rx`).
            ev = rx.recv(), if rx_open => {
                let Some(first) = ev else {
                    // Watcher gone (e.g. it failed after creation): fall back to the poll —
                    // never abort the session over it.
                    rx_open = false;
                    poll = true;
                    continue;
                };
                // Coalesce a burst of events into a de-duplicated batch.
                let mut batch = HashSet::new();
                batch.insert(first);
                while let Ok(p) = rx.try_recv() {
                    batch.insert(p);
                }
                for p in batch {
                    let msgs = peer.watch_event(&p, dir);
                    send_all(peer, msgs, sink).await?;
                }
            }
            // Fallback poll: rescan for files whose content drifted from `seen`.
            _ = rescan.tick(), if poll => {
                let mut files = Vec::new();
                scan_files(dir, &mut files);
                for p in files {
                    let msgs = peer.local_changes(&p, dir);
                    send_all(peer, msgs, sink).await?;
                }
            }
            // Local deletes (a path missing on two consecutive checks), and with a watcher the
            // rare full rescan.
            _ = delete_tick.tick() => {
                let msgs = if poll { peer.detect_missing(dir) } else { peer.periodic(dir) };
                send_all(peer, msgs, sink).await?;
            }
            // Remote edits → disk (+ any handshake replies go back out).
            msg = source.recv() => {
                let bytes = match msg {
                    Err(_) | Ok(None) => return Ok(()),
                    Ok(Some(b)) => b,
                };
                let Ok(msg) = postcard::from_bytes::<SyncMsg>(&bytes) else { continue };
                if let SyncMsg::Version { proto } = msg {
                    if proto != riftpipe_core::sync::PROTOCOL_VERSION {
                        eprintln!(
                            "[tree] protocol-mismatch theirs={proto} ours={} — \
                             sync may be incomplete",
                            riftpipe_core::sync::PROTOCOL_VERSION,
                        );
                    }
                    continue;
                }
                let replies = peer.apply_and_persist(msg, dir);
                send_all(peer, replies, sink).await?;
            }
        }
    }
}

/// The common session entry over any established link: prepare `dir`, start
/// the watcher (degrading to the poll fallback if it can't — never aborts),
/// and drive [`run`] until the link closes. Both the WebRTC-via-signaling path
/// and the native iroh ticket/accept paths end up here.
pub async fn run_over(sink: &mut dyn Sink, source: &mut dyn Source, dir: &str) -> Result<()> {
    let dir = prepare_dir(Path::new(dir))?;
    let (watcher, mut rx) = watch(&dir);
    let mut peer = TreePeer::new();
    run(&mut peer, &mut rx, watcher.is_none(), sink, source, &dir).await
}

/// Dial a peer's room over WebRTC (via the signaling server) and sync `dir`
/// both ways — the native end of browser↔native collaboration. Blocks until
/// the link drops. `counters` tracks the session's bytes for the caller to
/// report (a signaling session has no iroh `Endpoint`, so the tmux metrics
/// side-car can't run here — the caller prints totals instead).
pub async fn connect(
    signal: &str,
    room: &str,
    dir: &str,
    counters: std::sync::Arc<crate::net::Counters>,
) -> Result<()> {
    let link = crate::net::webrtc::connect_via_signaling(signal, room).await?;
    let (mut sink, mut source) = link.into_halves(counters);
    // Not the room: a link that didn't decode as a mesh ticket (one truncated in a copy) lands
    // here, and its text still starts with the board secret.
    eprintln!("[riftpipe] connected to the signaling room (WebRTC); syncing {dir}");
    run_over(&mut sink, &mut source, dir).await
}
