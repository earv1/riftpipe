//! Hermetic end-to-end and security-invariant test suite for `riftpipe server`
//! (Card 9/9, `tk_f31b6da7`).
//!
//! Run under `deploy/ci/hermetic-net.sh` (no external internet, GitHub-hosted CI safe):
//! ```bash
//! cargo build --bin riftpipe && \
//!   deploy/ci/hermetic-net.sh target/debug/riftpipe cargo nextest run --test server_e2e
//! ```
//! When `RIFTPIPE_IROH_RELAY` is set (by `hermetic-net.sh`), every server and peer uses that
//! local relay. When invoked standalone, an in-process plain-HTTP `iroh_relay::server::Server`
//! on `127.0.0.1:0` is spawned automatically.

use std::net::{Ipv4Addr, SocketAddr, TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use iroh::{EndpointAddr, RelayUrl, SecretKey, TransportAddr};
use reqwest::StatusCode;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use url::Url;

use riftpipe::net::rendezvous::{DiscoveryConfig, DiscoveryMode};
use riftpipe::server::bundle::{
    bundle_key, head_key, load_or_create_identity, BoardBundleV1, BoardStore, BundleError,
    StorageCrypto,
};
use riftpipe::server::http::DEFAULT_COOLDOWN_RESTRICTED_SECS;
use riftpipe::server::storage::{LocalDirStorage, Storage};
use riftpipe::sync::mesh::{JoinOpts, MeshConn, RunOpts};
use riftpipe::sync::tree::{TreePeer, REQUEST_INBOX_CAP};
use riftpipe_core::file_types::binary::image::encode_rgba;
use riftpipe_core::network::reconnect::PeerBook;
use riftpipe_core::network::wake::{mac_wake_link, sign_wake_device, WakeAuth, WakeReason};
use riftpipe_core::security::crypto::BoardSecret;
use riftpipe_core::security::epoch::{AccessMode, EpochBook};
use riftpipe_core::security::identity::{BoardBinding, DeviceId, DeviceKey, Role, ServerSpec, TrustEntry};
use riftpipe_core::security::onboard::JoinRequest;
use riftpipe_core::security::ticket;
use riftpipe_core::sync::head::{open_head_outer, open_head_state, HEAD_BLOB_LEN};
use riftpipe_core::sync::{Change, Syncer};

const TEST_ADMIN_TOKEN: &str = "server-e2e-integration-admin-token-0123456789abcdef";
const TEST_STORAGE_KEY: [u8; 32] = [0x6b; 32];
const BUDGET: Duration = Duration::from_secs(45);

fn storage_key_hex() -> String {
    HEXLOWER.encode(&TEST_STORAGE_KEY)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn now_secs() -> u64 {
    now_ms() / 1000
}

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "riftpipe-server-e2e-{tag}-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    std::fs::create_dir_all(&p).expect("create temp dir");
    std::fs::canonicalize(&p).expect("canonicalize temp dir")
}

struct TempDirGuard(PathBuf);
impl TempDirGuard {
    fn new(tag: &str) -> Self {
        Self(temp_dir(tag))
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn pick_free_port() -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind ephemeral port");
    listener.local_addr().expect("local addr").port()
}

struct HermeticRelay {
    _server: Option<iroh_relay::server::Server>,
    relay_url: Url,
    pkarr_url: Option<String>,
}

impl HermeticRelay {
    async fn init() -> Self {
        let pkarr_url = std::env::var("RIFTPIPE_IROH_PKARR")
            .ok()
            .filter(|s| !s.trim().is_empty());
        if let Ok(raw) = std::env::var("RIFTPIPE_IROH_RELAY") {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let relay_url = Url::parse(trimmed).expect("valid RIFTPIPE_IROH_RELAY");
                return Self {
                    _server: None,
                    relay_url,
                    pkarr_url,
                };
            }
        }
        let mut config = iroh_relay::server::ServerConfig::default();
        config.relay = Some(iroh_relay::server::RelayConfig::new((
            Ipv4Addr::LOCALHOST,
            0,
        )));
        let server = iroh_relay::server::Server::spawn(config)
            .await
            .expect("spawn fallback local relay");
        let relay_url: Url = format!("http://{}", server.http_addr().expect("relay http addr"))
            .parse()
            .expect("parse local relay url");
        Self {
            _server: Some(server),
            relay_url,
            pkarr_url,
        }
    }
}

#[derive(Clone)]
struct ServerSpawnOpts {
    wake_grace_secs: u64,
    wake_no_peer_secs: u64,
    wake_cap_secs: u64,
    cooldown_member_secs: u64,
    cooldown_restricted_secs: u64,
    head_base_url: Option<String>,
}

impl Default for ServerSpawnOpts {
    fn default() -> Self {
        Self {
            wake_grace_secs: 1,
            wake_no_peer_secs: 6,
            wake_cap_secs: 25,
            cooldown_member_secs: 0,
            cooldown_restricted_secs: 0,
            head_base_url: None,
        }
    }
}

struct ServerProcess {
    child: Option<Child>,
    base_url: String,
    stderr_path: PathBuf,
}

impl ServerProcess {
    async fn spawn(data_dir: &Path, relay: &HermeticRelay, opts: ServerSpawnOpts) -> Self {
        let port = pick_free_port();
        let stderr_path = data_dir.join(format!("server-{port}.stderr.log"));
        let stderr_file = std::fs::File::create(&stderr_path).expect("create stderr log");

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_riftpipe"));
        cmd.arg("server");
        cmd.env("PORT", port.to_string())
            .env("DATA_DIR", data_dir)
            .env("ADMIN_TOKEN", TEST_ADMIN_TOKEN)
            .env("SERVER_STORAGE_KEY", storage_key_hex())
            .env("ALLOW_DEV_URLS", "1")
            .env("ALLOWED_RELAYS", relay.relay_url.as_str())
            .env("RIFTPIPE_IROH_RELAY", relay.relay_url.as_str())
            .env("WAKE_GRACE_SECS", opts.wake_grace_secs.to_string())
            .env("WAKE_NO_PEER_SECS", opts.wake_no_peer_secs.to_string())
            .env("WAKE_CAP_SECS", opts.wake_cap_secs.to_string())
            .env("COOLDOWN_MEMBER_SECS", opts.cooldown_member_secs.to_string())
            .env(
                "COOLDOWN_RESTRICTED_SECS",
                opts.cooldown_restricted_secs.to_string(),
            )
            .env("RIFTPIPE_PORTMAPPER", "off")
            .env_remove("S3_BUCKET")
            .env_remove("SERVER_STORAGE_KEY_PREV")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr_file));

        if let Some(pkarr) = &relay.pkarr_url {
            cmd.env("RIFTPIPE_IROH_PKARR", pkarr);
        } else {
            cmd.env_remove("RIFTPIPE_IROH_PKARR");
        }
        if let Some(head_base) = &opts.head_base_url {
            cmd.env("HEAD_BASE_URL", head_base);
        } else {
            cmd.env_remove("HEAD_BASE_URL");
        }

        let child = cmd.spawn().expect("spawn riftpipe server");
        let base_url = format!("http://127.0.0.1:{port}");
        let mut proc = Self {
            child: Some(child),
            base_url,
            stderr_path,
        };
        proc.wait_ready().await;
        proc
    }

    async fn wait_ready(&mut self) {
        let client = reqwest::Client::new();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(child) = self.child.as_mut() {
                if let Some(status) = child.try_wait().expect("try_wait server") {
                    let logs = std::fs::read_to_string(&self.stderr_path).unwrap_or_default();
                    panic!("riftpipe server exited prematurely ({status}):\n{logs}");
                }
            }
            if let Ok(resp) = client
                .get(format!("{}/healthz", self.base_url))
                .timeout(Duration::from_secs(1))
                .send()
                .await
            {
                if resp.status() == StatusCode::OK {
                    return;
                }
            }
            if Instant::now() >= deadline {
                let logs = std::fs::read_to_string(&self.stderr_path).unwrap_or_default();
                panic!(
                    "riftpipe server failed to become ready at {}:\n{logs}",
                    self.base_url
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn base_url(&self) -> &str {
        &self.base_url
    }

    fn stderr_logs(&self) -> String {
        std::fs::read_to_string(&self.stderr_path).unwrap_or_default()
    }

    async fn stop_gracefully(mut self) {
        let mut child = match self.child.take() {
            Some(c) => c,
            None => return,
        };
        #[cfg(unix)]
        {
            let _ = Command::new("kill")
                .args(["-TERM", &child.id().to_string()])
                .status();
        }
        #[cfg(not(unix))]
        {
            let _ = child.kill();
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if child.try_wait().ok().flatten().is_some() {
                return;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Local HTTP proxy sitting in front of `ServerProcess` that serves `GET /heads/<id>`
/// directly from `data_dir/heads/` while forwarding `/info`, `/admin/*`, `/wake` to
/// the server and counting `GET /heads/*` vs `POST /wake`.
struct CountingServerProxy {
    base_url: String,
    wake_posts: Arc<AtomicUsize>,
    head_gets: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl CountingServerProxy {
    fn start(data_dir: PathBuf, upstream_base: String) -> Self {
        let server =
            tiny_http::Server::http((Ipv4Addr::LOCALHOST, 0)).expect("bind counting proxy");
        let addr = server.server_addr().to_ip().expect("proxy ip addr");
        let base_url = format!("http://{addr}");
        let wake_posts = Arc::new(AtomicUsize::new(0));
        let head_gets = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let rt_handle = tokio::runtime::Handle::current();

        let wp = wake_posts.clone();
        let hg = head_gets.clone();
        let stop_c = stop.clone();

        let thread = std::thread::spawn(move || {
            let client = reqwest::Client::new();
            while !stop_c.load(Ordering::Relaxed) {
                let req = match server.recv_timeout(Duration::from_millis(50)) {
                    Ok(Some(r)) => r,
                    Ok(None) => continue,
                    Err(_) => break,
                };
                let method = req.method().as_str().to_string();
                let url_path = req.url().to_string();

                if method == "GET" && url_path.starts_with("/heads/") {
                    hg.fetch_add(1, Ordering::SeqCst);
                    let id = url_path.trim_start_matches("/heads/");
                    let head_file = data_dir.join("heads").join(id);
                    match std::fs::read(&head_file) {
                        Ok(bytes) => {
                            let resp = tiny_http::Response::from_data(bytes).with_status_code(200);
                            let _ = req.respond(resp);
                        }
                        Err(_) => {
                            let resp = tiny_http::Response::from_string("not found")
                                .with_status_code(404);
                            let _ = req.respond(resp);
                        }
                    }
                    continue;
                }

                if method == "POST" && url_path == "/wake" {
                    wp.fetch_add(1, Ordering::SeqCst);
                }

                let client_c = client.clone();
                let upstream_c = upstream_base.clone();
                let rt_c = rt_handle.clone();
                std::thread::spawn(move || {
                    let mut req = req;
                    let mut body = Vec::new();
                    let _ = req.as_reader().read_to_end(&mut body);
                    let auth_hdr = req
                        .headers()
                        .iter()
                        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("authorization"))
                        .map(|h| h.value.as_str().to_string());
                    let ct_hdr = req
                        .headers()
                        .iter()
                        .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case("content-type"))
                        .map(|h| h.value.as_str().to_string());

                    let target = format!("{upstream_c}{url_path}");
                    let res = rt_c.block_on(async move {
                        let m = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
                        let mut rb = client_c.request(m, &target);
                        if let Some(a) = auth_hdr {
                            rb = rb.header("authorization", a);
                        }
                        if let Some(ct) = ct_hdr {
                            rb = rb.header("content-type", ct);
                        }
                        if !body.is_empty() {
                            rb = rb.body(body);
                        }
                        match rb.send().await {
                            Ok(r) => {
                                let status = r.status().as_u16();
                                let bytes = r.bytes().await.unwrap_or_default().to_vec();
                                (status, bytes)
                            }
                            Err(e) => (502, format!("proxy error: {e}").into_bytes()),
                        }
                    });
                    let resp = tiny_http::Response::from_data(res.1).with_status_code(res.0);
                    let _ = req.respond(resp);
                });
            }
        });

        Self {
            base_url,
            wake_posts,
            head_gets,
            stop,
            thread: Some(thread),
        }
    }

    fn base_url(&self) -> &str {
        &self.base_url
    }
    fn heads_url(&self) -> String {
        format!("{}/heads", self.base_url)
    }
    fn wake_url(&self) -> String {
        format!("{}/wake", self.base_url)
    }
    fn wake_posts(&self) -> usize {
        self.wake_posts.load(Ordering::SeqCst)
    }
    fn head_gets(&self) -> usize {
        self.head_gets.load(Ordering::SeqCst)
    }
    fn reset_counters(&self) {
        self.wake_posts.store(0, Ordering::SeqCst);
        self.head_gets.store(0, Ordering::SeqCst);
    }
}

impl Drop for CountingServerProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct ServerInfo {
    endpoint_id: [u8; 32],
    device_id: DeviceId,
    #[allow(dead_code)]
    enc_pubkey: [u8; 32],
}

fn decode_hex_32(s: &str) -> [u8; 32] {
    let bytes = HEXLOWER.decode(s.as_bytes()).expect("valid 64-hex");
    bytes.try_into().expect("32 bytes")
}

async fn fetch_info(client: &reqwest::Client, base: &str) -> ServerInfo {
    let resp = client
        .get(format!("{base}/info"))
        .send()
        .await
        .expect("GET /info");
    assert_eq!(resp.status(), StatusCode::OK);
    let v: Value = resp.json().await.expect("parse /info");
    ServerInfo {
        endpoint_id: decode_hex_32(v["endpoint_id"].as_str().expect("endpoint_id")),
        device_id: decode_hex_32(v["device_id"].as_str().expect("device_id")),
        enc_pubkey: decode_hex_32(v["enc_pubkey"].as_str().expect("enc_pubkey")),
    }
}

fn make_ticket(board: &BoardSecret, host_addr: &EndpointAddr) -> String {
    let host_bytes = postcard::to_allocvec(host_addr).expect("encode host_addr");
    ticket::encode(board, &host_bytes, &[]).expect("encode ticket")
}

async fn enroll_board(
    client: &reqwest::Client,
    base: &str,
    board: &BoardSecret,
    host_addr: &EndpointAddr,
    claimed: bool,
    trust_entries: Option<&[TrustEntry]>,
    seed_device_id: Option<&DeviceId>,
) -> Value {
    let mut body = json!({
        "ticket": make_ticket(board, host_addr),
        "claimed": claimed,
    });
    if let Some(entries) = trust_entries {
        body["trust_entries"] = json!(entries);
    }
    if let Some(seed_id) = seed_device_id {
        body["seed_device_id"] = json!(HEXLOWER.encode(seed_id));
    }
    let resp = client
        .post(format!("{base}/admin/boards"))
        .header("authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
        .json(&body)
        .send()
        .await
        .expect("POST /admin/boards");
    assert_eq!(resp.status(), StatusCode::OK, "enroll board failed");
    resp.json().await.expect("parse enroll response")
}

fn reason_str(r: WakeReason) -> &'static str {
    match r {
        WakeReason::Edit => "edit",
        WakeReason::Catchup => "catchup",
        WakeReason::Invite => "invite",
    }
}

fn build_device_wake_body(
    topic: &[u8; 32],
    server_endpoint_id: &[u8; 32],
    caller_key: &DeviceKey,
    peer_addr: &EndpointAddr,
    reason: WakeReason,
    ts: u64,
    nonce: [u8; 16],
) -> Value {
    let peer_addr_bytes = postcard::to_allocvec(peer_addr).expect("encode peer_addr");
    let auth = sign_wake_device(
        caller_key,
        topic,
        server_endpoint_id,
        ts,
        nonce,
        &peer_addr_bytes,
        reason,
    );
    let (dev_id, sig) = match auth {
        WakeAuth::Device { device_id, sig } => (device_id, sig),
        _ => unreachable!(),
    };
    json!({
        "topic": HEXLOWER.encode(topic),
        "ts": ts,
        "nonce": HEXLOWER.encode(&nonce),
        "peer_addr": BASE64URL_NOPAD.encode(&peer_addr_bytes),
        "reason": reason_str(reason),
        "auth": {
            "type": "device",
            "device_id": HEXLOWER.encode(&dev_id),
            "sig": HEXLOWER.encode(&sig),
        }
    })
}

fn build_link_wake_body(
    board: &BoardSecret,
    server_endpoint_id: &[u8; 32],
    peer_addr: &EndpointAddr,
    reason: WakeReason,
    ts: u64,
    nonce: [u8; 16],
) -> Value {
    let topic = board.topic();
    let peer_addr_bytes = postcard::to_allocvec(peer_addr).expect("encode peer_addr");
    let auth = mac_wake_link(
        board,
        &topic,
        server_endpoint_id,
        ts,
        &nonce,
        &peer_addr_bytes,
        reason,
    );
    let mac = match auth {
        WakeAuth::Link { mac } => mac,
        _ => unreachable!(),
    };
    json!({
        "topic": HEXLOWER.encode(&topic),
        "ts": ts,
        "nonce": HEXLOWER.encode(&nonce),
        "peer_addr": BASE64URL_NOPAD.encode(&peer_addr_bytes),
        "reason": reason_str(reason),
        "auth": {
            "type": "link",
            "mac": HEXLOWER.encode(&mac),
        }
    })
}

fn parse_ndjson(text: &str) -> Vec<Value> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("invalid NDJSON line {l:?}: {e}")))
        .collect()
}

fn open_test_store(data_dir: &Path) -> BoardStore {
    let storage = Arc::new(LocalDirStorage::new(data_dir).expect("LocalDirStorage"));
    let crypto = StorageCrypto::new(TEST_STORAGE_KEY, None);
    BoardStore::new(storage, crypto).with_allow_dev_urls(true)
}

fn extract_text_file(bundle: &BoardBundleV1, path: &str) -> Option<Vec<u8>> {
    let rec = bundle.durable_paths.iter().find(|d| d.path == path)?;
    let mut syncer = Syncer::new("test-reader");
    syncer.import_committed_text(rec).ok()?;
    match syncer.current_path_write(path).change {
        Some(Change::Write { bytes, .. }) => Some(bytes),
        _ => None,
    }
}

struct LivePeer {
    dir: PathBuf,
    addr: EndpointAddr,
    tx: mpsc::UnboundedSender<PathBuf>,
    task: tokio::task::JoinHandle<()>,
}

impl LivePeer {
    async fn start(
        dir: &Path,
        board: BoardSecret,
        relay_url: &Url,
        device_key: DeviceKey,
        restricted: bool,
        initial_trust: &[TrustEntry],
        request_name: Option<&str>,
    ) -> Self {
        Self::start_with_bootstrap(
            dir,
            board,
            relay_url,
            device_key,
            restricted,
            initial_trust,
            request_name,
            None,
            None,
            false,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_auto_wake(
        dir: &Path,
        board: BoardSecret,
        relay_url: &Url,
        device_key: DeviceKey,
        restricted: bool,
        initial_trust: &[TrustEntry],
        request_name: Option<&str>,
    ) -> Self {
        Self::start_with_bootstrap(
            dir,
            board,
            relay_url,
            device_key,
            restricted,
            initial_trust,
            request_name,
            None,
            None,
            false,
            Some((2, 2)),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_joining(
        dir: &Path,
        board: BoardSecret,
        relay_url: &Url,
        device_key: DeviceKey,
        restricted: bool,
        initial_trust: &[TrustEntry],
        request_name: Option<&str>,
        bootstrap: EndpointAddr,
    ) -> Self {
        Self::start_with_bootstrap(
            dir,
            board,
            relay_url,
            device_key,
            restricted,
            initial_trust,
            request_name,
            Some(bootstrap),
            None,
            false,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_with_bootstrap(
        dir: &Path,
        board: BoardSecret,
        relay_url: &Url,
        device_key: DeviceKey,
        restricted: bool,
        initial_trust: &[TrustEntry],
        request_name: Option<&str>,
        bootstrap: Option<EndpointAddr>,
        server_hint: Option<ticket::ServerHint>,
        fresh_invite: bool,
        auto_wake_delays: Option<(u64, u64)>,
    ) -> Self {
        let binding = BoardBinding::from_secret(&board);
        let mut peer = TreePeer::new();
        peer.set_board(binding);
        peer.set_allow_dev_urls(true);
        peer.set_identity(device_key, restricted);
        let _ = peer.restore_auth(dir);
        if let Some(name) = request_name {
            peer.set_request_name(name);
        }
        for entry in initial_trust {
            let _ = peer.add_trust(entry.clone());
        }
        if !initial_trust.is_empty() {
            peer.save_auth(dir);
        }

        let conn = MeshConn::join_with(JoinOpts {
            board,
            bootstrap,
            secret_key: None,
            peers: PeerBook::new(board.topic()),
            discovery: DiscoveryConfig {
                mode: DiscoveryMode::Dht,
                pkarr_relays: Some(Vec::new()),
                direct_dht: false,
            },
            relay_only: true,
            allowed_relays: vec![relay_url.clone()],
        })
        .await
        .expect("MeshConn::join_with");
        let _ = tokio::time::timeout(Duration::from_secs(10), conn.endpoint().online()).await;
        let addr = EndpointAddr::from_parts(
            conn.endpoint().id(),
            vec![TransportAddr::Relay(RelayUrl::from(relay_url.clone()))],
        );
        let (tx, rx) = mpsc::unbounded_channel::<PathBuf>();
        let mut opts = RunOpts::default().with_watch(rx);
        if let Some(hint) = server_hint {
            opts = opts.with_server_hint(hint);
        }
        if fresh_invite {
            opts = opts.with_fresh_invite(true);
        }
        opts = opts.with_allow_dev_urls(true);
        if let Some((edit_secs, missing_secs)) = auto_wake_delays {
            opts = opts.with_wake_delays(edit_secs, missing_secs);
        }
        let dir_owned = dir.to_path_buf();
        let task = tokio::spawn(async move {
            let _ = riftpipe::sync::mesh::run_with(conn, &dir_owned, &mut peer, opts).await;
        });
        Self {
            dir: dir.to_path_buf(),
            addr,
            tx,
            task,
        }
    }

    fn write_and_notify(&self, rel_path: &str, content: &[u8]) {
        let full = self.dir.join(rel_path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("create parent dir");
        }
        std::fs::write(&full, content).expect("write file");
        let _ = self.tx.send(full);
    }

    fn remove_and_notify(&self, rel_path: &str) {
        let full = self.dir.join(rel_path);
        let _ = std::fs::remove_file(&full);
        let _ = self.tx.send(full);
    }

    fn read_auth_json(&self) -> Option<Value> {
        let raw = std::fs::read_to_string(self.dir.join(".riftpipe-auth.json")).ok()?;
        serde_json::from_str(&raw).ok()
    }

    fn stop(self) {
        self.task.abort();
    }
}

async fn post_wake_and_expect_settled(
    client: &reqwest::Client,
    wake_url: &str,
    body: &Value,
) -> Vec<Value> {
    let resp = tokio::time::timeout(BUDGET, client.post(wake_url).json(body).send())
        .await
        .expect("wake HTTP timeout")
        .expect("wake HTTP send");
    assert_eq!(resp.status(), StatusCode::OK, "expected 200 on wake");
    let text = resp.text().await.expect("read wake NDJSON");
    let lines = parse_ndjson(&text);
    assert!(
        lines.iter().any(|l| l["status"] == "settled"),
        "wake did not settle: {lines:?}"
    );
    lines
}

/// Scenario 1: Offline-host joiner catch-up of a full tree
/// (text `.md`, WAL `.wal`, record `row.toml`, image `.png`, and tombstoned delete).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offline_host_joiner_catchup_full_tree() {
    let relay = HermeticRelay::init().await;
    let data = TempDirGuard::new("catchup-data");
    let host_dir = TempDirGuard::new("catchup-host");
    let joiner_dir = TempDirGuard::new("catchup-joiner");

    let server = ServerProcess::spawn(data.path(), &relay, ServerSpawnOpts::default()).await;
    let client = reqwest::Client::new();
    let info = fetch_info(&client, server.base_url()).await;

    let admin = DeviceKey::from_seed(&[0x11; 32]);
    let member = DeviceKey::from_seed(&[0x12; 32]);
    let board = BoardSecret::CreatorBound {
        nonce: [0x13; 32],
        creator: admin.id(),
    };
    let trust_entries = vec![
        admin.bound_genesis(&board.topic(), None),
        admin.grant(info.device_id, Role::Member, [1; 16]),
        admin.grant(member.id(), Role::Member, [2; 16]),
    ];

    // Prepare rich board tree on Host: text, WAL, record, PNG image, and a file we will delete.
    let png_bytes = encode_rgba(4, 4, &[0x22, 0x88, 0xcc, 0xff].repeat(16));
    std::fs::write(host_dir.path().join("README.md"), b"# Offline Catchup\nhello\n").unwrap();
    std::fs::write(host_dir.path().join("activity.wal"), b">> created board\n").unwrap();
    std::fs::create_dir_all(host_dir.path().join("tickets/t1")).unwrap();
    std::fs::write(
        host_dir.path().join("tickets/t1/row.toml"),
        b"title = \"First card\"\nstatus = \"todo\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(host_dir.path().join("attachments")).unwrap();
    std::fs::write(host_dir.path().join("attachments/pic.png"), &png_bytes).unwrap();
    std::fs::write(host_dir.path().join("ephemeral.md"), b"will be deleted\n").unwrap();

    // Start Host + Member briefly so Admin wraps Epoch 1 to both Member and Server.
    let host = LivePeer::start(
        host_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&admin.seed()),
        true,
        &trust_entries,
        None,
    )
    .await;
    enroll_board(
        &client,
        server.base_url(),
        &board,
        &host.addr,
        true,
        Some(&trust_entries),
        None,
    )
    .await;

    // Seed 1: push all 5 files including ephemeral.md.
    let wake1 = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &admin,
        &host.addr,
        WakeReason::Edit,
        now_secs(),
        [0x01; 16],
    );
    post_wake_and_expect_settled(&client, &format!("{}/wake", server.base_url()), &wake1).await;

    // Member joins briefly while Host is online to receive Epoch 1 and initial files (including ephemeral.md).
    let member_auth_init = LivePeer::start_joining(
        joiner_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&member.seed()),
        true,
        &[],
        Some("Joiner"),
        host.addr.clone(),
    )
    .await;
    let auth_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(v) = member_auth_init.read_auth_json() {
            if v.get("canRead").and_then(|b| b.as_bool()) == Some(true)
                && joiner_dir.path().join("ephemeral.md").exists()
            {
                break;
            }
        }
        assert!(
            Instant::now() < auth_deadline,
            "member did not receive initial epoch key and ephemeral.md from host"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    member_auth_init.stop();

    // Now Host updates all 4 live file types AND deletes ephemeral.md while Member is offline.
    host.write_and_notify("README.md", b"# Offline Catchup\nupdated while member offline\n");
    host.write_and_notify("activity.wal", b">> created board\n>> offline event\n");
    host.write_and_notify(
        "tickets/t1/row.toml",
        b"title = \"First card\"\nstatus = \"doing\"\n",
    );
    let png_updated = encode_rgba(4, 4, &[0xee, 0x44, 0x11, 0xff].repeat(16));
    host.write_and_notify("attachments/pic.png", &png_updated);
    host.remove_and_notify("ephemeral.md");
    // Wait > 2 * DELETE_CHECK (1s) so native confirmed-removal emits the tombstone for ephemeral.md.
    tokio::time::sleep(Duration::from_millis(2500)).await;

    let wake3 = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &admin,
        &host.addr,
        WakeReason::Edit,
        now_secs(),
        [0x03; 16],
    );
    post_wake_and_expect_settled(&client, &format!("{}/wake", server.base_url()), &wake3).await;

    // Host goes completely OFFLINE.
    host.stop();
    tokio::time::sleep(Duration::from_millis(300)).await;

    // Member comes online alone and wakes the server to catch up the full tree.
    let member_peer = LivePeer::start(
        joiner_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&member.seed()),
        true,
        &[],
        None,
    )
    .await;
    let member_wake = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &member,
        &member_peer.addr,
        WakeReason::Catchup,
        now_secs(),
        [0x04; 16],
    );
    post_wake_and_expect_settled(
        &client,
        &format!("{}/wake", server.base_url()),
        &member_wake,
    )
    .await;

    // Verify all 4 live file types converged and the tombstoned file is absent.
    let conv_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let md = std::fs::read_to_string(joiner_dir.path().join("README.md")).unwrap_or_default();
        let wal =
            std::fs::read_to_string(joiner_dir.path().join("activity.wal")).unwrap_or_default();
        let row = std::fs::read_to_string(joiner_dir.path().join("tickets/t1/row.toml"))
            .unwrap_or_default();
        let img = std::fs::read(joiner_dir.path().join("attachments/pic.png")).unwrap_or_default();
        let del_exists = joiner_dir.path().join("ephemeral.md").exists();
        if md.contains("updated while member offline")
            && wal.contains("offline event")
            && row.contains("doing")
            && !img.is_empty()
            && !del_exists
        {
            break;
        }
        assert!(
            Instant::now() < conv_deadline,
            "joiner did not converge full tree from offline-host server:\nmd={md:?}\nwal={wal:?}\nrow={row:?}\nimg_len={}\ndel_exists={del_exists}",
            img.len()
        );
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    member_peer.stop();
}

/// Scenario 2: Offline-peer edit handoff.
/// Member A edits while no peer is online -> short debounce wakes server and pushes edit ->
/// Member A goes offline -> Member B comes online alone and catches up from server.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offline_peer_edit_handoff() {

    let relay = HermeticRelay::init().await;
    let data = TempDirGuard::new("handoff-data");
    let peer_a_dir = TempDirGuard::new("handoff-a");
    let peer_b_dir = TempDirGuard::new("handoff-b");

    let server = ServerProcess::spawn(data.path(), &relay, ServerSpawnOpts::default()).await;
    let proxy = CountingServerProxy::start(data.path().to_path_buf(), server.base_url().to_string());
    let client = reqwest::Client::new();
    let info = fetch_info(&client, proxy.base_url()).await;

    let admin = DeviceKey::from_seed(&[0x21; 32]);
    let member_b = DeviceKey::from_seed(&[0x22; 32]);
    let board = BoardSecret::CreatorBound {
        nonce: [0x23; 32],
        creator: admin.id(),
    };
    let spec = ServerSpec {
        wake_url: proxy.wake_url(),
        head_base_url: Some(proxy.heads_url()),
        endpoint_id: info.endpoint_id,
        device_id: info.device_id,
    };
    let trust_entries = vec![
        admin.bound_genesis(&board.topic(), None),
        admin.grant(info.device_id, Role::Member, [1; 16]),
        admin.grant(member_b.id(), Role::Member, [2; 16]),
        admin.set_server(&board.topic(), Some(spec), 1, [3; 16]),
    ];

    std::fs::write(peer_a_dir.path().join("handoff.md"), b"initial\n").unwrap();

    // Start Peer A (Admin) and Peer B briefly so Peer B receives Epoch 1 + ServerSpec.
    let peer_a = LivePeer::start_auto_wake(
        peer_a_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&admin.seed()),
        true,
        &trust_entries,
        None,
    )
    .await;
    enroll_board(
        &client,
        proxy.base_url(),
        &board,
        &peer_a.addr,
        true,
        Some(&trust_entries),
        None,
    )
    .await;

    let seed_wake = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &admin,
        &peer_a.addr,
        WakeReason::Edit,
        now_secs(),
        [0x10; 16],
    );
    post_wake_and_expect_settled(&client, &proxy.wake_url(), &seed_wake).await;

    let peer_b_init = LivePeer::start_joining(
        peer_b_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&member_b.seed()),
        true,
        &[],
        Some("PeerB"),
        peer_a.addr.clone(),
    )
    .await;
    let init_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(v) = peer_b_init.read_auth_json() {
            if v.get("canRead").and_then(|b| b.as_bool()) == Some(true)
                && std::fs::read_to_string(peer_b_dir.path().join("handoff.md"))
                    .unwrap_or_default()
                    .contains("initial")
            {
                break;
            }
        }
        assert!(Instant::now() < init_deadline, "Peer B did not finish initial sync");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Peer B goes offline.
    peer_b_init.stop();
    tokio::time::sleep(Duration::from_millis(400)).await;

    // Peer A makes an edit with NO peer online; automatic edit debounce (2s) must wake the server.
    proxy.reset_counters();
    peer_a.write_and_notify("handoff.md", b"initial\noffline handoff from A\n");

    let store = open_test_store(data.path());
    let (identity, _) = load_or_create_identity(store.storage(), store.crypto())
        .await
        .expect("server identity");
    let push_deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if proxy.wake_posts() >= 1 {
            if let Ok((meta, _)) = store.load_meta(&board).await {
                if let Ok((bundle, _)) = store.load_bundle(&board, &meta, &identity.enc_key()).await
                {
                    if let Some(bytes) = extract_text_file(&bundle, "handoff.md") {
                        if String::from_utf8_lossy(&bytes).contains("offline handoff from A") {
                            break;
                        }
                    }
                }
            }
        }
        assert!(
            Instant::now() < push_deadline,
            "Peer A's offline edit was not handed off to server (wake_posts={})",
            proxy.wake_posts()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Peer A goes offline completely.
    peer_a.stop();
    tokio::time::sleep(Duration::from_millis(400)).await;

    // Peer B returns with no peer online; automatic missing-peer wake (2s) catches up from server.
    proxy.reset_counters();
    let peer_b = LivePeer::start_auto_wake(
        peer_b_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&member_b.seed()),
        true,
        &[],
        None,
    )
    .await;
    let catchup_deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let content =
            std::fs::read_to_string(peer_b_dir.path().join("handoff.md")).unwrap_or_default();
        if content.contains("offline handoff from A") {
            break;
        }
        assert!(
            Instant::now() < catchup_deadline,
            "Peer B did not catch up A's edit from server (head_gets={}, wake_posts={}, content={content:?})",
            proxy.head_gets(),
            proxy.wake_posts()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(
        proxy.wake_posts() >= 1,
        "Peer B must have woken the server to catch up"
    );
    peer_b.stop();
}

