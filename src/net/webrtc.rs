//! WebRTC data-plane `Link` + iroh-brokered signaling
//! (`docs/planned/transport-negotiation.md` §3).
//!
//! When negotiation ([`crate::net::negotiate`]) selects `WebrtcDirect`, the two
//! peers run a **non-trickle** offer/answer over the already-authenticated iroh
//! `Link` (iroh's relay is the signaling rendezvous — we run no signaling server),
//! establish an `RTCDataChannel`, and wrap it as a [`Link`] so the existing sync
//! stack runs over it unchanged. Native↔native uses `webrtc-rs` on both ends; the
//! browser side will use the platform WebRTC via `web-sys` behind the same flow.
//!
//! Non-trickle = each side gathers ICE fully, then sends one complete SDP. That
//! collapses signaling to exactly two messages (Offer, Answer) and avoids a
//! candidate-streaming protocol over the link.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceConnectionState, RTCIceGatheringState, RTCIceServer, RTCIceTransportPolicy,
    RTCPeerConnectionState, RTCSessionDescription, SettingEngineBuilder,
};

use crate::net::{anyerr, Counters, Link, Result};

/// Label for the single data channel a session uses.
const CHANNEL_LABEL: &str = "riftpipe";

/// ICE liveness timeouts (webrtc-rs defaults: 5 s disconnected / 25 s failed /
/// 2 s keepalive). Tighter, so a vanished peer drives the connection to
/// `Failed` — and the link to EOF — within seconds instead of half a minute.
const ICE_DISCONNECTED: Duration = Duration::from_secs(3);
const ICE_FAILED: Duration = Duration::from_secs(7);
const ICE_KEEPALIVE: Duration = Duration::from_secs(1);

/// Local UDP sockets for ICE: webrtc-rs binds one socket per address of a wildcard's
/// family, skipping loopback and link-local, so these give host candidates on every
/// IPv4 and IPv6 interface (what webrtc-rs 0.17 gathered by default).
const UDP_BIND_ADDRS: [&str; 2] = ["0.0.0.0:0", "[::]:0"];

/// How long the DTLS handshake, the SCTP association and the data channel's
/// opening may take once ICE has connected (on loopback they take well under a
/// second). A connect still waiting after that fails with the transport states,
/// instead of hanging: a stalled handshake has no timeout of its own
/// (tk_16d1e086: one such hang in webrtc-rs 0.17 on hal in ~3,500 runs).
const CHANNEL_OPEN_DEADLINE: Duration = Duration::from_secs(15);

/// How often [`Peer::wait_for_open_channel`] wakes the connection's driver between
/// ICE connecting and the channel opening. webrtc-rs 0.21's driver sends what a
/// handshake step queues while it handles events (the SCTP INIT once DTLS is
/// connected, the channel's DCEP open once SCTP is) only when something next wakes
/// it, and after ICE connects that is the keep-alive tick: about [`ICE_KEEPALIVE`]
/// per step (webrtc-rs #986). Waking it this often instead holds each step to a few ms.
const HANDSHAKE_WAKE_INTERVAL: Duration = Duration::from_millis(5);

/// Signaling exchanged over the iroh link to broker the WebRTC channel.
#[derive(Serialize, Deserialize)]
enum Signal {
    /// Full SDP offer with gathered candidates (non-trickle).
    Offer(String),
    /// Full SDP answer with gathered candidates.
    Answer(String),
}

/// A [`Link`] over an established WebRTC data channel. Outbound writes go
/// straight to the channel; inbound messages are pumped from the channel's
/// events ([`pump_channel`]) into a queue that `recv` drains. Holds the peer
/// connection so it stays alive for the link's lifetime.
pub struct WebrtcLink {
    _pc: Arc<dyn PeerConnection>,
    dc: Arc<dyn DataChannel>,
    inbound: mpsc::Receiver<Vec<u8>>,
    closed: watch::Receiver<bool>,
}

#[async_trait]
impl Link for WebrtcLink {
    async fn send(&mut self, msg: Vec<u8>) -> Result<()> {
        self.dc.send(BytesMut::from(Bytes::from(msg))).await.map_err(anyerr)?;
        Ok(())
    }

    async fn recv(&mut self) -> Result<Option<Vec<u8>>> {
        // `None` once the channel closes (or the connection fails) and the queue
        // drains — a clean EOF, same contract as the iroh link.
        Ok(recv_or_closed(&mut self.inbound, &mut self.closed).await)
    }

    async fn done(&mut self) -> Result<()> {
        let _ = self.dc.close().await;
        Ok(())
    }
}

