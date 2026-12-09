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
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message as WsMessage;

use webrtc::api::media_engine::MediaEngine;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::api::APIBuilder;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::RTCDataChannel;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;

use crate::net::{anyerr, Counters, Link, Result};

/// Label for the single data channel a session uses.
const CHANNEL_LABEL: &str = "riftpipe";

/// ICE liveness timeouts (webrtc-rs defaults: 5 s disconnected / 25 s failed /
/// 2 s keepalive). Tighter, so a vanished peer drives the connection to
/// `Failed` — and the link to EOF — within seconds instead of half a minute.
const ICE_DISCONNECTED: Duration = Duration::from_secs(3);
const ICE_FAILED: Duration = Duration::from_secs(7);
const ICE_KEEPALIVE: Duration = Duration::from_secs(1);

/// How long the DTLS handshake, the SCTP association and the data channel's
/// opening may take once ICE has connected (on loopback they take ~30 ms). A
/// connect still waiting after that fails with the transport states, instead of
/// hanging: webrtc-rs only logs an SCTP start error, and a stalled handshake has
/// no timeout of its own (tk_16d1e086: one such hang on hal in ~3,500 runs).
const CHANNEL_OPEN_DEADLINE: Duration = Duration::from_secs(15);

/// Signaling exchanged over the iroh link to broker the WebRTC channel.
#[derive(Serialize, Deserialize)]
enum Signal {
    /// Full SDP offer with gathered candidates (non-trickle).
    Offer(String),
    /// Full SDP answer with gathered candidates.
    Answer(String),
}

/// A [`Link`] over an established WebRTC `RTCDataChannel`. Outbound writes go
/// straight to the channel; inbound messages are pumped from the channel's
/// `on_message` callback into a queue that `recv` drains. Holds the peer
/// connection so it stays alive for the link's lifetime.
pub struct WebrtcLink {
    _pc: Arc<RTCPeerConnection>,
    dc: Arc<RTCDataChannel>,
    inbound: mpsc::Receiver<Vec<u8>>,
    closed: watch::Receiver<bool>,
}