/// Scenario 3: Head-match skips wake.
/// Converged peer fetches `heads/<head_id>`, observes matching digests, and issues zero `POST /wake`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn head_match_skips_wake() {

    let relay = HermeticRelay::init().await;
    let data = TempDirGuard::new("headmatch-data");
    let admin_dir = TempDirGuard::new("headmatch-admin");

    let server = ServerProcess::spawn(data.path(), &relay, ServerSpawnOpts::default()).await;
    let proxy = CountingServerProxy::start(data.path().to_path_buf(), server.base_url().to_string());
    let client = reqwest::Client::new();
    let info = fetch_info(&client, proxy.base_url()).await;

    let admin = DeviceKey::from_seed(&[0x31; 32]);
    let board = BoardSecret::CreatorBound {
        nonce: [0x32; 32],
        creator: admin.id(),
    };
    let spec = ServerSpec {
        wake_url: proxy.wake_url(),
        head_base_url: Some(proxy.heads_url()),
        endpoint_id: info.endpoint_id,
        device_id: info.device_id,
    };
    let trust_entries = vec![
        admin.bound_genesis(&board.topic(), None),
        admin.grant(info.device_id, Role::Member, [1; 16]),
        admin.set_server(&board.topic(), Some(spec), 1, [2; 16]),
    ];

    std::fs::write(admin_dir.path().join("doc.md"), b"exact match\n").unwrap();

    let host = LivePeer::start(
        admin_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&admin.seed()),
        true,
        &trust_entries,
        None,
    )
    .await;
    enroll_board(
        &client,
        proxy.base_url(),
        &board,
        &host.addr,
        true,
        Some(&trust_entries),
        None,
    )
    .await;

    let seed = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &admin,
        &host.addr,
        WakeReason::Edit,
        now_secs(),
        [0x33; 16],
    );
    post_wake_and_expect_settled(&client, &proxy.wake_url(), &seed).await;
    host.stop();

    // Restart peer with identical synced state; missing-peer timer (2s) must GET head and skip wake.
    proxy.reset_counters();
    let reader = LivePeer::start_auto_wake(
        admin_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&admin.seed()),
        true,
        &[],
        None,
    )
    .await;

    let deadline = Instant::now() + Duration::from_secs(12);
    while proxy.head_gets() == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Wait an extra 3s past the head check to ensure no delayed POST /wake fires.
    tokio::time::sleep(Duration::from_secs(3)).await;

    assert!(
        proxy.head_gets() >= 1,
        "expected at least 1 GET /heads/<id> check, got 0"
    );
    assert_eq!(
        proxy.wake_posts(),
        0,
        "head match must skip POST /wake completely"
    );
    reader.stop();
}

