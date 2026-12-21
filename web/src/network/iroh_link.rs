//! iroh in the browser: a relay-brokered `Link`. Browsers can't UDP-hole-punch,
//! so traffic rides n0's public relays (end-to-end encrypted — the relay can't
//! read it). Length-prefixed framing identical to the native `IrohLink`, so the
//! sync layer runs over it unchanged. No signaling server, nothing to host —
//! the connection id in the URL is an iroh ticket (the host's relay address).

use iroh::endpoint::{presets, Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, SecretKey};
use riftpipe_core::security::crypto::BoardSecret;
use wasm_bindgen::prelude::*;

/// ALPN for the browser tree-sync protocol.
pub const ALPN: &[u8] = b"riftpipe/tree/0";

async fn sleep_ms(ms: u32) {
    gloo_timers::future::TimeoutFuture::new(ms).await;
}

/// Bind an endpoint that accepts incoming connections (the tree "host"). Binding
/// under a *persisted* `sk` keeps the same EndpointId — and so the same shareable
/// ticket — across page reloads.
pub async fn bind_accept(sk: SecretKey) -> Result<Endpoint, String> {
    Endpoint::builder(presets::N0)
        .secret_key(sk)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
        .map_err(|e| e.to_string())
}

/// Bind an endpoint used only to dial out (the "joiner").
pub async fn bind_connect(sk: SecretKey) -> Result<Endpoint, String> {
    Endpoint::builder(presets::N0)
        .secret_key(sk)
        .bind()
        .await
        .map_err(|e| e.to_string())
}

/// Wait for the endpoint to acquire a dialable (relay) address before we share
/// it — in the browser that's the relay assignment, not a direct socket.
pub async fn wait_for_addr(ep: &Endpoint) -> EndpointAddr {
    for _ in 0..400 {
        let a = ep.addr();
        if !a.addrs.is_empty() {
            return a;
        }
        sleep_ms(50).await;
    }
    ep.addr()
}
/// A decoded share ticket: the board capability, the host's relay address, and
/// any TLV extensions (e.g. a board-server `ServerHint`) carried alongside it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedTicket {
    pub board: BoardSecret,
    pub addr: EndpointAddr,
    pub exts: Vec<(u8, Vec<u8>)>,
}

impl DecodedTicket {
    /// Extract the validated `ServerHint` carried in TLV tag `EXT_SERVER_HINT = 1`, if any.
    pub fn server_hint(&self, allow_dev: bool) -> Option<riftpipe_core::security::ticket::ServerHint> {
        self.exts
            .iter()
            .find(|(tag, _)| *tag == riftpipe_core::security::ticket::EXT_SERVER_HINT)
            .and_then(|(_, bytes)| {
                riftpipe_core::security::ticket::ServerHint::decode_ext(bytes, allow_dev)
            })
    }
}

/// Encode a share ticket via `riftpipe_core::security::ticket`. Legacy extension-free boards stay
/// bare hex; creator-bound boards or tickets with extensions encode as `t2.<base64url>`.
/// Byte-identical to the native `encode_ticket`, so a browser link opens on the CLI and
/// vice versa.
pub fn ticket_of(board: &BoardSecret, addr: &EndpointAddr, exts: &[(u8, Vec<u8>)]) -> String {
    let host = postcard::to_allocvec(addr).unwrap_or_default();
    riftpipe_core::security::ticket::encode(board, &host, exts).unwrap_or_default()
}

/// Encode a share ticket with an optional board-server [`ServerHint`] extension (`EXT_SERVER_HINT = 1`).
pub fn ticket_of_with_server(
    board: &BoardSecret,
    addr: &EndpointAddr,
    server: Option<&riftpipe_core::security::identity::ServerSpec>,
    allow_dev: bool,
) -> String {
    let mut exts = Vec::new();
    if let Some(spec) = server {
        let hint = riftpipe_core::security::ticket::ServerHint {
            wake_url: spec.wake_url.clone(),
            head_base_url: spec.head_base_url.clone(),
            endpoint_id: spec.endpoint_id,
        };
        if let Ok(ext) = hint.encode_ext(allow_dev) {
            exts.push(ext);
        }
    }
    ticket_of(board, addr, &exts)
}

