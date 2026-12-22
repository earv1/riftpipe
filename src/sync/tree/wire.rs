use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{interval, MissedTickBehavior};

use riftpipe_core::security::auth_session::AuthEffects;
use riftpipe_core::security::identity::DeviceId;
use riftpipe_core::sync::recovery::valid_text_path;
use riftpipe_core::sync::{MeshMsg, SyncMsg};

use crate::net::{Result, Sink, Source};

use super::fs_watch::{now_ms, prepare_dir, scan_files, watch, DELETE_CHECK};
use super::{Outbound, TreePeer};

impl TreePeer {
    /// Answer one read-only message from an unauthorized link viewer without
    /// trusting what it claims to hold; replies wrapped for the wire.
    fn apply_read_only(&mut self, inner: SyncMsg, author: Option<DeviceId>, pace_bulk: bool) -> Outbound {
        let Some(inner) = self.publishable(inner) else { return Outbound::default() };
        if matches!(inner, SyncMsg::StateDigest { .. } | SyncMsg::ResyncRequest) {
            return Outbound::default();
        }
        let view_only = self.view_only();
        let hello_scoped = match &inner {
            SyncMsg::Hello { .. } => Some(false),
            SyncMsg::ScopedHello { .. } => Some(true),
            _ => None,
        };
        let is_hello = hello_scoped.is_some();
        let hello = self.syncer.compare_hello_in_mode(&inner, &self.mode).and_then(|c| c.from_reader(view_only));
        let replies = match &inner {
            SyncMsg::Resync { path } if valid_text_path(path) => self.syncer.current_path_reply(path),
            _ => self.syncer.receive_untrusted_read(inner).replies,
        };
        if pace_bulk && is_hello {
            let bulk = replies
                .into_iter()
                .filter_map(|r| self.publishable_outbound(r))
                .collect();
            return Outbound { bulk, hello, hello_msg: None, hello_scoped, author, ..Outbound::default() };
        }
        let (swarm_keys, swarm) = replies
            .into_iter()
            .filter_map(|r| {
                let key = riftpipe_core::sync::outqueue::coalesce_key(&r);
                self.sign_mesh(r).map(|m| (key, m))
            })
            .unzip();
        // Never trust an unauthorized/revoked LinkViewer's Hello for Layer 1 sync confirmation.
        Outbound { swarm, swarm_keys, hello, hello_msg: None, hello_scoped, author, ..Outbound::default() }
    }

    /// Apply + persist one admitted content message; replies wrapped for the wire.
    fn apply_admitted(&mut self, inner: SyncMsg, dir: &Path, pace_bulk: bool) -> Outbound {
        match inner {
            SyncMsg::StateDigest { digest } => {
                return Outbound { state_digest: Some(digest), ..Outbound::default() };
            }
            SyncMsg::ResyncRequest => {
                return Outbound { resync_request: true, ..Outbound::default() };
            }
            _ => {}
        }
        let hello_scoped = match &inner {
            SyncMsg::Hello { .. } => Some(false),
            SyncMsg::ScopedHello { .. } => Some(true),
            _ => None,
        };
        let is_hello = hello_scoped.is_some();
        let hello_msg = match &inner {
            SyncMsg::Hello { versions, lww_versions } => self.publishable(SyncMsg::Hello {
                versions: versions.clone(),
                lww_versions: lww_versions.clone(),
            }),
            SyncMsg::ScopedHello { inbound, versions, lww_versions } => {
                self.publishable(SyncMsg::ScopedHello {
                    inbound: inbound.clone(),
                    versions: versions.clone(),
                    lww_versions: lww_versions.clone(),
                })
            }
            _ => None,
        };
        let hello = hello_msg
            .as_ref()
            .and_then(|m| self.syncer.compare_hello_in_mode(m, &self.mode));
        let replies = self.apply_and_persist(inner, dir);
        if pace_bulk && is_hello {
            let bulk = replies
                .into_iter()
                .filter_map(|r| self.publishable_outbound(r))
                .collect();
            return Outbound { bulk, hello, hello_msg, hello_scoped, ..Outbound::default() };
        }
        let (swarm_keys, swarm) = replies
            .into_iter()
            .filter_map(|r| {
                let key = riftpipe_core::sync::outqueue::coalesce_key(&r);
                self.sign_mesh(r).map(|m| (key, m))
            })
            .unzip();
        Outbound { swarm, swarm_keys, hello, hello_msg, hello_scoped, ..Outbound::default() }
    }