impl WebrtcLink {
    /// Split into independent send/recv halves for the event-driven session — the
    /// WebRTC analogue of `IrohLink::into_halves`. `counters` is shared with the
    /// metrics writer so byte rates show through whichever transport is live.
    pub fn into_halves(self, counters: Arc<Counters>) -> (WebrtcSink, WebrtcSource) {
        (
            WebrtcSink {
                _pc: self._pc.clone(),
                dc: self.dc,
                counters: counters.clone(),
            },
            WebrtcSource {
                _pc: self._pc,
                inbound: self.inbound,
                closed: self.closed,
                counters,
            },
        )
    }
}

/// Send half of a split WebRTC link.
pub struct WebrtcSink {
    _pc: Arc<dyn PeerConnection>, // keep the connection alive while either half lives
    dc: Arc<dyn DataChannel>,
    counters: Arc<Counters>,
}

/// Receive half of a split WebRTC link.
pub struct WebrtcSource {
    _pc: Arc<dyn PeerConnection>,
    inbound: mpsc::Receiver<Vec<u8>>,
    closed: watch::Receiver<bool>,
    counters: Arc<Counters>,
}

#[async_trait::async_trait]
impl crate::net::Sink for WebrtcSink {
    async fn send(&mut self, msg: Vec<u8>) -> Result<()> {
        self.counters
            .sent
            .fetch_add(msg.len() as u64, Ordering::Relaxed);
        self.dc.send(BytesMut::from(Bytes::from(msg))).await.map_err(anyerr)?;
        Ok(())
    }

    async fn finish(&mut self) {
        let _ = self.dc.close().await;
    }
}

#[async_trait::async_trait]
impl crate::net::Source for WebrtcSource {
    async fn recv(&mut self) -> Result<Option<Vec<u8>>> {
        let msg = recv_or_closed(&mut self.inbound, &mut self.closed).await;
        if let Some(b) = &msg {
            self.counters.recv.fetch_add(b.len() as u64, Ordering::Relaxed);
        }
        Ok(msg)
    }
}

/// ICE servers from the environment (self-host-friendly, never n0):
/// - `RIFTPIPE_STUN` — comma-separated STUN URLs (e.g. `stun:stun.l.google.com:19302`).
/// - `RIFTPIPE_TURN` (+ `RIFTPIPE_TURN_USER` / `RIFTPIPE_TURN_PASS`) — a TURN relay
///   for the hostile-NAT fallback the design calls user-supplied (§transport-negotiation).
///
/// Empty by default → **host candidates only** (LAN / loopback / public-IP direct),
/// which keeps offline/loopback runs working with no external dependency.
fn ice_servers() -> Vec<RTCIceServer> {
    let mut servers = Vec::new();
    if let Ok(stun) = std::env::var("RIFTPIPE_STUN") {
        for url in stun.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            servers.push(RTCIceServer {
                urls: vec![url.to_string()],
                ..Default::default()
            });
        }
    }
    if let Ok(turn) = std::env::var("RIFTPIPE_TURN") {
        if !turn.trim().is_empty() {
            servers.push(RTCIceServer {
                urls: vec![turn.trim().to_string()],
                username: std::env::var("RIFTPIPE_TURN_USER").unwrap_or_default(),
                credential: std::env::var("RIFTPIPE_TURN_PASS").unwrap_or_default(),
            });
        }
    }
    servers
}

/// What a data channel's [`pump_channel`] feeds: `inbound` gets every message,
/// `ready` the channel once it opens, and `closed` — the "this link is dead" latch,
/// also set when the peer connection reaches Failed/Closed — is set when it closes.
/// The latch is needed because the pump keeps an `inbound` sender, so the queue
/// alone never closes.
#[derive(Clone)]
struct ChannelSinks {
    inbound: mpsc::Sender<Vec<u8>>,
    ready: mpsc::Sender<Arc<dyn DataChannel>>,
    closed: Arc<watch::Sender<bool>>,
}

/// Drive a data channel's events (webrtc-rs delivers them by polling): each message
/// → `inbound`, open → the channel through `ready`, close → the `closed` latch.
/// Messages go to `inbound` even before the open: on the creating side one can
/// arrive first (webrtc-rs #987). A full `inbound` pauses the polling, which
/// back-pressures the peer through SCTP's receive window.
fn pump_channel(dc: Arc<dyn DataChannel>, sinks: ChannelSinks) {
    tokio::spawn(async move {
        while let Some(event) = dc.poll().await {
            match event {
                DataChannelEvent::OnOpen => {
                    let _ = sinks.ready.try_send(dc.clone());
                }
                DataChannelEvent::OnMessage(msg) => {
                    let _ = sinks.inbound.send(Vec::from(msg.data)).await;
                }
                DataChannelEvent::OnClose => break,
                _ => {}
            }
        }
        sinks.closed.send_replace(true);
    });
}