/// Scenario 4: Restricted post-revocation `state_box` confidentiality.
/// After Member B is revoked and the epoch rotates, Member B can still open `HeadOuter`
/// (`auth_digest`, `epoch_id`), but `open_head_state` with Member B's old Epoch 1 key
/// returns `None` (`updated_ms` and `state_digest` hidden), while Admin opens Epoch 2.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restricted_post_revocation_state_box_confidentiality() {
    let relay = HermeticRelay::init().await;
    let data = TempDirGuard::new("revoke-head-data");
    let admin_dir = TempDirGuard::new("revoke-head-admin");
    let member_dir = TempDirGuard::new("revoke-head-member");

    let server = ServerProcess::spawn(data.path(), &relay, ServerSpawnOpts::default()).await;
    let client = reqwest::Client::new();
    let info = fetch_info(&client, server.base_url()).await;

    let admin = DeviceKey::from_seed(&[0x41; 32]);
    let member_b = DeviceKey::from_seed(&[0x42; 32]);
    let board = BoardSecret::CreatorBound {
        nonce: [0x43; 32],
        creator: admin.id(),
    };
    let trust_entries = vec![
        admin.bound_genesis(&board.topic(), None),
        admin.grant(info.device_id, Role::Member, [1; 16]),
        admin.grant(member_b.id(), Role::Member, [2; 16]),
    ];

    std::fs::write(admin_dir.path().join("secret.md"), b"epoch 1 secret\n").unwrap();

    let host = LivePeer::start(
        admin_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&admin.seed()),
        true,
        &trust_entries,
        None,
    )
    .await;
    enroll_board(
        &client,
        server.base_url(),
        &board,
        &host.addr,
        true,
        Some(&trust_entries),
        None,
    )
    .await;

    // Connect Member B so Admin wraps Epoch 1 to Member B as well.
    let member_peer = LivePeer::start_joining(
        member_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&member_b.seed()),
        true,
        &[],
        Some("MemberB"),
        host.addr.clone(),
    )
    .await;
    let wait_key = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(v) = member_peer.read_auth_json() {
            if v.get("canRead").and_then(|b| b.as_bool()) == Some(true) {
                break;
            }
        }
        assert!(Instant::now() < wait_key, "Member B did not get Epoch 1");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    member_peer.stop();

    // Seed Epoch 1 to server.
    let wake1 = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &admin,
        &host.addr,
        WakeReason::Edit,
        now_secs(),
        [0x44; 16],
    );
    post_wake_and_expect_settled(&client, &format!("{}/wake", server.base_url()), &wake1).await;

    // Read Epoch 1 head blob and confirm Member B CAN decrypt Epoch 1 state_box before revocation.
    let store = open_test_store(data.path());
    let (identity, _) = load_or_create_identity(store.storage(), store.crypto())
        .await
        .unwrap();
    let (meta1, _) = store.load_meta(&board).await.unwrap();
    let (bundle1, _) = store
        .load_bundle(&board, &meta1, &identity.enc_key())
        .await
        .unwrap();

    let hkey = head_key(&board);
    let head1_bytes = store.storage().get(&hkey, HEAD_BLOB_LEN).await.unwrap().bytes;
    assert_eq!(head1_bytes.len(), HEAD_BLOB_LEN);
    let outer1 = open_head_outer(&board, &head1_bytes).expect("open head1 outer");
    assert_ne!(outer1.epoch_id, [0u8; 8]);

    let mut member_book = EpochBook::new(&member_b);
    let mut trust1 = riftpipe_core::security::identity::TrustLog::new();
    trust1.set_board(BoardBinding::from_secret(&board));
    for e in &bundle1.trust {
        trust1.apply(e.clone());
    }
    for ann in &bundle1.epochs {
        member_book.ingest(ann.clone(), &trust1);
    }
    let state1 = open_head_state(&board, AccessMode::Restricted, &outer1, &member_book)
        .expect("Member B must decrypt Epoch 1 state_box prior to revocation");
    assert!(state1.updated_ms > 0);

    // Now Admin revokes Member B, rotates epoch, writes new content, and wakes server.
    host.stop();
    let revoke_entry = admin.revoke(member_b.id(), [9; 16]);
    let host2 = LivePeer::start(
        admin_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&admin.seed()),
        true,
        &[revoke_entry],
        None,
    )
    .await;
    host2.write_and_notify("secret.md", b"epoch 2 post-revocation secret\n");
    tokio::time::sleep(Duration::from_millis(400)).await;

    let wake2 = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &admin,
        &host2.addr,
        WakeReason::Edit,
        now_secs(),
        [0x45; 16],
    );
    post_wake_and_expect_settled(&client, &format!("{}/wake", server.base_url()), &wake2).await;
    host2.stop();

    // Load Epoch 2 head blob.
    let (meta2, _) = store.load_meta(&board).await.unwrap();
    let (bundle2, _) = store
        .load_bundle(&board, &meta2, &identity.enc_key())
        .await
        .unwrap();
    let head2_bytes = store.storage().get(&hkey, HEAD_BLOB_LEN).await.unwrap().bytes;
    assert_eq!(head2_bytes.len(), HEAD_BLOB_LEN);

    let outer2 = open_head_outer(&board, &head2_bytes).expect("Member B can still open HeadOuter");
    assert_ne!(
        outer2.auth_digest, outer1.auth_digest,
        "auth_digest must change after revoke + epoch rotation"
    );
    assert_ne!(
        outer2.epoch_id, outer1.epoch_id,
        "epoch_id must rotate after revoking Member B"
    );

    // Ingest new trust & epoch announces into Member B's book: Member B is NOT wrapped in Epoch 2.
    let mut trust2 = riftpipe_core::security::identity::TrustLog::new();
    trust2.set_board(BoardBinding::from_secret(&board));
    for e in &bundle2.trust {
        trust2.apply(e.clone());
    }
    for ann in &bundle2.epochs {
        member_book.ingest(ann.clone(), &trust2);
    }
    assert!(
        member_book.epoch_key(outer2.epoch_id).is_none(),
        "revoked Member B must not hold Epoch 2 key"
    );
    // Member B only holds Epoch 1, so decrypting Epoch 2 state_box must fail.
    assert!(member_book.epoch_key(outer1.epoch_id).is_some());
    assert!(
        open_head_state(&board, AccessMode::Restricted, &outer2, &member_book).is_none(),
        "revoked Member B must NOT decrypt Epoch 2 state_box with old Epoch 1 key"
    );
    let empty_book = EpochBook::new(&DeviceKey::from_seed(&[0xee; 32]));
    assert!(
        open_head_state(&board, AccessMode::Restricted, &outer2, &empty_book).is_none(),
        "state_box must not open without Epoch 2 key"
    );

    // Admin holds Epoch 2 and cleanly decrypts StatePayload.
    let mut admin_book = EpochBook::new(&admin);
    for ann in &bundle2.epochs {
        admin_book.ingest(ann.clone(), &trust2);
    }
    let state2 = open_head_state(&board, AccessMode::Restricted, &outer2, &admin_book)
        .expect("Admin must decrypt Epoch 2 state_box");
    assert!(state2.updated_ms >= state1.updated_ms);
    assert_ne!(state2.state_digest, state1.state_digest);
}

