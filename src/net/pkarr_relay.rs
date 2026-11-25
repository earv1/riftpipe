//! A tiny in-memory pkarr relay: GET/PUT of signed packets over HTTP, with
//! CORS so a browser peer can hit it directly. No DHT, no persistence — it
//! exists for tests (`tests/mesh.rs`) and for self-hosting board discovery
//! (`riftpipe pkarr-relay`), as an alternative to the public defaults in
//! `riftpipe_core::rendezvous::DEFAULT_PKARR_RELAYS`.
//!
//! iroh's own `test_utils::DnsPkarrServer` is PUT-only, so it can't serve the
//! resolves our rendezvous driver needs — hence this one.

use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex};

use iroh::PublicKey;
use iroh_dns::pkarr::SignedPacket;
use tiny_http::{Header, Method, Request, Response, Server};

/// Cap a PUT body well under `SignedPacket::MAX_BYTES` (1104) so a client
/// can't stream unbounded data into RAM.
const MAX_BODY: u64 = 2048;

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name.as_bytes(), value.as_bytes()).expect("valid header")
}

/// A running relay. Dropping it stops the listener and joins its thread.
pub struct LocalPkarrRelay {
    url: String,
    server: Arc<Server>,
    store: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LocalPkarrRelay {
    /// Bind `bind` (e.g. `"127.0.0.1:0"` for an ephemeral port) and start
    /// serving on a background thread.
    pub fn spawn(bind: &str) -> std::io::Result<Self> {
        let server = Arc::new(Server::http(bind).map_err(std::io::Error::other)?);
        let url = format!("http://{}", server.server_addr().to_ip().expect("tcp listener"));
        let store: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
        let thread = {
            let server = server.clone();
            let store = store.clone();
            std::thread::spawn(move || {
                for req in server.incoming_requests() {
                    handle(&store, req);
                }
            })
        };
        Ok(LocalPkarrRelay { url, server, store, thread: Some(thread) })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn len(&self) -> usize {
        self.store.lock().expect("lock").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Re-parse the stored payload for `key`, verifying it against the key.
    pub fn get(&self, key: &PublicKey) -> Option<SignedPacket> {
        let payload = self.store.lock().expect("lock").get(&key.to_z32())?.clone();
        SignedPacket::from_relay_payload(key, &payload).ok()
    }
}

impl Drop for LocalPkarrRelay {
    fn drop(&mut self) {
        self.server.unblock();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

const CORS_HEADERS: [(&str, &str); 3] = [
    ("Access-Control-Allow-Origin", "*"),
    ("Access-Control-Allow-Methods", "GET, PUT, OPTIONS"),
    ("Access-Control-Allow-Headers", "content-type"),
];

fn respond_with_cors<R: Read>(request: Request, response: Response<R>) {
    let mut response = response;
    for (name, value) in CORS_HEADERS {
        response = response.with_header(header(name, value));
    }
    let _ = request.respond(response);
}

/// The last non-empty path segment (query string stripped), so both
/// `/<z32>` and `/pkarr/<z32>` work.
fn key_from_path(url: &str) -> Option<&str> {
    url.split('?').next().unwrap_or("").split('/').rfind(|s| !s.is_empty())
}

fn handle(store: &Arc<Mutex<HashMap<String, Vec<u8>>>>, mut request: Request) {
    match *request.method() {
        Method::Options => respond_with_cors(request, Response::empty(204)),
        Method::Get => {
            let Some(key) = key_from_path(request.url()) else {
                return respond_with_cors(request, Response::empty(404));
            };
            let key = key.to_string();
            let stored = store.lock().expect("lock").get(&key).cloned();
            match stored {
                Some(body) => respond_with_cors(
                    request,
                    Response::from_data(body).with_header(header("Content-Type", "application/octet-stream")),
                ),
                None => respond_with_cors(request, Response::empty(404)),
            }
        }
        Method::Put => {
            let Some(key) = key_from_path(request.url()).map(str::to_string) else {
                return respond_with_cors(request, Response::empty(400));
            };
            let Ok(pk) = PublicKey::from_z32(&key) else {
                return respond_with_cors(request, Response::empty(400));
            };
            let mut body = Vec::new();
            if request.as_reader().take(MAX_BODY).read_to_end(&mut body).is_err() {
                return respond_with_cors(request, Response::empty(400));
            }
            let Ok(incoming) = SignedPacket::from_relay_payload(&pk, &body) else {
                return respond_with_cors(request, Response::empty(400));
            };
            let mut store = store.lock().expect("lock");
            if let Some(existing) = store.get(&key) {
                if existing != &body {
                    let Ok(existing) = SignedPacket::from_relay_payload(&pk, existing) else {
                        return respond_with_cors(request, Response::empty(400));
                    };
                    if !incoming.more_recent_than(&existing) {
                        return respond_with_cors(request, Response::empty(409));
                    }
                }
            }
            store.insert(key, body);
            respond_with_cors(request, Response::empty(204));
        }
        _ => respond_with_cors(request, Response::empty(405)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpStream;

    /// Minimal raw HTTP client over a TCP stream (no keep-alive, no chunked
    /// bodies — everything this relay sends is `Content-Length`-framed).
    /// Returns `(status, headers, body)`.
    fn http(url: &str, method: &str, path: &str, body: &[u8]) -> (u16, String, Vec<u8>) {
        let addr = url.trim_start_matches("http://");
        let mut stream = TcpStream::connect(addr).expect("connect");
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        stream.write_all(req.as_bytes()).expect("write request");
        stream.write_all(body).expect("write body");
        let mut reader = BufReader::new(stream);
        let mut status_line = String::new();
        reader.read_line(&mut status_line).expect("read status");
        let status: u16 = status_line.split_whitespace().nth(1).and_then(|s| s.parse().ok()).expect("status code");
        let mut headers = String::new();
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("read header");
            if line.trim().is_empty() {
                break;
            }
            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                content_length = v.trim().parse().unwrap_or(0);
            }
            headers.push_str(&line);
        }
        let mut out = vec![0u8; content_length];
        if content_length > 0 {
            std::io::Read::read_exact(&mut reader, &mut out).expect("read body");
        }
        (status, headers, out)
    }

    fn signed_packet() -> (iroh::SecretKey, SignedPacket) {
        let sk = iroh::SecretKey::generate();
        let p = SignedPacket::from_txt_strings(&sk, "_rp", ["x"], 30).expect("build packet");
        (sk, p)
    }

    #[test]
    fn put_then_get_round_trips() {
        let relay = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn");
        let (sk, p) = signed_packet();
        let path = format!("/{}", p.public_key().to_z32());
        let (status, _, _) = http(relay.url(), "PUT", &path, &p.to_relay_payload());
        assert_eq!(status, 204);
        let (status, _, body) = http(relay.url(), "GET", &path, &[]);
        assert_eq!(status, 200);
        let got = SignedPacket::from_relay_payload(&sk.public(), &body).expect("verify");
        assert_eq!(got.public_key(), p.public_key());
    }

    #[test]
    fn get_unknown_is_404() {
        let relay = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn");
        let (_, p) = signed_packet();
        let path = format!("/{}", p.public_key().to_z32());
        let (status, _, _) = http(relay.url(), "GET", &path, &[]);
        assert_eq!(status, 404);
    }

    #[test]
    fn older_packet_is_409() {
        let relay = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn");
        let sk = iroh::SecretKey::generate();
        let a = SignedPacket::from_txt_strings(&sk, "_rp", ["a"], 30).expect("build a");
        std::thread::sleep(std::time::Duration::from_millis(1));
        let b = SignedPacket::from_txt_strings(&sk, "_rp", ["b"], 30).expect("build b");
        let path = format!("/{}", a.public_key().to_z32());
        let (status, _, _) = http(relay.url(), "PUT", &path, &a.to_relay_payload());
        assert_eq!(status, 204);
        let (status, _, _) = http(relay.url(), "PUT", &path, &b.to_relay_payload());
        assert_eq!(status, 204);
        let (status, _, _) = http(relay.url(), "PUT", &path, &a.to_relay_payload());
        assert_eq!(status, 409);
    }

    #[test]
    fn bad_signature_is_400() {
        let relay = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn");
        let (_, p) = signed_packet();
        let mut payload = p.to_relay_payload();
        payload[0] ^= 0xff; // corrupt the signature
        let path = format!("/{}", p.public_key().to_z32());
        let (status, _, _) = http(relay.url(), "PUT", &path, &payload);
        assert_eq!(status, 400);
    }

    #[test]
    fn options_has_cors_headers() {
        let relay = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn");
        let (status, headers, _) = http(relay.url(), "OPTIONS", "/anything", &[]);
        assert_eq!(status, 204);
        assert!(headers.to_ascii_lowercase().contains("access-control-allow-origin"));
    }

    #[test]
    fn pkarr_prefixed_path_also_works() {
        let relay = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn");
        let (sk, p) = signed_packet();
        let path = format!("/pkarr/{}", p.public_key().to_z32());
        let (status, _, _) = http(relay.url(), "PUT", &path, &p.to_relay_payload());
        assert_eq!(status, 204);
        let (status, _, body) = http(relay.url(), "GET", &path, &[]);
        assert_eq!(status, 200);
        assert_eq!(SignedPacket::from_relay_payload(&sk.public(), &body).unwrap().public_key(), p.public_key());
    }
}