/// A peer connection's event handler. webrtc-rs calls it on the connection's
/// driver, so each method only records or forwards and never waits on the
/// connection.
struct PeerEvents {
    phases: SignalingPhases,
    ice_state: watch::Sender<RTCIceConnectionState>,
    /// Turns true once ICE has connected, which starts [`CHANNEL_OPEN_DEADLINE`].
    ice_connected: watch::Sender<bool>,
    gathering_complete: watch::Sender<bool>,
    closed: Arc<watch::Sender<bool>>,
    /// Ticks on every ICE or connection state change, for [`DtlsStateLog`].
    transport_changed: watch::Sender<()>,
    /// Sinks for the channel the remote peer opens; `None` leaves it unwired.
    incoming_channel: Option<ChannelSinks>,
}

#[async_trait]
impl PeerConnectionEventHandler for PeerEvents {
    async fn on_ice_connection_state_change(&self, state: RTCIceConnectionState) {
        self.phases.mark(format!("ice {state}"));
        self.ice_state.send_replace(state);
        if matches!(state, RTCIceConnectionState::Connected | RTCIceConnectionState::Completed) {
            self.ice_connected.send_replace(true);
        }
        self.transport_changed.send_replace(());
    }

    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            self.gathering_complete.send_replace(true);
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if matches!(state, RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed) {
            self.closed.send_replace(true);
        }
        self.transport_changed.send_replace(());
    }

    async fn on_data_channel(&self, dc: Arc<dyn DataChannel>) {
        if let Some(sinks) = &self.incoming_channel {
            pump_channel(dc, sinks.clone());
        }
    }
}

/// Marks DTLS state changes (`dtls connected`) in a [`SignalingPhases`].
/// webrtc-rs has no DTLS state event, so the state is read on every ICE or
/// connection state change — the connection state is the ICE+DTLS aggregate, so
/// DTLS reaching connected or failed always changes it — and once more when the
/// channel opens.
struct DtlsStateLog {
    phases: SignalingPhases,
    last: std::sync::Mutex<Option<String>>,
}

impl DtlsStateLog {
    async fn record(&self, pc: &dyn PeerConnection) {
        let Some(state) = dtls_state(pc).await else { return };
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if last.as_deref() != Some(state.as_str()) {
            self.phases.mark(format!("dtls {state}"));
            *last = Some(state);
        }
    }
}

/// The DTLS state, once SCTP is negotiated (webrtc-rs reaches DTLS only through
/// the SCTP transport, which starts when both descriptions are set).
async fn dtls_state(pc: &dyn PeerConnection) -> Option<String> {
    let sctp = pc.sctp().await?;
    sctp.transport().state().await.ok().map(|s| s.to_string())
}

/// A peer connection with the receivers its [`PeerEvents`] handler and its data
/// channel's pump feed.
struct Peer {
    pc: Arc<dyn PeerConnection>,
    /// For this side's data channel: the offerer's own, or the answerer's incoming one.
    sinks: ChannelSinks,
    inbound: mpsc::Receiver<Vec<u8>>,
    ready: mpsc::Receiver<Arc<dyn DataChannel>>,
    closed: watch::Receiver<bool>,
    ice_state: watch::Receiver<RTCIceConnectionState>,
    ice_connected: watch::Receiver<bool>,
    gathering_complete: watch::Receiver<bool>,
    dtls_log: Arc<DtlsStateLog>,
}