/// Scenario 5: Pre-seed link refusal & `AuthComplete` holdback.
/// Unseeded claimed board rejects `"link"` wake with 401 and keeps `auth_caught_up = false`
/// until seeded by the authoritative Admin/`seed_device_id`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn preseed_link_refusal_and_auth_complete_holdback() {
    let relay = HermeticRelay::init().await;
    let data = TempDirGuard::new("preseed-data");
    let host_dir = TempDirGuard::new("preseed-host");

    let server = ServerProcess::spawn(data.path(), &relay, ServerSpawnOpts::default()).await;
    let client = reqwest::Client::new();
    let info = fetch_info(&client, server.base_url()).await;

    let admin = DeviceKey::from_seed(&[0x51; 32]);
    let board = BoardSecret::CreatorBound {
        nonce: [0x52; 32],
        creator: admin.id(),
    };
    let dummy_addr = EndpointAddr::from_parts(
        SecretKey::from_bytes(&[0x53; 32]).public(),
        vec![TransportAddr::Relay(RelayUrl::from(relay.relay_url.clone()))],
    );

    // Enrolling a claimed board WITHOUT verified initial trust_entries must fail closed (400).
    let bad_enroll = client
        .post(format!("{}/admin/boards", server.base_url()))
        .header("Authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
        .json(&serde_json::json!({
            "ticket": make_ticket(&board, &dummy_addr),
            "claimed": true,
            "seed_device_id": HEXLOWER.encode(&admin.id()),
        }))
        .send()
        .await
        .expect("claimed board without trust_entries");
    assert_eq!(
        bad_enroll.status(),
        StatusCode::BAD_REQUEST,
        "claimed board without trust_entries must be rejected"
    );

    // Enroll claimed board with verified trust_entries + seed_device_id (unseeded until first wake).
    let trust_entries = vec![
        admin.bound_genesis(&board.topic(), None),
        admin.grant(info.device_id, Role::Member, [1; 16]),
    ];
    enroll_board(
        &client,
        server.base_url(),
        &board,
        &dummy_addr,
        true,
        Some(&trust_entries),
        Some(&admin.id()),
    )
    .await;

    let store = open_test_store(data.path());
    let (meta_before, _) = store.load_meta(&board).await.unwrap();
    assert!(meta_before.claimed);
    assert!(
        !meta_before.auth_caught_up,
        "unseeded server must start with auth_caught_up = false (holds back AuthComplete)"
    );

    // Pre-seed "link" wake must be refused with 401.
    let link_wake = build_link_wake_body(
        &board,
        &info.endpoint_id,
        &dummy_addr,
        WakeReason::Catchup,
        now_secs(),
        [0x54; 16],
    );
    let resp = client
        .post(format!("{}/wake", server.base_url()))
        .json(&link_wake)
        .send()
        .await
        .expect("pre-seed link wake");
    assert_eq!(
        resp.status(),
        StatusCode::UNAUTHORIZED,
        "pre-seed link wake must return 401"
    );

    // Now seed from authoritative Admin via "device" wake.
    std::fs::write(host_dir.path().join("seeded.md"), b"hello seeded\n").unwrap();
    let host = LivePeer::start(
        host_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&admin.seed()),
        true,
        &trust_entries,
        None,
    )
    .await;

    let seed_wake = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &admin,
        &host.addr,
        WakeReason::Edit,
        now_secs(),
        [0x55; 16],
    );
    post_wake_and_expect_settled(&client, &format!("{}/wake", server.base_url()), &seed_wake).await;
    host.stop();

    // Now auth_caught_up must be true and link wake is admitted (no longer 401).
    let (meta_after, _) = store.load_meta(&board).await.unwrap();
    assert!(
        meta_after.auth_caught_up,
        "authoritative seed must set auth_caught_up = true"
    );

    let link_wake2 = build_link_wake_body(
        &board,
        &info.endpoint_id,
        &dummy_addr,
        WakeReason::Invite,
        now_secs(),
        [0x56; 16],
    );
    let resp2 = client
        .post(format!("{}/wake", server.base_url()))
        .json(&link_wake2)
        .send()
        .await
        .expect("post-seed link wake");
    assert_eq!(
        resp2.status(),
        StatusCode::OK,
        "post-seed link wake must be admitted"
    );
}