#[async_trait]
impl Link for WebrtcLink {
    async fn send(&mut self, msg: Vec<u8>) -> Result<()> {
        self.dc.send(&Bytes::from(msg)).await.map_err(anyerr)?;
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
    _pc: Arc<RTCPeerConnection>, // keep the connection alive while either half lives
    dc: Arc<RTCDataChannel>,
    counters: Arc<Counters>,
}

/// Receive half of a split WebRTC link.
pub struct WebrtcSource {
    _pc: Arc<RTCPeerConnection>,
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
        self.dc.send(&Bytes::from(msg)).await.map_err(anyerr)?;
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

/// Build a peer connection with the configured ICE servers. With
/// `RIFTPIPE_FORCE_RELAY` set, ICE is restricted to **relay (TURN) candidates
/// only** — host and srflx are banned, so the peers must traverse the TURN server.
/// This exercises the worst-case (symmetric/CGNAT) path on a single machine.
async fn new_peer_connection() -> Result<Arc<RTCPeerConnection>> {
    use webrtc::peer_connection::policy::ice_transport_policy::RTCIceTransportPolicy;
    let mut se = SettingEngine::default();
    se.set_ice_timeouts(Some(ICE_DISCONNECTED), Some(ICE_FAILED), Some(ICE_KEEPALIVE));
    let api = APIBuilder::new()
        .with_media_engine(MediaEngine::default())
        .with_setting_engine(se)
        .build();
    let config = RTCConfiguration {
        ice_servers: ice_servers(),
        ice_transport_policy: if std::env::var("RIFTPIPE_FORCE_RELAY").is_ok() {
            RTCIceTransportPolicy::Relay
        } else {
            RTCIceTransportPolicy::default()
        },
        ..Default::default()
    };
    let pc = api.new_peer_connection(config).await.map_err(anyerr)?;
    Ok(Arc::new(pc))
}

/// "This link is dead" latch: set by the data channel's `on_close` (wired in
/// `wire_channel`) and by the peer connection reaching Failed/Closed. Needed
/// because the inbound queue's senders live in the channel's `on_message`
/// closure, which the channel keeps alive — so the queue alone never closes.
fn closed_latch(pc: &Arc<RTCPeerConnection>) -> (Arc<watch::Sender<bool>>, watch::Receiver<bool>) {
    let (tx, rx) = watch::channel(false);
    let tx = Arc::new(tx);
    let tx_pc = tx.clone();
    pc.on_peer_connection_state_change(Box::new(move |s: RTCPeerConnectionState| {
        if matches!(s, RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed) {
            tx_pc.send_replace(true);
        }
        Box::pin(async {})
    }));
    (tx, rx)
}

/// Record ICE and DTLS state changes in `phases`; the returned latch turns true
/// once ICE has connected, which starts [`CHANNEL_OPEN_DEADLINE`].
fn watch_transport_states(pc: &RTCPeerConnection, phases: &SignalingPhases) -> watch::Receiver<bool> {
    use webrtc::ice_transport::ice_connection_state::RTCIceConnectionState;
    let (connected_tx, connected_rx) = watch::channel(false);
    let ice_phases = phases.clone();
    pc.on_ice_connection_state_change(Box::new(move |s: RTCIceConnectionState| {
        ice_phases.mark(format!("ice {s}"));
        if matches!(s, RTCIceConnectionState::Connected | RTCIceConnectionState::Completed) {
            connected_tx.send_replace(true);
        }
        Box::pin(async {})
    }));
    let dtls_phases = phases.clone();
    pc.dtls_transport().on_state_change(Box::new(move |s| {
        dtls_phases.mark(format!("dtls {s}"));
        Box::pin(async {})
    }));
    connected_rx
}

/// Where a connection stands below the data channel: `ice connected, dtls connecting, sctp connecting`.
fn transport_states(pc: &RTCPeerConnection) -> String {
    format!(
        "ice {}, dtls {}, sctp {}",
        pc.ice_connection_state(),
        pc.dtls_transport().state(),
        pc.sctp().state()
    )
}

/// The data channel once it opens. Fails, naming the transport states it stalled
/// in, when the connection fails or closes first (`closed`), or when the channel
/// is still not open `deadline` after ICE connected (`ice_connected`).
async fn wait_for_open_channel(
    pc: &RTCPeerConnection,
    ready: &mut mpsc::Receiver<Arc<RTCDataChannel>>,
    mut closed: watch::Receiver<bool>,
    mut ice_connected: watch::Receiver<bool>,
    deadline: Duration,
) -> Result<Arc<RTCDataChannel>> {
    let deadline_after_ice = async {
        if ice_connected.wait_for(|c| *c).await.is_err() {
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(deadline).await;
    };
    tokio::select! {
        biased;
        dc = ready.recv() => dc.ok_or_else(|| anyerr("webrtc: data channel never opened")),
        Ok(_) = closed.wait_for(|c| *c) => Err(anyerr(format!(
            "webrtc: the connection failed before the data channel opened ({})",
            transport_states(pc)
        ))),
        _ = deadline_after_ice => Err(anyerr(format!(
            "webrtc: data channel not open {} s after ICE connected ({})",
            deadline.as_secs_f64(),
            transport_states(pc)
        ))),
    }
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

/// Wire a data channel's callbacks: `on_message` → inbound queue, `on_open` →
/// deliver the (now usable) channel through `ready`, `on_close` → set the
/// `closed` latch. The senders are clonable, so this works whether called
/// directly (offerer) or inside the `on_data_channel` `FnMut` (answerer).
fn wire_channel(
    dc: &Arc<RTCDataChannel>,
    inbound: mpsc::Sender<Vec<u8>>,
    ready: mpsc::Sender<Arc<RTCDataChannel>>,
    closed: Arc<watch::Sender<bool>>,
) {
    dc.on_close(Box::new(move || {
        closed.send_replace(true);
        Box::pin(async {})
    }));
    let dc_for_open = dc.clone();
    dc.on_open(Box::new(move || {
        let ready = ready.clone();
        let dc = dc_for_open.clone();
        Box::pin(async move {
            let _ = ready.send(dc).await;
        })
    }));
    dc.on_message(Box::new(move |msg: DataChannelMessage| {
        let inbound = inbound.clone();
        Box::pin(async move {
            let _ = inbound.send(msg.data.to_vec()).await;
        })
    }));
}

/// Establish a WebRTC `Link` over the signaling `link`. `we_offer` (from
/// [`crate::net::negotiate::Outcome`]) makes this side the offerer; exactly one
/// peer offers. Returns once the data channel is open.
pub async fn upgrade_to_webrtc(link: &mut dyn Link, we_offer: bool) -> Result<WebrtcLink> {
    let pc = new_peer_connection().await?;
    let ice_connected = watch_transport_states(&pc, &SignalingPhases::default());
    let (closed_tx, closed_rx) = closed_latch(&pc);
    let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(256);
    let (ready_tx, mut ready_rx) = mpsc::channel::<Arc<RTCDataChannel>>(1);

    if we_offer {
        let dc = pc
            .create_data_channel(CHANNEL_LABEL, None)
            .await
            .map_err(anyerr)?;
        wire_channel(&dc, in_tx, ready_tx, closed_tx.clone());

        let offer = pc.create_offer(None).await.map_err(anyerr)?;
        pc.set_local_description(offer).await.map_err(anyerr)?;
        wait_for_ice(&pc).await;
        let local = pc
            .local_description()
            .await
            .ok_or_else(|| anyerr("webrtc: no local description after gathering"))?;
        send_signal(link, &Signal::Offer(local.sdp)).await?;

        match recv_signal(link).await? {
            Signal::Answer(sdp) => {
                let answer = RTCSessionDescription::answer(sdp).map_err(anyerr)?;
                pc.set_remote_description(answer).await.map_err(anyerr)?;
            }
            _ => return Err(anyerr("webrtc: expected answer, got offer")),
        }
    } else {
        // The channel arrives via `on_data_channel`; wire it as it appears.
        let in_tx2 = in_tx.clone();
        let ready_tx2 = ready_tx.clone();
        let closed2 = closed_tx.clone();
        pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
            let inbound = in_tx2.clone();
            let ready = ready_tx2.clone();
            let closed = closed2.clone();
            Box::pin(async move {
                wire_channel(&dc, inbound, ready, closed);
            })
        }));

        match recv_signal(link).await? {
            Signal::Offer(sdp) => {
                let offer = RTCSessionDescription::offer(sdp).map_err(anyerr)?;
                pc.set_remote_description(offer).await.map_err(anyerr)?;
            }
            _ => return Err(anyerr("webrtc: expected offer, got answer")),
        }
        let answer = pc.create_answer(None).await.map_err(anyerr)?;
        pc.set_local_description(answer).await.map_err(anyerr)?;
        wait_for_ice(&pc).await;
        let local = pc
            .local_description()
            .await
            .ok_or_else(|| anyerr("webrtc: no local description after gathering"))?;
        send_signal(link, &Signal::Answer(local.sdp)).await?;
    }