impl Peer {
    /// Build a peer connection with the configured ICE servers, recording ICE and
    /// DTLS state changes in `phases`. `wire_incoming_channel` pumps the channel
    /// the remote peer opens (the answerer's side). With `RIFTPIPE_FORCE_RELAY`
    /// set, ICE is restricted to **relay (TURN) candidates only** — host and srflx
    /// are banned, so the peers must traverse the TURN server. This exercises the
    /// worst-case (symmetric/CGNAT) path on a single machine.
    async fn new(phases: &SignalingPhases, wire_incoming_channel: bool) -> Result<Peer> {
        let (inbound_tx, inbound) = mpsc::channel::<Vec<u8>>(256);
        let (ready_tx, ready) = mpsc::channel::<Arc<dyn DataChannel>>(1);
        let (closed_tx, closed) = watch::channel(false);
        let sinks = ChannelSinks { inbound: inbound_tx, ready: ready_tx, closed: Arc::new(closed_tx) };
        let (ice_state_tx, ice_state) = watch::channel(RTCIceConnectionState::New);
        let (ice_connected_tx, ice_connected) = watch::channel(false);
        let (gathering_complete_tx, gathering_complete) = watch::channel(false);
        let (transport_changed_tx, mut transport_changed) = watch::channel(());
        let handler = PeerEvents {
            phases: phases.clone(),
            ice_state: ice_state_tx,
            ice_connected: ice_connected_tx,
            gathering_complete: gathering_complete_tx,
            closed: sinks.closed.clone(),
            transport_changed: transport_changed_tx,
            incoming_channel: wire_incoming_channel.then(|| sinks.clone()),
        };

        let settings = SettingEngineBuilder::new()
            .with_ice_timeouts(Some(ICE_DISCONNECTED), Some(ICE_FAILED), Some(ICE_KEEPALIVE))
            .build();
        let policy = if std::env::var("RIFTPIPE_FORCE_RELAY").is_ok() {
            RTCIceTransportPolicy::Relay
        } else {
            RTCIceTransportPolicy::All
        };
        let config = RTCConfigurationBuilder::new()
            .with_ice_servers(ice_servers())
            .with_ice_transport_policy(policy)
            .build();
        let pc = PeerConnectionBuilder::new()
            .with_configuration(config)
            .with_setting_engine(settings)
            .with_handler(Arc::new(handler))
            .with_udp_addrs(UDP_BIND_ADDRS.to_vec())
            .build()
            .await
            .map_err(anyerr)?;
        let pc: Arc<dyn PeerConnection> = Arc::new(pc);

        // Ends with the handler (its sender) or the connection.
        let dtls_log = Arc::new(DtlsStateLog { phases: phases.clone(), last: Default::default() });
        let (log, weak_pc) = (dtls_log.clone(), Arc::downgrade(&pc));
        tokio::spawn(async move {
            while transport_changed.changed().await.is_ok() {
                let Some(pc) = weak_pc.upgrade() else { return };
                log.record(&*pc).await;
            }
        });

        Ok(Peer { pc, sinks, inbound, ready, closed, ice_state, ice_connected, gathering_complete, dtls_log })
    }

    /// The local SDP once ICE gathering completes (non-trickle), so it carries
    /// every candidate.
    async fn gathered_local_sdp(&mut self) -> Result<String> {
        self.gathering_complete
            .wait_for(|done| *done)
            .await
            .map_err(|_| anyerr("webrtc: connection ended before ICE gathering completed"))?;
        let local = self
            .pc
            .local_description()
            .await
            .ok_or_else(|| anyerr("webrtc: no local description after gathering"))?;
        Ok(local.sdp)
    }

    /// Where the connection stands below the data channel: `ice connected, dtls connecting, sctp connecting`.
    async fn transport_states(&self) -> String {
        let ice = self.ice_state.borrow().to_string();
        let (dtls, sctp) = match self.pc.sctp().await {
            Some(sctp) => (
                sctp.transport().state().await.map_or_else(|e| format!("unknown ({e})"), |s| s.to_string()),
                sctp.state().await.map_or_else(|e| format!("unknown ({e})"), |s| s.to_string()),
            ),
            None => ("not negotiated".to_string(), "not negotiated".to_string()),
        };
        format!("ice {ice}, dtls {dtls}, sctp {sctp}")
    }

    /// The data channel once it opens. Fails, naming the transport states it
    /// stalled in, when the connection fails or closes first, or when the channel
    /// is still not open `deadline` after ICE connected. From ICE connected until
    /// then it wakes the connection's driver every [`HANDSHAKE_WAKE_INTERVAL`].
    async fn wait_for_open_channel(&mut self, deadline: Duration) -> Result<Arc<dyn DataChannel>> {
        let mut ice_connected = self.ice_connected.clone();
        let deadline_after_ice = async {
            if ice_connected.wait_for(|c| *c).await.is_err() {
                std::future::pending::<()>().await;
            }
            tokio::time::sleep(deadline).await;
        };
        let (pc, mut ice_connected_for_wake) = (self.pc.clone(), self.ice_connected.clone());
        let wake_driver_until_open = async move {
            if ice_connected_for_wake.wait_for(|c| *c).await.is_ok() {
                let mut tick = tokio::time::interval(HANDSHAKE_WAKE_INTERVAL);
                loop {
                    tick.tick().await;
                    wake_driver(&*pc).await;
                }
            }
            std::future::pending::<()>().await
        };
        let mut closed = self.closed.clone();
        let opened = tokio::select! {
            biased;
            dc = self.ready.recv() => dc.ok_or_else(|| anyerr("webrtc: data channel never opened")),
            Ok(_) = closed.wait_for(|c| *c) => Err(anyerr(format!(
                "webrtc: the connection failed before the data channel opened ({})",
                self.transport_states().await
            ))),
            _ = deadline_after_ice => Err(anyerr(format!(
                "webrtc: data channel not open {} s after ICE connected ({})",
                deadline.as_secs_f64(),
                self.transport_states().await
            ))),
            _ = wake_driver_until_open => unreachable!("waking the driver never ends"),
        };
        if opened.is_ok() {
            self.dtls_log.record(&*self.pc).await;
        }
        opened
    }