/// Scenario 6: Bad token 401, burst 429, private-board link-holder wake throttling
/// (default 1 per 5 min = 300s, shortened for deterministic test), and persisted `no_peer`
/// `429 Retry-After` before `200 OK` across server restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bad_token_401_burst_429_and_private_link_holder_throttle() {
    // Assert locked default for private-board link-holder throttle: 1 per 5 min (300 s).
    assert_eq!(DEFAULT_COOLDOWN_RESTRICTED_SECS, 300);

    let relay = HermeticRelay::init().await;
    let data = TempDirGuard::new("auth-throttle-data");
    let host_dir = TempDirGuard::new("auth-throttle-host");

    let server_opts = ServerSpawnOpts {
        wake_grace_secs: 1,
        wake_no_peer_secs: 2,
        cooldown_member_secs: 1,
        cooldown_restricted_secs: 15, // deterministic fast substitute for 300s default
        ..Default::default()
    };
    let server = ServerProcess::spawn(data.path(), &relay, server_opts.clone()).await;
    let client = reqwest::Client::new();
    let info = fetch_info(&client, server.base_url()).await;

    let admin = DeviceKey::from_seed(&[0x61; 32]);
    let board = BoardSecret::CreatorBound {
        nonce: [0x62; 32],
        creator: admin.id(),
    };
    let trust_entries = vec![
        admin.bound_genesis(&board.topic(), None),
        admin.grant(info.device_id, Role::Member, [1; 16]),
    ];

    let dummy_addr = EndpointAddr::from_parts(
        SecretKey::from_bytes(&[0x63; 32]).public(),
        vec![TransportAddr::Relay(RelayUrl::from(relay.relay_url.clone()))],
    );

    // 1. Bad admin token -> 401.
    let bad_admin = client
        .post(format!("{}/admin/boards", server.base_url()))
        .header("authorization", "Bearer wrong-token-0123456789abcdef0123456789")
        .json(&json!({
            "ticket": make_ticket(&board, &dummy_addr),
            "claimed": true,
            "trust_entries": trust_entries,
        }))
        .send()
        .await
        .expect("bad admin enroll");
    assert_eq!(bad_admin.status(), StatusCode::UNAUTHORIZED);

    // Enroll and seed the Restricted board properly.
    std::fs::write(host_dir.path().join("note.md"), b"private board\n").unwrap();
    let host = LivePeer::start(
        host_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&admin.seed()),
        true,
        &trust_entries,
        None,
    )
    .await;
    enroll_board(
        &client,
        server.base_url(),
        &board,
        &host.addr,
        true,
        Some(&trust_entries),
        None,
    )
    .await;

    let seed = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &admin,
        &host.addr,
        WakeReason::Edit,
        now_secs(),
        [0x64; 16],
    );
    post_wake_and_expect_settled(&client, &format!("{}/wake", server.base_url()), &seed).await;
    host.stop();

    // 2. Bad wake auth (wrong link MAC and wrong device sig) -> 401.
    let mut bad_link = build_link_wake_body(
        &board,
        &info.endpoint_id,
        &dummy_addr,
        WakeReason::Invite,
        now_secs(),
        [0x65; 16],
    );
    bad_link["auth"]["mac"] = json!(HEXLOWER.encode(&[0xffu8; 32]));
    let bad_wake_resp = client
        .post(format!("{}/wake", server.base_url()))
        .json(&bad_link)
        .send()
        .await
        .expect("bad wake mac");
    assert_eq!(bad_wake_resp.status(), StatusCode::UNAUTHORIZED);

    // 3. First private-board link-holder wake (no peer online -> exits `no_peer` and persists cooldown).
    let link1 = build_link_wake_body(
        &board,
        &info.endpoint_id,
        &dummy_addr,
        WakeReason::Invite,
        now_secs(),
        [0x66; 16],
    );
    let r1 = tokio::time::timeout(
        BUDGET,
        client
            .post(format!("{}/wake", server.base_url()))
            .json(&link1)
            .send(),
    )
    .await
    .expect("link1 timeout")
    .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let lines1 = parse_ndjson(&r1.text().await.unwrap());
    assert_eq!(
        lines1.last().unwrap()["status"],
        "no_peer",
        "expected no_peer when no peer is online: {lines1:?}"
    );

    // 4. Immediate burst repeat by link-holder -> 429 Too Many Requests + Retry-After (before 200).
    let link2 = build_link_wake_body(
        &board,
        &info.endpoint_id,
        &dummy_addr,
        WakeReason::Invite,
        now_secs(),
        [0x67; 16],
    );
    let r2 = client
        .post(format!("{}/wake", server.base_url()))
        .json(&link2)
        .send()
        .await
        .expect("link2 burst");
    assert_eq!(
        r2.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "burst private-board link wake must return 429 before 200"
    );
    assert!(
        r2.headers().get("retry-after").is_some(),
        "429 must include Retry-After header"
    );

    // 5. Cold-restart the server process: persisted `last_restricted_wake_ms` must STILL enforce 429 before 200!
    server.stop_gracefully().await;
    let server2 = ServerProcess::spawn(data.path(), &relay, server_opts).await;

    let link3 = build_link_wake_body(
        &board,
        &info.endpoint_id,
        &dummy_addr,
        WakeReason::Invite,
        now_secs(),
        [0x68; 16],
    );
    let r3 = client
        .post(format!("{}/wake", server2.base_url()))
        .json(&link3)
        .send()
        .await
        .expect("link3 after restart");
    assert_eq!(
        r3.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "persisted no_peer cooldown must return 429 before 200 across server restart"
    );
    assert!(r3.headers().get("retry-after").is_some());
}

