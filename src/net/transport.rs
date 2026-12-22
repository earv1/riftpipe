//! Real iroh 1.0 transport (DESIGN.md §5/§11). Implements `net::Link` over a QUIC
//! bidirectional stream with length-prefixed framing, plus helpers to bind
//! endpoints and obtain accept/connect links. The sync logic on top is the same
//! `sync::sync_full` the mock transport uses.

use std::time::Duration;

use std::sync::atomic::Ordering;
use std::sync::Arc;

use async_trait::async_trait;
use bytes::{Buf, BytesMut};
use iroh::endpoint::{presets, Connection, PortmapperConfig, QuicTransportConfig, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayConfig, RelayMap, RelayMode, RelayUrl};
use iroh::address_lookup::{PkarrPublisher, PkarrResolver};
use url::Url;
use tokio::io::AsyncWriteExt;

use crate::net::{anyerr, Counters, Link, Result};

/// Application-layer protocol id — peers must agree on this to connect.
pub const ALPN: &[u8] = b"riftpipe/0";

/// QUIC liveness tuning: send keep-alives every 2s and time a connection out
/// after 6s of silence, so a vanished peer is detected quickly (the default is
/// ~30s) — which is what makes reconnection feel responsive.
fn quic_config() -> QuicTransportConfig {
    QuicTransportConfig::builder()
        .keep_alive_interval(Duration::from_secs(2))
        .max_idle_timeout(Some(
            Duration::from_secs(6).try_into().expect("valid idle timeout"),
        ))
        .default_path_keep_alive_interval(Duration::from_secs(2))
        .default_path_max_idle_timeout(Duration::from_secs(6))
        .build()
}

/// Pin the native mesh's existing iroh default so its address lookup can use
/// the same deadline: iroh 1.5's `QuicTransportConfigBuilder::new` leaves
/// `noq_proto::TransportConfig::default().max_idle_timeout` at 30 seconds.
pub(super) const MESH_QUIC_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

#[cfg(feature = "mesh")]
pub(crate) fn mesh_quic_config() -> QuicTransportConfig {
    QuicTransportConfig::builder()
        .max_idle_timeout(Some(MESH_QUIC_IDLE_TIMEOUT.try_into().expect("valid mesh idle timeout")))
        .build()
}

/// iroh's portmapper (UPnP / PCP / NAT-PMP probes of the gateway every ~20–26 s, 2–4 sockets
/// each time) for every endpoint riftpipe binds: on by default, off with
/// `RIFTPIPE_PORTMAPPER=off` (or `0`/`false`/`no`/`disabled`). A server install (a pod) has no
/// UPnP/PCP gateway, so the probes are pure cost there; a home host behind a UPnP router keeps
/// the default to get direct-path port mappings.
pub fn portmapper_config() -> PortmapperConfig {
    portmapper_from(std::env::var("RIFTPIPE_PORTMAPPER").ok().as_deref())
}

fn portmapper_from(v: Option<&str>) -> PortmapperConfig {
    match v.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("off" | "0" | "false" | "no" | "disabled") => PortmapperConfig::Disabled,
        _ => PortmapperConfig::default(),
    }
}

/// Where an endpoint's relay and address lookup point. The default (both `None`) is n0's: its public
/// relays and its DNS. [`IrohNet::from_env`] reads it from the environment, so a whole process — and
/// every `riftpipe` it spawns — can run without n0; the gate does (`deploy/ci/hermetic-net.sh`, docs/ci.md).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct IrohNet {
    /// `RIFTPIPE_IROH_RELAY`: the only iroh relay endpoints use (no QUIC address discovery).
    pub relay: Option<RelayUrl>,
    /// `RIFTPIPE_IROH_PKARR`: the pkarr relay endpoints publish their address at and resolve
    /// others' at, in place of n0's DNS.
    pub pkarr: Option<Url>,
}

impl IrohNet {
    pub fn from_env() -> Self {
        Self::from_vars(
            std::env::var("RIFTPIPE_IROH_RELAY").ok().as_deref(),
            std::env::var("RIFTPIPE_IROH_PKARR").ok().as_deref(),
        )
    }

    /// Unset, empty or blank = `None`; a value that isn't an `http(s)://` URL is ignored with a warning.
    fn from_vars(relay: Option<&str>, pkarr: Option<&str>) -> Self {
        IrohNet {
            relay: http_url("RIFTPIPE_IROH_RELAY", relay).map(RelayUrl::from),
            pkarr: http_url("RIFTPIPE_IROH_PKARR", pkarr),
        }
    }
    /// Override the iroh relay URL (accepts any `http(s)://` [`Url`]).
    pub fn with_relay(mut self, url: Url) -> Self {
        self.relay = Some(RelayUrl::from(url));
        self
    }