    fn into_link(self, dc: Arc<dyn DataChannel>) -> WebrtcLink {
        WebrtcLink { _pc: self.pc, dc, inbound: self.inbound, closed: self.closed }
    }
}

/// Wake `pc`'s driver so it sends what its last event handling queued (webrtc-rs
/// #986). Re-applying the connection's own configuration is the one call that
/// reaches the driver without changing anything: the driver keeps the ICE servers
/// for the next gathering, and they are the same ones.
async fn wake_driver(pc: &dyn PeerConnection) {
    let configuration = pc.get_configuration().await;
    let _ = pc.set_configuration(configuration).await;
}

/// Next inbound message; `None` once the link is dead and the queue is drained.
async fn recv_or_closed(
    inbound: &mut mpsc::Receiver<Vec<u8>>,
    closed: &mut watch::Receiver<bool>,
) -> Option<Vec<u8>> {
    tokio::select! {
        biased;
        m = inbound.recv() => m,
        _ = closed.wait_for(|c| *c) => inbound.try_recv().ok(),
    }
}

/// Establish a WebRTC `Link` over the signaling `link`. `we_offer` (from
/// [`crate::net::negotiate::Outcome`]) makes this side the offerer; exactly one
/// peer offers. Returns once the data channel is open.
pub async fn upgrade_to_webrtc(link: &mut dyn Link, we_offer: bool) -> Result<WebrtcLink> {
    let mut peer = Peer::new(&SignalingPhases::default(), !we_offer).await?;

    if we_offer {
        let dc = peer.pc.create_data_channel(CHANNEL_LABEL, None).await.map_err(anyerr)?;
        pump_channel(dc, peer.sinks.clone());

        let offer = peer.pc.create_offer(None).await.map_err(anyerr)?;
        peer.pc.set_local_description(offer).await.map_err(anyerr)?;
        let local = peer.gathered_local_sdp().await?;
        send_signal(link, &Signal::Offer(local)).await?;

        match recv_signal(link).await? {
            Signal::Answer(sdp) => {
                let answer = RTCSessionDescription::answer(sdp).map_err(anyerr)?;
                peer.pc.set_remote_description(answer).await.map_err(anyerr)?;
            }
            _ => return Err(anyerr("webrtc: expected answer, got offer")),
        }
    } else {
        // The channel arrives via `on_data_channel`, which pumps it.
        match recv_signal(link).await? {
            Signal::Offer(sdp) => {
                let offer = RTCSessionDescription::offer(sdp).map_err(anyerr)?;
                peer.pc.set_remote_description(offer).await.map_err(anyerr)?;
            }
            _ => return Err(anyerr("webrtc: expected offer, got answer")),
        }
        let answer = peer.pc.create_answer(None).await.map_err(anyerr)?;
        peer.pc.set_local_description(answer).await.map_err(anyerr)?;
        let local = peer.gathered_local_sdp().await?;
        send_signal(link, &Signal::Answer(local)).await?;
    }

    let dc = peer.wait_for_open_channel(CHANNEL_OPEN_DEADLINE).await?;
    Ok(peer.into_link(dc))
}

async fn send_signal(link: &mut dyn Link, s: &Signal) -> Result<()> {
    link.send(postcard::to_allocvec(s).map_err(anyerr)?).await
}

async fn recv_signal(link: &mut dyn Link) -> Result<Signal> {
    let bytes = link
        .recv()
        .await?
        .ok_or_else(|| anyerr("webrtc: signaling link closed"))?;
    postcard::from_bytes(&bytes).map_err(anyerr)
}

// ---------------------------------------------------------------------------
// Browser↔native bridge: connect over the SAME WebSocket signaling server the
// browser uses (rooms by connection id), speaking the *browser's JSON protocol*
// (`{"type":"role"|"sdp",...}`) — so a native webrtc-rs peer and a browser
// web-sys peer establish WebRTC with each other. (`docs/planned/transport-negotiation.md`)
// ---------------------------------------------------------------------------

fn sdp_json(sdp: &str) -> String {
    serde_json::json!({ "type": "sdp", "sdp": sdp }).to_string()
}

fn json_field(text: &str, expect_type: &str, field: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    if v.get("type")?.as_str()? != expect_type {
        return None;
    }
    v.get(field)?.as_str().map(str::to_string)
}