/// Scenario 7: `peer_addr` IP-strip & relay-allowlist SSRF guard.
/// Malicious `peer_addr` with private/loopback `ip_addrs` and a rogue relay URL is sanitized
/// to the allowlisted relay only; zero packets hit the local trap sockets.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peer_addr_ip_strip_and_relay_allowlist_ssrf_guard() {
    let relay = HermeticRelay::init().await;
    let data = TempDirGuard::new("ssrf-data");
    let host_dir = TempDirGuard::new("ssrf-host");

    let server = ServerProcess::spawn(data.path(), &relay, ServerSpawnOpts::default()).await;
    let client = reqwest::Client::new();
    let info = fetch_info(&client, server.base_url()).await;

    let admin = DeviceKey::from_seed(&[0x71; 32]);
    let board = BoardSecret::CreatorBound {
        nonce: [0x72; 32],
        creator: admin.id(),
    };
    let trust_entries = vec![
        admin.bound_genesis(&board.topic(), None),
        admin.grant(info.device_id, Role::Member, [1; 16]),
    ];

    std::fs::write(host_dir.path().join("ssrf.md"), b"relay only\n").unwrap();
    let host = LivePeer::start(
        host_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&admin.seed()),
        true,
        &trust_entries,
        None,
    )
    .await;
    enroll_board(
        &client,
        server.base_url(),
        &board,
        &host.addr,
        true,
        Some(&trust_entries),
        None,
    )
    .await;

    // Bind trap UDP and TCP sockets on 127.0.0.1 to detect any forbidden direct IP or rogue relay dial.
    let udp_trap = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind udp trap");
    udp_trap.set_nonblocking(true).unwrap();
    let udp_trap_addr = udp_trap.local_addr().unwrap();

    let tcp_trap = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind tcp trap");
    tcp_trap.set_nonblocking(true).unwrap();
    let tcp_trap_addr = tcp_trap.local_addr().unwrap();
    let rogue_relay: Url = format!("http://{tcp_trap_addr}").parse().unwrap();

    // Build malicious peer_addr: real endpoint id + trap loopback IP + cloud metadata IP + rogue relay + allowlisted relay.
    let malicious_addr = EndpointAddr::from_parts(
        host.addr.id,
        vec![
            TransportAddr::Ip(udp_trap_addr),
            TransportAddr::Ip(SocketAddr::from(([169, 254, 169, 254], 80))),
            TransportAddr::Ip(SocketAddr::from(([10, 0, 0, 1], 443))),
            TransportAddr::Relay(RelayUrl::from(rogue_relay)),
            TransportAddr::Relay(RelayUrl::from(relay.relay_url.clone())),
        ],
    );

    let wake = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &admin,
        &malicious_addr,
        WakeReason::Edit,
        now_secs(),
        [0x73; 16],
    );
    post_wake_and_expect_settled(&client, &format!("{}/wake", server.base_url()), &wake).await;

    // Assert zero packets reached either trap socket.
    let mut buf = [0u8; 64];
    assert!(
        udp_trap.recv_from(&mut buf).is_err(),
        "server must strip direct IP addresses from peer_addr (UDP trap received packet)"
    );
    assert!(
        tcp_trap.accept().is_err(),
        "server must strip non-allowlisted relay URLs from peer_addr (TCP rogue relay received connection)"
    );

    host.stop();
}