    /// Execute pure [`AuthEffects`] produced by [`AuthSession`]: emit notices,
    /// apply any admitted/read-only content, collect outbound swarm messages, and
    /// broadcast full state when `writes_unheld` fires.
    pub(super) fn apply_auth_effects(&mut self, effects: AuthEffects, dir: &Path, is_content: bool) -> Outbound {
        self.apply_auth_effects_inner(effects, dir, is_content, false)
    }

    fn apply_auth_effects_inner(
        &mut self,
        effects: AuthEffects,
        dir: &Path,
        is_content: bool,
        pace_bulk: bool,
    ) -> Outbound {
        self.report_notices(&effects.notices, Some(dir));
        let has_content = !effects.admitted_sync.is_empty()
            || !effects.read_only_sync.is_empty()
            || !effects.drop_sync.is_empty();
        if is_content || has_content {
            let defer = self.defer_conflicts_for(None);
            self.syncer.set_defer_conflicts(defer);
        }
        if is_content {
            let mut out = Outbound::default();
            for (inner, author) in effects.admitted_sync {
                let ob = self.apply_admitted(inner, dir, pace_bulk);
                out.swarm.extend(ob.swarm);
                out.swarm_keys.extend(ob.swarm_keys);
                out.bulk.extend(ob.bulk);
                if ob.hello.is_some() {
                    out.hello = ob.hello;
                }
                if ob.hello_msg.is_some() {
                    out.hello_msg = ob.hello_msg;
                }
                if ob.hello_scoped.is_some() {
                    out.hello_scoped = ob.hello_scoped;
                }
                if ob.state_digest.is_some() {
                    out.state_digest = ob.state_digest;
                }
                out.resync_request |= ob.resync_request;
                out.author = author;
            }
            for (inner, author) in effects.read_only_sync {
                let ob = self.apply_read_only(inner, author, pace_bulk);
                out.swarm.extend(ob.swarm);
                out.swarm_keys.extend(ob.swarm_keys);
                out.bulk.extend(ob.bulk);
                if ob.hello.is_some() {
                    out.hello = ob.hello;
                }
                if ob.hello_msg.is_some() {
                    out.hello_msg = ob.hello_msg;
                }
                if ob.hello_scoped.is_some() {
                    out.hello_scoped = ob.hello_scoped;
                }
                if ob.state_digest.is_some() {
                    out.state_digest = ob.state_digest;
                }
                out.resync_request |= ob.resync_request;
                out.author = ob.author;
            }
            for (inner, author) in effects.drop_sync {
                self.apply_drop_and_persist(inner, dir);
                out.author = Some(author);
            }
            out.swarm.extend(effects.send.into_iter().map(|(_, m)| m));
            return out;
        }
        let mut out = Outbound::default();
        for (inner, _author) in effects.admitted_sync {
            let ob = self.apply_admitted(inner, dir, pace_bulk);
            out.swarm.extend(ob.swarm);
            out.bulk.extend(ob.bulk);
            if ob.state_digest.is_some() {
                out.state_digest = ob.state_digest;
            }
            out.resync_request |= ob.resync_request;
        }
        for (inner, author) in effects.read_only_sync {
            let ob = self.apply_read_only(inner, author, pace_bulk);
            out.swarm.extend(ob.swarm);
            out.bulk.extend(ob.bulk);
            if ob.state_digest.is_some() {
                out.state_digest = ob.state_digest;
            }
            out.resync_request |= ob.resync_request;
        }
        for (inner, _author) in effects.drop_sync {
            self.apply_drop_and_persist(inner, dir);
        }
        out.swarm.extend(effects.send.into_iter().map(|(_, m)| m));
        if effects.writes_unheld {
            if pace_bulk {
                out.bulk.extend(self.full_state());
            } else {
                out.swarm.extend(self.sealed_full_state());
            }
        }
        out
    }