/// Timestamped phases of one [`connect_via_signaling_with_phases`] call (signaling
/// join, role, offer/answer, ICE and DTLS state changes, data channel open). Shared and
/// cloneable so a caller that gives up — a timeout drops the connect future — can
/// still say which phase it reached and how long each one took.
#[derive(Clone, Default)]
pub struct SignalingPhases(Arc<std::sync::Mutex<Vec<(String, std::time::Instant)>>>);

impl SignalingPhases {
    fn mark(&self, phase: impl Into<String>) {
        let mut log = self.0.lock().unwrap_or_else(|e| e.into_inner());
        log.push((phase.into(), std::time::Instant::now()));
    }

    /// The phases reached so far, in order.
    pub fn phases(&self) -> Vec<String> {
        let log = self.0.lock().unwrap_or_else(|e| e.into_inner());
        log.iter().map(|(p, _)| p.clone()).collect()
    }

    /// One line, each phase with its offset from `start`: `ws connected +0.004s, role offerer +0.010s, …`.
    pub fn report(&self, start: std::time::Instant) -> String {
        let log = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if log.is_empty() {
            return "no phase reached".to_string();
        }
        let parts: Vec<String> = log
            .iter()
            .map(|(p, t)| format!("{p} +{:.3}s", t.saturating_duration_since(start).as_secs_f64()))
            .collect();
        parts.join(", ")
    }
}

/// Connect to the peer sharing `room` via the WebSocket signaling server at
/// `ws_url`, establishing a WebRTC `Link` (the native end of the browser↔native
/// bridge). The server assigns the offerer role and relays the offer/answer.
pub async fn connect_via_signaling(ws_url: &str, room: &str) -> Result<WebrtcLink> {
    connect_via_signaling_with_phases(ws_url, room, &SignalingPhases::default()).await
}

/// [`connect_via_signaling`], recording each phase it reaches in `phases`.
pub async fn connect_via_signaling_with_phases(
    ws_url: &str,
    room: &str,
    phases: &SignalingPhases,
) -> Result<WebrtcLink> {
    // A `/` before the query is required — `ws://host:port?room=…` has an empty
    // path and yields an invalid HTTP request line (tungstenite won't normalize it).
    let url = format!("{}/?room={room}", ws_url.trim_end_matches('/'));
    let (ws, _) = tokio_tungstenite::connect_async(&url).await.map_err(anyerr)?;
    phases.mark("ws connected");
    let (mut write, mut read) = ws.split();

    // Wait for the server's role assignment.
    let we_offer = loop {
        match read.next().await {
            Some(Ok(WsMessage::Text(t))) => {
                if let Some(role) = json_field(&t, "role", "role") {
                    break role == "offerer";
                }
                if t.contains("room full") || t.contains("capacity") {
                    return Err(anyerr("signaling: room unavailable"));
                }
            }
            Some(Ok(_)) => continue,
            _ => return Err(anyerr("signaling: closed before role")),
        }
    };
    phases.mark(if we_offer { "role offerer" } else { "role answerer" });

    let mut peer = Peer::new(phases, !we_offer).await?;

    if we_offer {
        let dc = peer.pc.create_data_channel(CHANNEL_LABEL, None).await.map_err(anyerr)?;
        pump_channel(dc, peer.sinks.clone());
        let offer = peer.pc.create_offer(None).await.map_err(anyerr)?;
        peer.pc.set_local_description(offer).await.map_err(anyerr)?;
        let local = peer.gathered_local_sdp().await?;
        phases.mark("candidates gathered");
        write.send(WsMessage::text(sdp_json(&local))).await.map_err(anyerr)?;
        phases.mark("offer sent");
        let answer = recv_sdp_ws(&mut read).await?;
        phases.mark("answer received");
        peer.pc
            .set_remote_description(RTCSessionDescription::answer(answer).map_err(anyerr)?)
            .await
            .map_err(anyerr)?;
    } else {
        let offer = recv_sdp_ws(&mut read).await?;
        phases.mark("offer received");
        peer.pc
            .set_remote_description(RTCSessionDescription::offer(offer).map_err(anyerr)?)
            .await
            .map_err(anyerr)?;
        let answer = peer.pc.create_answer(None).await.map_err(anyerr)?;
        peer.pc.set_local_description(answer).await.map_err(anyerr)?;
        let local = peer.gathered_local_sdp().await?;
        phases.mark("candidates gathered");
        write.send(WsMessage::text(sdp_json(&local))).await.map_err(anyerr)?;
        phases.mark("answer sent");
    }

    let dc = peer.wait_for_open_channel(CHANNEL_OPEN_DEADLINE).await?;
    phases.mark("data channel open");
    Ok(peer.into_link(dc))
}