    /// Override the pkarr relay URL.
    pub fn with_pkarr(mut self, url: Url) -> Self {
        self.pkarr = Some(url);
        self
    }

    /// An endpoint builder with its crypto provider, relays and address lookup (the caller adds the
    /// rest). `lookup` = publish our address and resolve peers' by EndpointId: the `n0`/`both`
    /// discovery modes, and share/join.
    /// - Nothing set: `presets::N0` if `lookup`, else `presets::Minimal` with n0's relays.
    /// - `relay` set: that relay only; else n0's relays.
    /// - `lookup` and `pkarr` set: a pkarr publisher + resolver at `pkarr`. `lookup` with a `relay` but
    ///   no `pkarr`: no address lookup (a local relay never pairs with n0's DNS).
    pub fn builder(&self, lookup: bool) -> iroh::endpoint::Builder {
        if self.relay.is_none() && self.pkarr.is_none() {
            return if lookup {
                Endpoint::builder(presets::N0)
            } else {
                Endpoint::builder(presets::Minimal).relay_mode(iroh::endpoint::default_relay_mode())
            };
        }
        let relays = match &self.relay {
            Some(url) => RelayMode::Custom(RelayMap::from(RelayConfig::new(url.clone(), None))),
            None => iroh::endpoint::default_relay_mode(),
        };
        let mut b = Endpoint::builder(presets::Minimal).relay_mode(relays);
        if let (true, Some(pkarr)) = (lookup, &self.pkarr) {
            b = b
                .address_lookup(PkarrPublisher::builder(pkarr.clone()))
                .address_lookup(PkarrResolver::builder(pkarr.clone()));
        }
        b
    }
}

/// `v` as an `http(s)://` URL; `None` if unset or blank, and (with a warning naming `var`) if not one.
fn http_url(var: &str, v: Option<&str>) -> Option<Url> {
    let v = v.map(str::trim).filter(|v| !v.is_empty())?;
    match Url::parse(v) {
        Ok(u) if matches!(u.scheme(), "http" | "https") => Some(u),
        _ => {
            eprintln!("[riftpipe] ignoring {var}={v}: not an http(s) URL");
            None
        }
    }
}

/// Bind an endpoint that accepts incoming riftpipe connections.
pub async fn bind_accept() -> Result<Endpoint> {
    IrohNet::from_env().builder(true)
        .portmapper_config(portmapper_config())
        .alpns(vec![ALPN.to_vec()])
        .transport_config(quic_config())
        .bind()
        .await
        .map_err(anyerr)
}

/// Bind an endpoint used to dial out.
pub async fn bind_connect() -> Result<Endpoint> {
    IrohNet::from_env().builder(true)
        .portmapper_config(portmapper_config())
        .transport_config(quic_config())
        .bind()
        .await
        .map_err(anyerr)
}