    /// Auth-aware receive for every mesh message the driver doesn't handle itself
    /// (`Trust` / `Epoch` / `Request` / `Sealed` / `Sync` / `SignedSync`). On a
    /// restricted board, reads are epoch-gated: only `Sealed` content is accepted,
    /// and only if we hold its epoch key. Returns messages to broadcast, already
    /// wrapped for the wire. `Presence`/`Version`/`Chunk` are handled by the driver.
    /// Persists auth-state changes before returning (so before anything is broadcast).
    #[cfg(any(feature = "server", test))]
    pub(crate) fn authorize_and_apply(&mut self, msg: MeshMsg, dir: &Path) -> Outbound {
        if self.recovery_auth_blocked {
            return Outbound::default(); // the control tick retries the exact durable revoke first
        }
        let out = self.route(msg, dir, false);
        self.save_auth(dir);
        out
    }

    /// Like [`authorize_and_apply`](Self::authorize_and_apply), but places bulk
    /// replies (`Hello` diff answers and `writes_unheld` full-state) into
    /// [`Outbound::bulk`] so the mesh driver can pace them via `BulkPacer`.
    #[cfg_attr(not(feature = "mesh"), allow(dead_code))]
    pub(crate) fn authorize_and_apply_paced(&mut self, msg: MeshMsg, dir: &Path) -> Outbound {
        if self.recovery_auth_blocked {
            return Outbound::default();
        }
        let out = self.route(msg, dir, true);
        self.save_auth(dir);
        out
    }

    /// [`authorize_and_apply`](Self::authorize_and_apply) without the persist step.
    #[cfg_attr(not(feature = "mesh"), allow(dead_code))]
    fn route(&mut self, msg: MeshMsg, dir: &Path, pace_bulk: bool) -> Outbound {
        let is_content = matches!(msg, MeshMsg::Sealed(_) | MeshMsg::Sync(_) | MeshMsg::SignedSync(_));
        let effects = self.auth.accept(msg, now_ms());
        self.apply_auth_effects_inner(effects, dir, is_content, pace_bulk)
    }

    /// The whole tree as self-contained messages — how a mesh driver catches a
    /// new neighbor up (the link driver's `hello()` handshake does it lazily).
    pub(crate) fn full_state(&self) -> Vec<SyncMsg> {
        self.syncer.full_state().into_iter().filter_map(|m| self.publishable_outbound(m)).flat_map(|msg| match &msg {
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
        self.publishable(self.syncer.hello_for_mode(&self.mode)).expect("filtering Hello keeps the envelope")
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
#[cfg(feature = "webrtc")]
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_read_only_ignores_state_digest_and_resync_request() {
        let mut peer = TreePeer::new();
        let ob_digest = peer.apply_read_only(SyncMsg::StateDigest { digest: [0xAB; 32] }, None, true);
        assert!(ob_digest.state_digest.is_none());
        assert!(!ob_digest.resync_request);
        assert!(ob_digest.swarm.is_empty() && ob_digest.bulk.is_empty());

        let ob_req = peer.apply_read_only(SyncMsg::ResyncRequest, None, true);
        assert!(ob_req.state_digest.is_none());
        assert!(!ob_req.resync_request);
        assert!(ob_req.swarm.is_empty() && ob_req.bulk.is_empty());
    }
}