async fn recv_sdp_ws<S>(read: &mut S) -> Result<String>
where
    S: StreamExt<Item = std::result::Result<WsMessage, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        match read.next().await {
            Some(Ok(WsMessage::Text(t))) => {
                if let Some(sdp) = json_field(&t, "sdp", "sdp") {
                    return Ok(sdp);
                }
                if t.contains("peer-left") {
                    return Err(anyerr("signaling: peer left"));
                }
            }
            Some(Ok(_)) => continue,
            _ => return Err(anyerr("signaling: closed during sdp exchange")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::mock_pair;

    /// Two `webrtc-rs` peers establish a real data channel over a mock signaling
    /// pair (standing in for the iroh link) and exchange a message — exercises the
    /// full offer/answer + the `WebrtcLink` over host candidates.
    #[tokio::test]
    async fn establishes_and_carries_a_message() {
        let (mut sa, mut sb) = mock_pair();
        let (ra, rb) = tokio::join!(
            upgrade_to_webrtc(&mut sa, true),
            upgrade_to_webrtc(&mut sb, false),
        );
        let mut la = ra.expect("offerer established");
        let mut lb = rb.expect("answerer established");

        la.send(b"hello over webrtc".to_vec()).await.unwrap();
        let got = lb.recv().await.unwrap().expect("message arrives");
        assert_eq!(got, b"hello over webrtc");

        // And the other direction.
        lb.send(b"reply".to_vec()).await.unwrap();
        assert_eq!(la.recv().await.unwrap().unwrap(), b"reply");
    }

    /// `connect_via_signaling_with_phases` records each phase in order on both
    /// sides, ending with the open data channel, and `report` lists them with
    /// their offsets.
    #[cfg(feature = "ws")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn signaling_connect_records_its_phases_in_order() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("ws://{}/", listener.local_addr().unwrap());
        tokio::spawn(crate::app::signal::serve_on(listener));
        let start = std::time::Instant::now();
        let (pa, pb) = (SignalingPhases::default(), SignalingPhases::default());
        let (ra, rb) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(
                connect_via_signaling_with_phases(&url, "phases", &pa),
                connect_via_signaling_with_phases(&url, "phases", &pb)
            )
        })
        .await
        .unwrap_or_else(|_| panic!("A: {}\nB: {}", pa.report(start), pb.report(start)));
        ra.expect("A connects");
        rb.expect("B connects");

        // The server picks who offers; ICE and DTLS state changes land in between, so keep
        // only the signaling phases to check the order.
        let signaling = |p: &SignalingPhases| -> Vec<String> {
            p.phases().into_iter().filter(|s| !s.starts_with("ice ") && !s.starts_with("dtls ")).collect()
        };
        let (offerer, answerer) = if pa.phases().iter().any(|p| p == "role offerer") { (&pa, &pb) } else { (&pb, &pa) };
        assert_eq!(
            signaling(offerer),
            ["ws connected", "role offerer", "candidates gathered", "offer sent", "answer received", "data channel open"]
        );
        assert_eq!(
            signaling(answerer),
            ["ws connected", "role answerer", "offer received", "candidates gathered", "answer sent", "data channel open"]
        );
        assert!(pa.phases().iter().any(|p| p == "ice connected"), "A: {}", pa.report(start));
        assert!(pb.phases().iter().any(|p| p == "ice connected"), "B: {}", pb.report(start));
        assert!(pa.phases().iter().any(|p| p == "dtls connected"), "A: {}", pa.report(start));
        assert!(pb.phases().iter().any(|p| p == "dtls connected"), "B: {}", pb.report(start));
        let report = offerer.report(start);
        assert!(report.starts_with("ws connected +") && report.ends_with('s'), "{report}");
        assert_eq!(SignalingPhases::default().report(start), "no phase reached");
    }

    /// Run the offer/answer between two in-process peers directly (no signaling link).
    async fn exchange_descriptions(offerer: &mut Peer, answerer: &mut Peer) {
        let offer = offerer.pc.create_offer(None).await.unwrap();
        offerer.pc.set_local_description(offer).await.unwrap();
        let offer = offerer.gathered_local_sdp().await.unwrap();
        answerer.pc.set_remote_description(RTCSessionDescription::offer(offer).unwrap()).await.unwrap();
        let answer = answerer.pc.create_answer(None).await.unwrap();
        answerer.pc.set_local_description(answer).await.unwrap();
        let answer = answerer.gathered_local_sdp().await.unwrap();
        offerer.pc.set_remote_description(RTCSessionDescription::answer(answer).unwrap()).await.unwrap();
    }

    /// The channel opens well within one ICE keep-alive interval of ICE connecting
    /// on both sides. Without the driver wakes it waits for the keep-alive tick
    /// twice (the SCTP INIT, then the channel's DCEP open; webrtc-rs #986), so it
    /// opens more than [`ICE_KEEPALIVE`] after ICE connects.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn channel_opens_within_a_keepalive_interval_of_ice_connecting() {
        let mut offerer = Peer::new(&SignalingPhases::default(), false).await.unwrap();
        let mut answerer = Peer::new(&SignalingPhases::default(), true).await.unwrap();
        let dc = offerer.pc.create_data_channel(CHANNEL_LABEL, None).await.unwrap();
        pump_channel(dc, offerer.sinks.clone());
        let mut ice_connected = offerer.ice_connected.clone();
        let ice_connected_at = tokio::spawn(async move {
            ice_connected.wait_for(|c| *c).await.unwrap();
            std::time::Instant::now()
        });
        exchange_descriptions(&mut offerer, &mut answerer).await;

        let (a, b) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(
                offerer.wait_for_open_channel(CHANNEL_OPEN_DEADLINE),
                answerer.wait_for_open_channel(CHANNEL_OPEN_DEADLINE)
            )
        })
        .await
        .expect("both channels open");
        let open_after_ice = ice_connected_at.await.unwrap().elapsed();
        a.expect("offerer's channel opens");
        b.expect("answerer's channel opens");
        assert!(open_after_ice < ICE_KEEPALIVE, "channel open {open_after_ice:?} after ICE connected");
    }

    /// A connect whose data channel never reports open must fail once
    /// `deadline` has passed after ICE connected, naming the transport states,
    /// rather than wait forever. The answerer here never wires its incoming
    /// channel, so its `ready` queue stays empty while ICE, DTLS and SCTP come up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn channel_not_open_by_the_deadline_after_ice_fails_with_the_transport_states() {
        let mut offerer = Peer::new(&SignalingPhases::default(), false).await.unwrap();
        let mut answerer = Peer::new(&SignalingPhases::default(), false).await.unwrap();
        let _dc = offerer.pc.create_data_channel(CHANNEL_LABEL, None).await.unwrap();
        exchange_descriptions(&mut offerer, &mut answerer).await;

        let waited = tokio::time::timeout(
            Duration::from_secs(30),
            answerer.wait_for_open_channel(Duration::from_millis(500)),
        )
        .await
        .expect("the deadline ends the wait");
        let err = waited.err().expect("no channel was delivered").to_string();
        assert!(
            err.starts_with("webrtc: data channel not open 0.5 s after ICE connected (ice connected, dtls "),
            "{err}"
        );
        assert!(err.contains(", sctp "), "{err}");
    }

    /// A connection that fails before the data channel opens ends the wait with
    /// an error, even though ICE never connected. The answerer here closes right
    /// after the offer/answer, so the offerer's connectivity checks go unanswered
    /// until ICE gives up and the connection fails. (A local `close()` can't stand
    /// in: webrtc-rs stops the connection's driver without reporting `Closed`.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn connection_failed_before_the_channel_opens_fails_instead_of_hanging() {
        let mut offerer = Peer::new(&SignalingPhases::default(), false).await.unwrap();
        let mut answerer = Peer::new(&SignalingPhases::default(), true).await.unwrap();
        let dc = offerer.pc.create_data_channel(CHANNEL_LABEL, None).await.unwrap();
        pump_channel(dc, offerer.sinks.clone());
        exchange_descriptions(&mut offerer, &mut answerer).await;
        answerer.pc.close().await.unwrap();

        let waited = tokio::time::timeout(
            Duration::from_secs(30),
            offerer.wait_for_open_channel(CHANNEL_OPEN_DEADLINE),
        )
        .await
        .expect("the failed connection ends the wait");
        let err = waited.err().expect("no channel was delivered").to_string();
        assert!(err.starts_with("webrtc: the connection failed before the data channel opened (ice "), "{err}");
    }

    /// Closing the data channel must surface as EOF (`Ok(None)`) on both ends,
    /// not leave `recv` hanging on a queue whose sender the channel's pump keeps alive.
    ///
    /// This covers the channel-close half of the latch only; the connection
    /// reaching `Failed` is covered above.
    #[tokio::test]
    async fn closing_the_channel_ends_recv_on_both_ends() {
        let (mut sa, mut sb) = mock_pair();
        let (ra, rb) = tokio::join!(
            upgrade_to_webrtc(&mut sa, true),
            upgrade_to_webrtc(&mut sb, false),
        );
        let mut la = ra.expect("offerer established");
        let mut lb = rb.expect("answerer established");

        la.done().await.unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(10), la.recv()).await,
            Ok(Ok(None))
        ));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(10), lb.recv()).await,
            Ok(Ok(None))
        ));
    }
}