/// This endpoint's dialable address. Waits briefly for the socket's direct
/// addresses so loopback works without relay/discovery.
pub async fn local_addr(endpoint: &Endpoint) -> EndpointAddr {
    for _ in 0..100 {
        let addr = endpoint.addr();
        if !addr.addrs.is_empty() {
            return addr;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    endpoint.addr()
}

/// Accept one incoming connection and turn its first bi-stream into a `Link`.
pub async fn accept_link(endpoint: &Endpoint) -> Result<IrohLink> {
    let incoming = endpoint
        .accept()
        .await
        .ok_or_else(|| anyerr("endpoint closed"))?;
    let conn = incoming.await.map_err(anyerr)?;
    let (send, recv) = conn.accept_bi().await.map_err(anyerr)?;
    Ok(IrohLink { conn, send, recv, frames: FrameBuf::default() })
}

/// Dial `addr` and open a bi-stream `Link`.
pub async fn connect_link(endpoint: &Endpoint, addr: EndpointAddr) -> Result<IrohLink> {
    let conn = endpoint.connect(addr, ALPN).await.map_err(anyerr)?;
    let (send, recv) = conn.open_bi().await.map_err(anyerr)?;
    Ok(IrohLink { conn, send, recv, frames: FrameBuf::default() })
}

/// A `Link` over a QUIC bidirectional stream. Messages are framed as a u32
/// little-endian length followed by that many bytes. Holds the `Connection` so
/// it stays open until the link is dropped.
pub struct IrohLink {
    conn: Connection,
    send: SendStream,
    recv: RecvStream,
    frames: FrameBuf,
}

/// Inbound bytes not yet returned as a whole frame. Lives in the link (not in
/// a `recv` future's locals) so `recv` is **cancel-safe**: the session's
/// `select!` drops an in-flight `recv` on every timer tick, and a frame read
/// halfway must survive that, or the length-prefixed framing desyncs.
#[derive(Default)]
struct FrameBuf {
    pending: BytesMut,
}

/// Max bytes pulled from the stream per read.
const READ_CHUNK: usize = 64 * 1024;

impl FrameBuf {
    /// Split off the next complete `u32 LE length + body` frame, if buffered.
    fn take_frame(&mut self) -> Option<Vec<u8>> {
        let len: [u8; 4] = self.pending.get(..4)?.try_into().ok()?;
        let n = u32::from_le_bytes(len) as usize;
        if self.pending.len() < 4 + n {
            return None;
        }
        self.pending.advance(4);
        Some(self.pending.split_to(n).to_vec())
    }

    /// Next frame from `recv`. Cancel-safe: the only await is
    /// `RecvStream::read_chunk` (documented cancel-safe), and its bytes are
    /// appended to `pending` before anything else can be dropped. A clean end
    /// of stream (or a read error) between frames is `Ok(None)`, as before;
    /// inside a frame it is an error (truncated frame).
    async fn next(&mut self, recv: &mut RecvStream) -> Result<Option<Vec<u8>>> {
        loop {
            if let Some(f) = self.take_frame() {
                return Ok(Some(f));
            }
            match recv.read_chunk(READ_CHUNK).await {
                Ok(Some(chunk)) => self.pending.extend_from_slice(&chunk),
                Ok(None) | Err(_) if self.pending.is_empty() => return Ok(None),
                Ok(None) => return Err(anyerr("iroh link: stream ended mid-frame")),
                Err(e) => return Err(anyerr(e)),
            }
        }
    }
}

impl IrohLink {
    /// The peer's endpoint id (for `connection_kind` lookups).
    pub fn remote_id(&self) -> EndpointId {
        self.conn.remote_id()
    }

    /// Split into independent send/recv halves for event-driven sync — so a peer
    /// can push (on a local change) and pull (on arrival) concurrently, instead
    /// of lockstep rounds. `counters` is shared with the metrics writer.
    pub fn into_halves(self, counters: Arc<Counters>) -> (IrohSink, IrohSource) {
        (
            IrohSink {
                _conn: self.conn,
                send: self.send,
                counters: counters.clone(),
            },
            IrohSource {
                recv: self.recv,
                frames: self.frames,
                counters,
            },
        )
    }
}

/// Send half of a split iroh link.
pub struct IrohSink {
    _conn: Connection, // keep the connection alive while either half lives
    send: SendStream,
    counters: Arc<Counters>,
}

/// Receive half of a split iroh link.
pub struct IrohSource {
    recv: RecvStream,
    frames: FrameBuf,
    counters: Arc<Counters>,
}

#[async_trait]
impl crate::net::Sink for IrohSink {
    async fn send(&mut self, msg: Vec<u8>) -> Result<()> {
        self.counters
            .sent
            .fetch_add(msg.len() as u64, Ordering::Relaxed);
        let len = (msg.len() as u32).to_le_bytes();
        self.send.write_all(&len).await.map_err(anyerr)?;
        self.send.write_all(&msg).await.map_err(anyerr)?;
        self.send.flush().await.map_err(anyerr)?;
        Ok(())
    }

    /// Signal end-of-data so the last message is delivered before drop.
    async fn finish(&mut self) {
        let _ = self.send.finish();
    }
}

#[async_trait]
impl crate::net::Source for IrohSource {
    /// Await the next message — costs zero traffic/CPU while none arrives.
    /// Cancel-safe (see [`FrameBuf`]).
    async fn recv(&mut self) -> Result<Option<Vec<u8>>> {
        let msg = self.frames.next(&mut self.recv).await?;
        if let Some(b) = &msg {
            self.counters.recv.fetch_add(b.len() as u64, Ordering::Relaxed);
        }
        Ok(msg)
    }
}

#[async_trait]
impl Link for IrohLink {
    async fn send(&mut self, msg: Vec<u8>) -> Result<()> {
        let len = (msg.len() as u32).to_le_bytes();
        self.send.write_all(&len).await.map_err(anyerr)?;
        self.send.write_all(&msg).await.map_err(anyerr)?;
        self.send.flush().await.map_err(anyerr)?;
        Ok(())
    }

    async fn recv(&mut self) -> Result<Option<Vec<u8>>> {
        // A clean stream end between frames is `None`. Cancel-safe.
        self.frames.next(&mut self.recv).await
    }

    async fn done(&mut self) -> Result<()> {
        // Signal end-of-data so our buffered messages are delivered reliably
        // (without this, dropping the SendStream resets it and the last message
        // is lost). Then read to EOF as a barrier so we don't tear down the
        // connection before the peer has consumed what we sent.
        self.send.finish().ok();
        let mut sink = [0u8; 64];
        // Drain any trailing bytes (none expected) until peer finishes / stream ends.
        while let Ok(Some(_)) = self.recv.read(&mut sink).await {}
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `RIFTPIPE_PORTMAPPER`: unset or anything else keeps iroh's default (on); `off` and its
    /// spellings turn it off.
    #[test]
    fn portmapper_is_on_unless_switched_off() {
        for v in [None, Some(""), Some("on"), Some("1"), Some("yes")] {
            assert!(matches!(portmapper_from(v), PortmapperConfig::Enabled { .. }), "{v:?}");
        }
        for v in ["off", "OFF", " 0 ", "false", "no", "disabled"] {
            assert!(matches!(portmapper_from(Some(v)), PortmapperConfig::Disabled), "{v:?}");
        }
    }


    /// `RIFTPIPE_IROH_RELAY` / `RIFTPIPE_IROH_PKARR`: blank = unset; only http(s) URLs count.
    #[test]
    fn iroh_net_reads_http_urls_only() {
        assert_eq!(IrohNet::from_vars(None, None), IrohNet::default());
        assert_eq!(IrohNet::from_vars(Some(""), Some("  ")), IrohNet::default());
        let n = IrohNet::from_vars(Some("http://127.0.0.1:3340"), Some(" http://127.0.0.1:8791 "));
        assert_eq!(n.relay.as_ref().map(|u| u.to_string()).as_deref(), Some("http://127.0.0.1:3340/"));
        assert_eq!(n.pkarr.as_ref().map(|u| u.as_str()), Some("http://127.0.0.1:8791/"));
        assert_eq!(IrohNet::from_vars(Some("ftp://x"), Some("not a url")), IrohNet::default());
    }

    /// The pkarr publisher + resolver replace n0's DNS only when asked for a lookup, and a local relay
    /// without a pkarr URL gets no lookup at all.
    #[tokio::test(flavor = "multi_thread")]
    async fn iroh_net_lookup_follows_relay_and_pkarr() {
        let relay: RelayUrl = "http://127.0.0.1:9".parse().unwrap();
        let pkarr: Url = "http://127.0.0.1:9".parse().unwrap();
        let services = |net: IrohNet, lookup: bool| async move {
            let ep = net
                .builder(lookup)
                .relay_mode(RelayMode::Disabled)
                .address_lookup(iroh::address_lookup::MemoryLookup::new())
                .bind()
                .await
                .expect("bind");
            let n = ep.address_lookup().expect("open").len();
            ep.close().await;
            n
        };
        let both = IrohNet { relay: Some(relay.clone()), pkarr: Some(pkarr) };
        assert_eq!(services(both.clone(), true).await, 3, "MemoryLookup + pkarr publisher + resolver");
        assert_eq!(services(both, false).await, 1, "no lookup asked for: only the MemoryLookup");
        let relay_only = IrohNet { relay: Some(relay), pkarr: None };
        assert_eq!(services(relay_only, true).await, 1, "a local relay never pairs with n0's DNS");
    }

    /// Frames reassemble across arbitrary chunk boundaries — including a split
    /// inside the length prefix — and nothing is consumed until a frame is
    /// whole (what makes a cancelled `recv` lossless).
    #[test]
    fn frame_buf_reassembles_across_chunk_boundaries() {
        let mut wire = Vec::new();
        for body in [&b"hello"[..], b"", b"a longer third frame"] {
            wire.extend_from_slice(&(body.len() as u32).to_le_bytes());
            wire.extend_from_slice(body);
        }
        for step in 1..=wire.len() {
            let mut fb = FrameBuf::default();
            let mut got = Vec::new();
            for chunk in wire.chunks(step) {
                fb.pending.extend_from_slice(chunk);
                while let Some(f) = fb.take_frame() {
                    got.push(f);
                }
            }
            assert_eq!(got, vec![b"hello".to_vec(), Vec::new(), b"a longer third frame".to_vec()], "step {step}");
            assert!(fb.pending.is_empty());
        }
    }
}