/// Decode a share ticket into its board, address, and extensions — the inverse of
/// [`ticket_of`]. Rejects trailing bytes after the `EndpointAddr`.
pub fn parse_ticket(ticket: &str) -> Result<DecodedTicket, String> {
    let t = riftpipe_core::security::ticket::decode(ticket).map_err(|e| e.to_string())?;
    let (addr, rem): (EndpointAddr, &[u8]) =
        postcard::take_from_bytes(&t.host).map_err(|e| e.to_string())?;
    if !rem.is_empty() {
        return Err("trailing bytes in ticket payload".to_string());
    }
    Ok(DecodedTicket { board: t.board, addr, exts: t.exts })
}

async fn write_framed(s: &mut SendStream, msg: &[u8]) -> Result<(), String> {
    s.write_all(&(msg.len() as u32).to_le_bytes())
        .await
        .map_err(|e| e.to_string())?;
    s.write_all(msg).await.map_err(|e| e.to_string())?;
    Ok(())
}

async fn read_framed(r: &mut RecvStream) -> Option<Vec<u8>> {
    let mut len = [0u8; 4];
    if r.read_exact(&mut len).await.is_err() {
        return None; // clean EOF
    }
    let n = u32::from_le_bytes(len) as usize;
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf).await.ok()?;
    Some(buf)
}

/// A relay-brokered link over a QUIC bi-stream — same framing as native `IrohLink`.
pub struct IrohLink {
    _conn: Connection,
    send: SendStream,
    recv: RecvStream,
}

impl IrohLink {
    /// Dial a peer's ticket address and open the sync stream (joiner side).
    pub async fn connect(ep: &Endpoint, addr: EndpointAddr) -> Result<IrohLink, String> {
        let conn = ep.connect(addr, ALPN).await.map_err(|e| e.to_string())?;
        let (send, recv) = conn.open_bi().await.map_err(|e| e.to_string())?;
        Ok(IrohLink { _conn: conn, send, recv })
    }

    /// Accept one incoming connection's sync stream (host side).
    pub async fn accept(ep: &Endpoint) -> Result<IrohLink, String> {
        let incoming = ep
            .accept()
            .await
            .ok_or_else(|| "endpoint closed".to_string())?;
        let conn = incoming.await.map_err(|e| e.to_string())?;
        let (send, recv) = conn.accept_bi().await.map_err(|e| e.to_string())?;
        Ok(IrohLink { _conn: conn, send, recv })
    }

    pub async fn send(&mut self, msg: &[u8]) -> Result<(), String> {
        write_framed(&mut self.send, msg).await
    }

    /// `None` on a clean stream close.
    pub async fn recv(&mut self) -> Option<Vec<u8>> {
        read_framed(&mut self.recv).await
    }

    /// Split into independent send/recv halves so a peer can push and pull
    /// concurrently (what `TreeSync` needs).
    pub fn into_halves(self) -> (IrohSink, IrohSource) {
        (
            IrohSink { _conn: self._conn, send: self.send },
            IrohSource { recv: self.recv },
        )
    }
}

/// Send half of a split iroh link.
pub struct IrohSink {
    _conn: Connection, // keep the connection alive while either half lives
    send: SendStream,
}

impl IrohSink {
    pub async fn send(&mut self, msg: &[u8]) -> Result<(), String> {
        write_framed(&mut self.send, msg).await
    }
}

/// Receive half of a split iroh link.
pub struct IrohSource {
    recv: RecvStream,
}

impl IrohSource {
    pub async fn recv(&mut self) -> Option<Vec<u8>> {
        read_framed(&mut self.recv).await
    }
}

/// SPIKE: bind an iroh endpoint in the browser (relay-only via n0) and return its
/// node id. Proves iroh compiles + runs in wasm before wiring it as a `Link`.
#[wasm_bindgen(js_name = irohNodeId)]
pub async fn iroh_node_id() -> Result<String, JsValue> {
    let ep = iroh::Endpoint::builder(iroh::endpoint::presets::N0)
        .bind()
        .await
        .map_err(|e| JsValue::from_str(&format!("iroh bind: {e}")))?;
    Ok(ep.id().to_string())
}