/// Scenario 8: Inbox cap + `InboxOverflow` propagation to returning Admin.
/// 64 requests fill `REQUEST_INBOX_CAP`; 65th request persists `inbox_overflow = true`;
/// returning Admin receives verified `MeshMsg::InboxOverflow` and sets `inboxOverflow: true`
/// in `.riftpipe-auth.json` (`auth_state_json()`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inbox_cap_and_inbox_overflow_propagates_to_admin() {
    let relay = HermeticRelay::init().await;
    let data = TempDirGuard::new("inbox-data");
    let admin_dir = TempDirGuard::new("inbox-admin");
    let j64_dir = TempDirGuard::new("inbox-j64");
    let j65_dir = TempDirGuard::new("inbox-j65");

    let server = ServerProcess::spawn(data.path(), &relay, ServerSpawnOpts::default()).await;
    let client = reqwest::Client::new();
    let info = fetch_info(&client, server.base_url()).await;

    let admin = DeviceKey::from_seed(&[0x81; 32]);
    let board = BoardSecret::CreatorBound {
        nonce: [0x82; 32],
        creator: admin.id(),
    };
    let trust_entries = vec![
        admin.bound_genesis(&board.topic(), None),
        admin.grant(info.device_id, Role::Member, [1; 16]),
    ];

    std::fs::write(admin_dir.path().join("board.md"), b"restricted\n").unwrap();
    let host = LivePeer::start(
        admin_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&admin.seed()),
        true,
        &trust_entries,
        None,
    )
    .await;
    enroll_board(
        &client,
        server.base_url(),
        &board,
        &host.addr,
        true,
        Some(&trust_entries),
        None,
    )
    .await;

    let seed = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &admin,
        &host.addr,
        WakeReason::Edit,
        now_secs(),
        [0x83; 16],
    );
    post_wake_and_expect_settled(&client, &format!("{}/wake", server.base_url()), &seed).await;
    host.stop();
    server.stop_gracefully().await;

    // Pre-populate 63 signed join requests in the encrypted bundle (REQUEST_INBOX_CAP - 1).
    let store = open_test_store(data.path());
    let (identity, _) = load_or_create_identity(store.storage(), store.crypto())
        .await
        .unwrap();
    let (meta, meta_etag) = store.load_meta(&board).await.unwrap();
    let (mut bundle, bundle_etag) = store
        .load_bundle(&board, &meta, &identity.enc_key())
        .await
        .unwrap();
    let server_key = DeviceKey::from_seed(&identity.device_seed);
    for i in 0..(REQUEST_INBOX_CAP - 1) {
        let mut seed_bytes = [0u8; 32];
        seed_bytes[0] = 0xa0;
        seed_bytes[1] = i as u8;
        let dk = DeviceKey::from_seed(&seed_bytes);
        let req = JoinRequest::create(&dk, format!("PreReq-{i}"));
        bundle.pending_requests.push((req, now_ms()));
    }
    store
        .commit_state(
            &board,
            &server_key,
            meta,
            Some(meta_etag),
            Some((bundle, Some(bundle_etag))),
            true,
            now_ms(),
        )
        .await
        .expect("commit 63 pre-seeded requests");

    // Restart server and submit 64th (fills cap) and 65th (triggers inbox_overflow).
    let server2 = ServerProcess::spawn(data.path(), &relay, ServerSpawnOpts::default()).await;

    let j64 = LivePeer::start(
        j64_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&[0x91; 32]),
        true,
        &[],
        Some("Req64"),
    )
    .await;
    let w64 = build_link_wake_body(
        &board,
        &info.endpoint_id,
        &j64.addr,
        WakeReason::Invite,
        now_secs(),
        [0x84; 16],
    );
    post_wake_and_expect_settled(&client, &format!("{}/wake", server2.base_url()), &w64).await;
    j64.stop();

    let (m64, _) = store.load_meta(&board).await.unwrap();
    let (b64, _) = store
        .load_bundle(&board, &m64, &identity.enc_key())
        .await
        .unwrap();
    assert_eq!(b64.pending_requests.len(), REQUEST_INBOX_CAP);
    assert!(!b64.inbox_overflow, "64th request must not overflow yet");

    let j65 = LivePeer::start(
        j65_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&[0x92; 32]),
        true,
        &[],
        Some("Req65Overflow"),
    )
    .await;
    let w65 = build_link_wake_body(
        &board,
        &info.endpoint_id,
        &j65.addr,
        WakeReason::Invite,
        now_secs(),
        [0x85; 16],
    );
    post_wake_and_expect_settled(&client, &format!("{}/wake", server2.base_url()), &w65).await;
    j65.stop();

    let (m65, _) = store.load_meta(&board).await.unwrap();
    let (b65, _) = store
        .load_bundle(&board, &m65, &identity.enc_key())
        .await
        .unwrap();
    assert_eq!(b65.pending_requests.len(), REQUEST_INBOX_CAP);
    assert!(b65.inbox_overflow, "65th request must persist inbox_overflow");

    // Returning Admin wakes server -> must receive MeshMsg::InboxOverflow and mark inboxOverflow=true.
    let admin_return = LivePeer::start(
        admin_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&admin.seed()),
        true,
        &[],
        None,
    )
    .await;
    let admin_wake = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &admin,
        &admin_return.addr,
        WakeReason::Catchup,
        now_secs(),
        [0x86; 16],
    );
    post_wake_and_expect_settled(&client, &format!("{}/wake", server2.base_url()), &admin_wake)
        .await;

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(auth_json) = admin_return.read_auth_json() {
            if auth_json.get("inboxOverflow").and_then(|v| v.as_bool()) == Some(true) {
                break;
            }
        }
        assert!(
            Instant::now() < deadline,
            "Admin .riftpipe-auth.json did not record inboxOverflow=true: {:?}",
            admin_return.read_auth_json()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    admin_return.stop();
}