    let dc = wait_for_open_channel(&pc, &mut ready_rx, closed_rx.clone(), ice_connected, CHANNEL_OPEN_DEADLINE).await?;
    Ok(WebrtcLink {
        _pc: pc,
        dc,
        inbound: in_rx,
        closed: closed_rx,
    })
}

/// Block until ICE gathering completes (non-trickle), so `local_description`
/// carries every candidate.
async fn wait_for_ice(pc: &RTCPeerConnection) {
    let mut done = pc.gathering_complete_promise().await;
    let _ = done.recv().await;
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

    let pc = new_peer_connection().await?;
    let ice_connected = watch_transport_states(&pc, phases);
    let (closed_tx, closed_rx) = closed_latch(&pc);
    let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>(256);
    let (ready_tx, mut ready_rx) = mpsc::channel::<Arc<RTCDataChannel>>(1);

    if we_offer {
        let dc = pc.create_data_channel(CHANNEL_LABEL, None).await.map_err(anyerr)?;
        wire_channel(&dc, in_tx, ready_tx, closed_tx.clone());
        let offer = pc.create_offer(None).await.map_err(anyerr)?;
        pc.set_local_description(offer).await.map_err(anyerr)?;
        wait_for_ice(&pc).await;
        phases.mark("candidates gathered");
        let local = pc.local_description().await.ok_or_else(|| anyerr("no local sdp"))?;
        write.send(WsMessage::text(sdp_json(&local.sdp))).await.map_err(anyerr)?;
        phases.mark("offer sent");
        let answer = recv_sdp_ws(&mut read).await?;
        phases.mark("answer received");
        pc.set_remote_description(RTCSessionDescription::answer(answer).map_err(anyerr)?)
            .await
            .map_err(anyerr)?;
    } else {
        let in_tx2 = in_tx.clone();
        let ready_tx2 = ready_tx.clone();
        let closed2 = closed_tx.clone();
        pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
            let inbound = in_tx2.clone();
            let ready = ready_tx2.clone();
            let closed = closed2.clone();
            Box::pin(async move {
                wire_channel(&dc, inbound, ready, closed);
            })
        }));
        let offer = recv_sdp_ws(&mut read).await?;
        phases.mark("offer received");
        pc.set_remote_description(RTCSessionDescription::offer(offer).map_err(anyerr)?)
            .await
            .map_err(anyerr)?;
        let answer = pc.create_answer(None).await.map_err(anyerr)?;
        pc.set_local_description(answer).await.map_err(anyerr)?;
        wait_for_ice(&pc).await;
        phases.mark("candidates gathered");
        let local = pc.local_description().await.ok_or_else(|| anyerr("no local sdp"))?;
        write.send(WsMessage::text(sdp_json(&local.sdp))).await.map_err(anyerr)?;
        phases.mark("answer sent");
    }

    let dc = wait_for_open_channel(&pc, &mut ready_rx, closed_rx.clone(), ice_connected, CHANNEL_OPEN_DEADLINE).await?;
    phases.mark("data channel open");
    Ok(WebrtcLink { _pc: pc, dc, inbound: in_rx, closed: closed_rx })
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
    /// full offer/answer + the `WebrtcLink` over loopback host candidates.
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

    /// A connect whose data channel never reports open must fail once
    /// `deadline` has passed after ICE connected, naming the transport states,
    /// rather than wait forever. The answerer here never wires its incoming
    /// channel, so its `ready` queue stays empty while ICE, DTLS and SCTP come up.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn channel_not_open_by_the_deadline_after_ice_fails_with_the_transport_states() {
        let (offerer, answerer) = (new_peer_connection().await.unwrap(), new_peer_connection().await.unwrap());
        let _dc = offerer.create_data_channel(CHANNEL_LABEL, None).await.unwrap();
        let ice_connected = watch_transport_states(&answerer, &SignalingPhases::default());
        let (_closed_tx, closed_rx) = closed_latch(&answerer);
        let (_ready_tx, mut ready_rx) = mpsc::channel::<Arc<RTCDataChannel>>(1);

        let offer = offerer.create_offer(None).await.unwrap();
        offerer.set_local_description(offer).await.unwrap();
        wait_for_ice(&offerer).await;
        answerer.set_remote_description(offerer.local_description().await.unwrap()).await.unwrap();
        let answer = answerer.create_answer(None).await.unwrap();
        answerer.set_local_description(answer).await.unwrap();
        wait_for_ice(&answerer).await;
        offerer.set_remote_description(answerer.local_description().await.unwrap()).await.unwrap();

        let waited = tokio::time::timeout(
            Duration::from_secs(30),
            wait_for_open_channel(&answerer, &mut ready_rx, closed_rx, ice_connected, Duration::from_millis(500)),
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

    /// A connection that closes (or fails) before the data channel opens ends
    /// the wait with an error at once, even though ICE never connected.
    #[tokio::test]
    async fn connection_closed_before_the_channel_opens_fails_instead_of_hanging() {
        let pc = new_peer_connection().await.unwrap();
        let ice_connected = watch_transport_states(&pc, &SignalingPhases::default());
        let (_closed_tx, closed_rx) = closed_latch(&pc);
        let (_ready_tx, mut ready_rx) = mpsc::channel::<Arc<RTCDataChannel>>(1);
        pc.close().await.unwrap();

        let waited = tokio::time::timeout(
            Duration::from_secs(10),
            wait_for_open_channel(&pc, &mut ready_rx, closed_rx, ice_connected, CHANNEL_OPEN_DEADLINE),
        )
        .await
        .expect("the closed latch ends the wait");
        let err = waited.err().expect("no channel was delivered").to_string();
        assert!(err.starts_with("webrtc: the connection failed before the data channel opened (ice "), "{err}");
    }

    /// Closing the data channel must surface as EOF (`Ok(None)`) on both ends,
    /// not leave `recv` hanging on a queue whose senders the channel keeps alive.
    ///
    /// This covers the `on_close` half of the latch only. The other half — the
    /// peer connection reaching `Failed` after ICE consent stops (a vanished
    /// peer) — isn't loopback-testable: both peers live in this process on
    /// host candidates, and there's no hook to silently black-hole one side's
    /// UDP, so `Failed` can't be provoked deterministically. Folder mode's
    /// recv-idle timeout (`sync::folder::RECV_IDLE_TIMEOUT`, paused-time tests)
    /// is the transport-agnostic backstop for that case.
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