/// Scenario 9: Concurrent `If-Match` CAS merge without lost writes.
/// Two independent `BoardStore` writers loaded at the exact same initial ETag race to commit
/// disjoint file edits AND concurrent text edits to a shared file; both succeed via
/// ETag/`If-Match` CRDT-merge retries with zero lost writes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_if_match_cas_merge_no_lost_writes() {
    let data = TempDirGuard::new("cas-merge-data");
    let storage: Arc<dyn Storage> = Arc::new(LocalDirStorage::new(data.path()).unwrap());
    let crypto = StorageCrypto::new(TEST_STORAGE_KEY, None);

    let store_init = BoardStore::new(storage.clone(), crypto.clone()).with_allow_dev_urls(true);
    let (identity, _) = load_or_create_identity(storage.as_ref(), &crypto)
        .await
        .unwrap();
    let server_key = DeviceKey::from_seed(&identity.device_seed);

    let admin = DeviceKey::from_seed(&[0x93; 32]);
    let board = BoardSecret::CreatorBound {
        nonce: [0x94; 32],
        creator: admin.id(),
    };
    let topic = board.topic();

    // Seed initial bundle with a shared file `shared.md`.
    let mut base_syncer = Syncer::new("seed-writer");
    let _ = base_syncer.local_text("shared.md", "line0\n");
    let mut base_meta = riftpipe::server::bundle::BoardMetaV1 {
        format: riftpipe::server::bundle::FORMAT_V1,
        topic,
        meta_gen: 0,
        min_bundle_gen: 0,
        claimed: false,
        auth_caught_up: true,
        trust: Vec::new(),
        last_member_wake_ms: 0,
        last_link_wake_ms: 0,
        seed_device_id: None,
    };
    let base_bundle = BoardBundleV1 {
        format: riftpipe::server::bundle::FORMAT_V1,
        topic,
        bundle_gen: 0,
        board,
        claimed: false,
        auth_caught_up: true,
        trust: Vec::new(),
        epochs: Vec::new(),
        durable_paths: base_syncer.all_durable(),
        files: Vec::new(),
        pending_requests: Vec::new(),
        inbox_overflow: false,
        peers: Vec::new(),
    };
    let seeded = store_init
        .commit_state(
            &board,
            &server_key,
            base_meta.clone(),
            None,
            Some((base_bundle, None)),
            true,
            now_ms(),
        )
        .await
        .expect("initial seed commit");
    base_meta = seeded.meta.clone();
    let base_meta_etag = seeded.meta_etag.clone();
    let base_bundle_etag = seeded.bundle_etag.clone().expect("bundle_etag");

    // Two concurrent stores load the SAME snapshot (same meta_etag & bundle_etag).
    let store_a = BoardStore::new(storage.clone(), crypto.clone()).with_allow_dev_urls(true);
    let store_b = BoardStore::new(storage.clone(), crypto.clone()).with_allow_dev_urls(true);

    let (mut bundle_a, _) = store_a
        .load_bundle(&board, &base_meta, &identity.enc_key())
        .await
        .unwrap();
    let (mut bundle_b, _) = store_b
        .load_bundle(&board, &base_meta, &identity.enc_key())
        .await
        .unwrap();

    // Writer A adds `from_a.md` and edits `shared.md`.
    let mut sync_a = Syncer::new("writer-a");
    for rec in &bundle_a.durable_paths {
        let _ = sync_a.import_committed_text(rec);
    }
    let _ = sync_a.local_text("from_a.md", "written by A\n");
    let _ = sync_a.local_text("shared.md", "line0\nedit-by-A\n");
    bundle_a.durable_paths = sync_a.all_durable();

    // Writer B adds `from_b.md` and concurrently edits `shared.md`.
    let mut sync_b = Syncer::new("writer-b");
    for rec in &bundle_b.durable_paths {
        let _ = sync_b.import_committed_text(rec);
    }
    let _ = sync_b.local_text("from_b.md", "written by B\n");
    let _ = sync_b.local_text("shared.md", "line0\nedit-by-B\n");
    bundle_b.durable_paths = sync_b.all_durable();

    // Race both commits concurrently against the same initial ETags.
    let t0 = now_ms();
    let (res_a, res_b) = tokio::join!(
        store_a.commit_state(
            &board,
            &server_key,
            base_meta.clone(),
            Some(base_meta_etag.clone()),
            Some((bundle_a, Some(base_bundle_etag.clone()))),
            true,
            t0,
        ),
        store_b.commit_state(
            &board,
            &server_key,
            base_meta,
            Some(base_meta_etag),
            Some((bundle_b, Some(base_bundle_etag))),
            true,
            t0 + 1,
        )
    );
    res_a.expect("writer A commit must succeed (possibly via If-Match retry)");
    res_b.expect("writer B commit must succeed (possibly via If-Match retry)");

    // Reload from a fresh cold BoardStore and verify ZERO lost writes.
    let store_check = BoardStore::new(storage, crypto).with_allow_dev_urls(true);
    let (final_meta, _) = store_check.load_meta(&board).await.unwrap();
    assert!(
        final_meta.min_bundle_gen >= 3,
        "expected >= 3 bundle generations (seed + A + B), got {}",
        final_meta.min_bundle_gen
    );
    let (final_bundle, _) = store_check
        .load_bundle(&board, &final_meta, &identity.enc_key())
        .await
        .unwrap();

    let a_bytes = extract_text_file(&final_bundle, "from_a.md").expect("from_a.md present");
    let b_bytes = extract_text_file(&final_bundle, "from_b.md").expect("from_b.md present");
    let shared_bytes = extract_text_file(&final_bundle, "shared.md").expect("shared.md present");
    let shared_str = String::from_utf8_lossy(&shared_bytes);

    assert_eq!(a_bytes, b"written by A\n");
    assert_eq!(b_bytes, b"written by B\n");
    assert!(
        shared_str.contains("edit-by-A") && shared_str.contains("edit-by-B"),
        "concurrent text edits must CRDT-merge with zero lost writes, got: {shared_str:?}"
    );
}

/// Scenario 10: Bundle rollback detection fails closed.
/// Replacing `bundles/<topic>.rpb` with an older generation (`bundle_gen < meta.min_bundle_gen`)
/// fails closed on cold `BoardStore::load_bundle` AND causes a live `ServerProcess` wake to
/// refuse serving the rolled-back bundle.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bundle_rollback_detection_fails_closed() {
    let relay = HermeticRelay::init().await;
    let data = TempDirGuard::new("rollback-data");
    let host_dir = TempDirGuard::new("rollback-host");

    let server = ServerProcess::spawn(data.path(), &relay, ServerSpawnOpts::default()).await;
    let client = reqwest::Client::new();
    let info = fetch_info(&client, server.base_url()).await;

    let admin = DeviceKey::from_seed(&[0xa1; 32]);
    let board = BoardSecret::CreatorBound {
        nonce: [0xa2; 32],
        creator: admin.id(),
    };
    let trust_entries = vec![
        admin.bound_genesis(&board.topic(), None),
        admin.grant(info.device_id, Role::Member, [1; 16]),
    ];

    std::fs::write(host_dir.path().join("ver.md"), b"gen 1\n").unwrap();
    let host = LivePeer::start(
        host_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&admin.seed()),
        true,
        &trust_entries,
        None,
    )
    .await;
    enroll_board(
        &client,
        server.base_url(),
        &board,
        &host.addr,
        true,
        Some(&trust_entries),
        None,
    )
    .await;

    // Commit generation 1.
    let w1 = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &admin,
        &host.addr,
        WakeReason::Edit,
        now_secs(),
        [0xa3; 16],
    );
    post_wake_and_expect_settled(&client, &format!("{}/wake", server.base_url()), &w1).await;

    let store = open_test_store(data.path());
    let bkey = bundle_key(&board.topic());
    let gen1_bundle_ciphertext = store
        .storage()
        .get(&bkey, 64 * 1024 * 1024)
        .await
        .unwrap()
        .bytes;

    // Commit generation 2.
    host.write_and_notify("ver.md", b"gen 1\ngen 2\n");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let w2 = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &admin,
        &host.addr,
        WakeReason::Edit,
        now_secs(),
        [0xa4; 16],
    );
    post_wake_and_expect_settled(&client, &format!("{}/wake", server.base_url()), &w2).await;

    let (meta2, _) = store.load_meta(&board).await.unwrap();
    assert!(
        meta2.min_bundle_gen >= 2,
        "expected min_bundle_gen >= 2 after second commit, got {}",
        meta2.min_bundle_gen
    );

    // Stop server and tamper with storage: overwrite bundles/<topic>.rpb with older gen-1 ciphertext.
    server.stop_gracefully().await;
    let gen2_etag = store
        .storage()
        .get(&bkey, 64 * 1024 * 1024)
        .await
        .unwrap()
        .etag;
    store
        .storage()
        .put_if_match(&bkey, gen1_bundle_ciphertext, &gen2_etag)
        .await
        .expect("plant rolled-back gen-1 bundle");

    // 1. Cold BoardStore::load_bundle must fail closed with BundleError::Rollback.
    let cold_store = open_test_store(data.path());
    let (identity, _) = load_or_create_identity(cold_store.storage(), cold_store.crypto())
        .await
        .unwrap();
    let (loaded_meta, _) = cold_store.load_meta(&board).await.unwrap();
    let err = cold_store
        .load_bundle(&board, &loaded_meta, &identity.enc_key())
        .await
        .expect_err("rolled-back bundle must fail closed");
    assert!(
        matches!(err, BundleError::Rollback(_)),
        "expected BundleError::Rollback, got {err:?}"
    );

    // 2. Live ServerProcess wake must also fail closed and NOT settle with rolled-back state.
    let server2 = ServerProcess::spawn(data.path(), &relay, ServerSpawnOpts::default()).await;
    let w3 = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &admin,
        &host.addr,
        WakeReason::Catchup,
        now_secs(),
        [0xa5; 16],
    );
    let r3 = tokio::time::timeout(
        BUDGET,
        client
            .post(format!("{}/wake", server2.base_url()))
            .json(&w3)
            .send(),
    )
    .await
    .expect("rollback wake timeout")
    .unwrap();
    let status3 = r3.status();
    let body3 = r3.text().await.unwrap_or_default();
    let settled = if status3 == StatusCode::OK {
        parse_ndjson(&body3)
            .iter()
            .any(|l| l["status"] == "settled")
    } else {
        false
    };
    assert!(
        !settled,
        "live server must fail closed on rolled-back bundle (status={status3}, body={body3:?}, logs={})",
        server2.stderr_logs()
    );

    host.stop();
}
