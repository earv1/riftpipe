//! Hermetic integration tests for `riftpipe server [--always-on]` wake lifecycle.
//!
//! Designed to run under `deploy/ci/hermetic-net.sh`:
//! ```bash
//! cargo build --bin riftpipe && deploy/ci/hermetic-net.sh target/debug/riftpipe cargo nextest run --test server_wake
//! ```
//! When `RIFTPIPE_IROH_RELAY` is set (by `hermetic-net.sh`), every test server and peer uses
//! that local relay. When invoked standalone without `hermetic-net.sh`, tests fall back to an
//! in-process plain-HTTP `iroh_relay::server::Server` on `127.0.0.1:0`.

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
    head_key, load_or_create_identity, BoardBundleV1, BoardMetaV1, BoardStore, StorageCrypto,
};
use riftpipe::server::storage::LocalDirStorage;
use riftpipe::sync::mesh::{JoinOpts, MeshConn};
use riftpipe::sync::tree::{TreePeer, REQUEST_INBOX_CAP};
use riftpipe_core::security::crypto::BoardSecret;
use riftpipe_core::security::epoch::{AccessMode, EpochBook};
use riftpipe_core::sync::head::{head_id_hex, open_head_outer, open_head_state, HEAD_BLOB_LEN};
use riftpipe_core::security::identity::{BoardBinding, DeviceId, DeviceKey, Role, TrustEntry, TrustLog};
use riftpipe_core::security::onboard::JoinRequest;
use riftpipe_core::network::reconnect::PeerBook;
use riftpipe_core::sync::{Change, Syncer, PROTOCOL_VERSION};
use riftpipe_core::security::ticket;
use riftpipe_core::network::wake::{mac_wake_link, sign_wake_device, WakeAuth, WakeReason};

const TEST_ADMIN_TOKEN: &str = "server-wake-integration-admin-token-0123456789abcdef";
const TEST_STORAGE_KEY: [u8; 32] = [0x5a; 32];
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
        "riftpipe-server-wake-{tag}-{}-{}",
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

/// Hermetic relay configuration: reuses `RIFTPIPE_IROH_RELAY` from `hermetic-net.sh`
/// when present, or spawns an in-process localhost relay otherwise.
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
        // Set env for in-process `MeshConn` peers in standalone runs.
        std::env::set_var("RIFTPIPE_IROH_RELAY", relay_url.as_str());
        Self {
            _server: Some(server),
            relay_url,
            pkarr_url,
        }
    }
}

#[derive(Clone)]
struct ServerSpawnOpts {
    always_on: bool,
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
            always_on: false,
            wake_grace_secs: 1,
            wake_no_peer_secs: 8,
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
        if opts.always_on {
            cmd.arg("--always-on");
        }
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
            .env(
                "COOLDOWN_MEMBER_SECS",
                opts.cooldown_member_secs.to_string(),
            )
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

    /// Send SIGTERM and wait for clean exit (up to 15s), returning exit status.
    async fn stop_gracefully(mut self) -> std::process::ExitStatus {
        let mut child = self.child.take().expect("server child");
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
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = child.try_wait().expect("try_wait on shutdown") {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let status = child.wait().expect("wait killed server");
                let logs = std::fs::read_to_string(&self.stderr_path).unwrap_or_default();
                panic!("riftpipe server did not exit cleanly after SIGTERM:\n{logs} ({status})");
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

struct ServerInfo {
    endpoint_id: [u8; 32],
    device_id: DeviceId,
    enc_pubkey: [u8; 32],
    protocol_version: u32,
    head_base_url: Option<String>,
}

fn decode_hex_32(s: &str) -> [u8; 32] {
    let bytes = HEXLOWER.decode(s.as_bytes()).expect("valid 64-hex");
    bytes.try_into().expect("32 bytes")
}

async fn fetch_info(client: &reqwest::Client, base: &str) -> (reqwest::header::HeaderMap, ServerInfo) {
    let resp = client
        .get(format!("{base}/info"))
        .send()
        .await
        .expect("GET /info");
    assert_eq!(resp.status(), StatusCode::OK);
    let headers = resp.headers().clone();
    let v: Value = resp.json().await.expect("parse /info json");
    let info = ServerInfo {
        endpoint_id: decode_hex_32(v["endpoint_id"].as_str().expect("endpoint_id")),
        device_id: decode_hex_32(v["device_id"].as_str().expect("device_id")),
        enc_pubkey: decode_hex_32(v["enc_pubkey"].as_str().expect("enc_pubkey")),
        protocol_version: v["protocol_version"].as_u64().expect("protocol_version") as u32,
        head_base_url: v["head_base_url"].as_str().map(str::to_string),
    };
    (headers, info)
}

fn make_ticket(board: &BoardSecret, host_addr: &EndpointAddr) -> String {
    let host_bytes = postcard::to_allocvec(host_addr).expect("encode host_addr");
    ticket::encode(board, &host_bytes, &[]).expect("encode ticket")
}

async fn enroll_claimed_board(
    client: &reqwest::Client,
    base: &str,
    board: &BoardSecret,
    host_addr: &EndpointAddr,
    trust_entries: &[TrustEntry],
) -> Value {
    let body = json!({
        "ticket": make_ticket(board, host_addr),
        "claimed": true,
        "trust_entries": trust_entries,
    });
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

fn reason_str(r: WakeReason) -> &'static str {
    match r {
        WakeReason::Edit => "edit",
        WakeReason::Catchup => "catchup",
        WakeReason::Invite => "invite",
    }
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

/// Live native mesh peer driven by production `MeshConn::join_with` + `riftpipe::sync::mesh::run`.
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
        // Only save initial auth when trust entries were explicitly seeded (e.g., Admin);
        // unapproved joiners start with empty auth and learn trust from the server.
        if !initial_trust.is_empty() {
            peer.save_auth(dir);
        }

        let conn = MeshConn::join_with(JoinOpts {
            board,
            bootstrap: None,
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
        let (tx, mut rx) = mpsc::unbounded_channel::<PathBuf>();
        let dir_owned = dir.to_path_buf();
        let task = tokio::spawn(async move {
            let _ = riftpipe::sync::mesh::run(conn, &dir_owned, &mut peer, &mut rx, false).await;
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

    fn read_auth_json(&self) -> Option<Value> {
        let raw = std::fs::read_to_string(self.dir.join(".riftpipe-auth.json")).ok()?;
        serde_json::from_str(&raw).ok()
    }

    fn stop(self) {
        self.task.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn admin_enroll_and_info() {
    let relay = HermeticRelay::init().await;
    let data = TempDirGuard::new("admin-info");
    let head_base = "http://127.0.0.1:9999/heads".to_string();
    let server = ServerProcess::spawn(
        data.path(),
        &relay,
        ServerSpawnOpts {
            head_base_url: Some(head_base.clone()),
            ..Default::default()
        },
    )
    .await;
    let client = reqwest::Client::new();

    // GET /healthz: 200 OK, "ok\n", no wildcard CORS.
    let hz = client
        .get(format!("{}/healthz", server.base_url()))
        .send()
        .await
        .expect("GET /healthz");
    assert_eq!(hz.status(), StatusCode::OK);
    assert!(
        hz.headers().get("access-control-allow-origin").is_none(),
        "/healthz must not emit CORS headers"
    );
    assert_eq!(hz.text().await.unwrap(), "ok\n");

    // GET /info: public identity JSON with wildcard CORS.
    let (info_headers, info) = fetch_info(&client, server.base_url()).await;
    assert_eq!(
        info_headers
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("*")
    );
    assert_eq!(info.protocol_version, PROTOCOL_VERSION);
    assert_ne!(info.enc_pubkey, [0u8; 32]);
    assert_eq!(info.head_base_url.as_deref(), Some(head_base.as_str()));

    let admin = DeviceKey::from_seed(&[0x01; 32]);
    let board = BoardSecret::CreatorBound {
        nonce: [0x02; 32],
        creator: admin.id(),
    };
    let genesis = admin.bound_genesis(&board.topic(), None);
    let host_addr = EndpointAddr::new(SecretKey::from_bytes(&rand::random()).public());
    let enroll_body = json!({
        "ticket": make_ticket(&board, &host_addr),
        "claimed": true,
        "trust_entries": [genesis],
    });

    // POST /admin/boards: missing or wrong Bearer token -> 401, no CORS.
    let unauth = client
        .post(format!("{}/admin/boards", server.base_url()))
        .json(&enroll_body)
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    assert!(unauth.headers().get("access-control-allow-origin").is_none());

    let wrong = client
        .post(format!("{}/admin/boards", server.base_url()))
        .header("authorization", "Bearer wrong-token-0123456789abcdef0123456789")
        .json(&enroll_body)
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

    // POST /admin/boards: valid Bearer token -> 200 OK with topic, head_id, head_url.
    let expected_topic = HEXLOWER.encode(&board.topic());
    let expected_head = head_id_hex(&board);
    let expected_head_url = format!("{head_base}/{expected_head}");

    let r1 = client
        .post(format!("{}/admin/boards", server.base_url()))
        .header("authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
        .json(&enroll_body)
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    assert!(r1.headers().get("access-control-allow-origin").is_none());
    let v1: Value = r1.json().await.unwrap();
    assert_eq!(v1["topic"], expected_topic);
    assert_eq!(v1["head_id"], expected_head);
    assert_eq!(v1["head_url"], expected_head_url);

    // Idempotent re-enrollment returns the same payload.
    let r2 = client
        .post(format!("{}/admin/boards", server.base_url()))
        .header("authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
        .json(&enroll_body)
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let v2: Value = r2.json().await.unwrap();
    assert_eq!(v2, v1);

    // DELETE /admin/boards/{topic}: auth required, then 204 and idempotent.
    let del_unauth = client
        .delete(format!(
            "{}/admin/boards/{expected_topic}",
            server.base_url()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(del_unauth.status(), StatusCode::UNAUTHORIZED);

    let del_ok = client
        .delete(format!(
            "{}/admin/boards/{expected_topic}",
            server.base_url()
        ))
        .header("authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
        .send()
        .await
        .unwrap();
    assert_eq!(del_ok.status(), StatusCode::NO_CONTENT);

    // After deletion, a signed wake for that topic is rejected with 401 (unknown topic).
    let wake_body = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &admin,
        &host_addr,
        WakeReason::Catchup,
        now_secs(),
        rand::random(),
    );
    let wake_resp = client
        .post(format!("{}/wake", server.base_url()))
        .json(&wake_body)
        .send()
        .await
        .unwrap();
    assert_eq!(wake_resp.status(), StatusCode::UNAUTHORIZED);

    let status = server.stop_gracefully().await;
    assert!(status.success(), "server should exit cleanly on SIGTERM");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wake_auth_and_preseed_gate() {
    let relay = HermeticRelay::init().await;
    let data = TempDirGuard::new("auth-preseed");
    let admin_dir = TempDirGuard::new("auth-preseed-admin");
    let server = ServerProcess::spawn(
        data.path(),
        &relay,
        ServerSpawnOpts {
            wake_grace_secs: 1,
            wake_no_peer_secs: 10,
            wake_cap_secs: 25,
            cooldown_member_secs: 0,
            cooldown_restricted_secs: 0,
            ..Default::default()
        },
    )
    .await;
    let client = reqwest::Client::new();
    let (_, info) = fetch_info(&client, server.base_url()).await;

    let admin = DeviceKey::from_seed(&[0x11; 32]);
    let member = DeviceKey::from_seed(&[0x12; 32]);
    let board = BoardSecret::CreatorBound {
        nonce: [0x13; 32],
        creator: admin.id(),
    };
    let unknown_board = BoardSecret::Legacy([0x99; 32]);

    let genesis = admin.bound_genesis(&board.topic(), None);
    let grant_server = admin.grant(info.device_id, Role::Member, [1; 16]);
    let grant_member = admin.grant(member.id(), Role::Member, [2; 16]);

    std::fs::write(admin_dir.path().join("seed.md"), "seeded by admin\n").unwrap();
    let admin_peer = LivePeer::start(
        admin_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&[0x11; 32]),
        true,
        &[genesis.clone(), grant_server.clone(), grant_member.clone()],
        None,
    )
    .await;

    enroll_claimed_board(
        &client,
        server.base_url(),
        &board,
        &admin_peer.addr,
        &[genesis, grant_server, grant_member],
    )
    .await;

    let ghost_addr = EndpointAddr::from_parts(
        SecretKey::from_bytes(&rand::random()).public(),
        vec![TransportAddr::Relay(RelayUrl::from(relay.relay_url.clone()))],
    );

    // 1. Unknown topic -> 401.
    let unknown_wake = build_link_wake_body(
        &unknown_board,
        &info.endpoint_id,
        &ghost_addr,
        WakeReason::Catchup,
        now_secs(),
        rand::random(),
    );
    let r = client
        .post(format!("{}/wake", server.base_url()))
        .json(&unknown_wake)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        r.headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("*")
    );

    // 2. Bad Ed25519 signature -> 401.
    let mut bad_sig = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &admin,
        &admin_peer.addr,
        WakeReason::Edit,
        now_secs(),
        rand::random(),
    );
    bad_sig["auth"]["sig"] = json!(HEXLOWER.encode(&[0u8; 64]));
    let r = client
        .post(format!("{}/wake", server.base_url()))
        .json(&bad_sig)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    // 3. Bad link MAC -> 401.
    let mut bad_mac = build_link_wake_body(
        &board,
        &info.endpoint_id,
        &ghost_addr,
        WakeReason::Invite,
        now_secs(),
        rand::random(),
    );
    bad_mac["auth"]["mac"] = json!(HEXLOWER.encode(&[0xffu8; 32]));
    let r = client
        .post(format!("{}/wake", server.base_url()))
        .json(&bad_mac)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    // 4. Skewed timestamp (past and future beyond 300s skew) -> 401.
    for skewed_ts in [now_secs().saturating_sub(600), now_secs() + 600] {
        let skewed = build_device_wake_body(
            &board.topic(),
            &info.endpoint_id,
            &admin,
            &admin_peer.addr,
            WakeReason::Edit,
            skewed_ts,
            rand::random(),
        );
        let r = client
            .post(format!("{}/wake", server.base_url()))
            .json(&skewed)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    }

    // 5. Pre-seed "link" wake -> 401 (blocked while !meta.auth_caught_up).
    let preseed_link = build_link_wake_body(
        &board,
        &info.endpoint_id,
        &ghost_addr,
        WakeReason::Invite,
        now_secs(),
        rand::random(),
    );
    let r = client
        .post(format!("{}/wake", server.base_url()))
        .json(&preseed_link)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    // 6. Pre-seed non-Admin Member "device" wake -> 401 (only Admin may seed a claimed board).
    let preseed_member = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &member,
        &ghost_addr,
        WakeReason::Catchup,
        now_secs(),
        rand::random(),
    );
    let r = client
        .post(format!("{}/wake", server.base_url()))
        .json(&preseed_member)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    // 7. Admin "device" seed wake succeeds, streams NDJSON, syncs seed.md, and sets auth_caught_up.
    let seed_wake = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &admin,
        &admin_peer.addr,
        WakeReason::Edit,
        now_secs(),
        rand::random(),
    );
    let resp = tokio::time::timeout(
        BUDGET,
        client
            .post(format!("{}/wake", server.base_url()))
            .json(&seed_wake)
            .send(),
    )
    .await
    .expect("seed wake response timeout")
    .expect("POST /wake");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("application/x-ndjson")
    );
    assert_eq!(
        resp.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert_eq!(
        resp.headers()
            .get("x-accel-buffering")
            .and_then(|v| v.to_str().ok()),
        Some("no")
    );
    let text = tokio::time::timeout(BUDGET, resp.text())
        .await
        .expect("seed wake stream timeout")
        .unwrap();
    let lines = parse_ndjson(&text);
    assert_eq!(lines[0]["status"], "waking");
    let terminal = lines.last().expect("terminal NDJSON line");
    assert_eq!(
        terminal["status"],
        "settled",
        "seed wake must settle; lines={lines:?}\nserver logs:\n{}",
        server.stderr_logs()
    );
    assert_eq!(terminal["saved"], true);
    assert_eq!(terminal["head"], head_id_hex(&board));

    // 8. Exact replay of the admitted nonce -> 401.
    let replay = client
        .post(format!("{}/wake", server.base_url()))
        .json(&seed_wake)
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::UNAUTHORIZED);

    // Verify encrypted meta & bundle persisted auth_caught_up + seed.md.
    let store = open_test_store(data.path());
    let (meta, _) = store.load_meta(&board).await.expect("load_meta");
    assert!(meta.auth_caught_up, "seed wake must persist auth_caught_up");
    let (identity, _) = load_or_create_identity(store.storage(), store.crypto())
        .await
        .unwrap();
    let (bundle, _) = store
        .load_bundle(&board, &meta, &identity.enc_key())
        .await
        .expect("load_bundle");
    assert_eq!(
        extract_text_file(&bundle, "seed.md").as_deref(),
        Some(b"seeded by admin\n".as_slice())
    );

    // 9. Post-seed "link" wake is now admitted (200 OK instead of 401).
    let joiner_dir = TempDirGuard::new("auth-preseed-joiner");
    let joiner_peer = LivePeer::start(
        joiner_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&[0x19; 32]),
        true,
        &[],
        Some("PostSeedJoiner"),
    )
    .await;
    let postseed_link = build_link_wake_body(
        &board,
        &info.endpoint_id,
        &joiner_peer.addr,
        WakeReason::Invite,
        now_secs(),
        rand::random(),
    );
    let resp2 = tokio::time::timeout(
        BUDGET,
        client
            .post(format!("{}/wake", server.base_url()))
            .json(&postseed_link)
            .send(),
    )
    .await
    .expect("post-seed link wake timeout")
    .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let text2 = tokio::time::timeout(BUDGET, resp2.text())
        .await
        .expect("post-seed stream timeout")
        .unwrap();
    let lines2 = parse_ndjson(&text2);
    assert_eq!(lines2[0]["status"], "waking");
    assert_eq!(
        lines2.last().unwrap()["status"],
        "settled",
        "post-seed link wake did not settle; lines={lines2:?}\nserver logs:\n{}",
        server.stderr_logs()
    );

    joiner_peer.stop();
    admin_peer.stop();
    let status = server.stop_gracefully().await;
    assert!(status.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_peer_persists_cooldown_and_429_before_200() {
    let relay = HermeticRelay::init().await;
    let data = TempDirGuard::new("no-peer-restart");
    let client = reqwest::Client::new();

    let server1 = ServerProcess::spawn(
        data.path(),
        &relay,
        ServerSpawnOpts {
            wake_grace_secs: 1,
            wake_no_peer_secs: 2,
            wake_cap_secs: 15,
            cooldown_member_secs: 60,
            cooldown_restricted_secs: 300,
            ..Default::default()
        },
    )
    .await;
    let (_, info1) = fetch_info(&client, server1.base_url()).await;

    let admin = DeviceKey::from_seed(&[0x21; 32]);
    let board = BoardSecret::CreatorBound {
        nonce: [0x22; 32],
        creator: admin.id(),
    };
    let genesis = admin.bound_genesis(&board.topic(), None);
    let ghost_addr = EndpointAddr::from_parts(
        SecretKey::from_bytes(&rand::random()).public(),
        vec![TransportAddr::Relay(RelayUrl::from(relay.relay_url.clone()))],
    );

    enroll_claimed_board(&client, server1.base_url(), &board, &ghost_addr, &[genesis]).await;

    // Cold wake with unreachable peer times out with no_peer and persists last_member_wake_ms.
    let wake1 = build_device_wake_body(
        &board.topic(),
        &info1.endpoint_id,
        &admin,
        &ghost_addr,
        WakeReason::Catchup,
        now_secs(),
        rand::random(),
    );
    let resp1 = tokio::time::timeout(
        BUDGET,
        client
            .post(format!("{}/wake", server1.base_url()))
            .json(&wake1)
            .send(),
    )
    .await
    .expect("no_peer wake timeout")
    .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    let text1 = tokio::time::timeout(BUDGET, resp1.text())
        .await
        .expect("no_peer stream timeout")
        .unwrap();
    let lines1 = parse_ndjson(&text1);
    assert_eq!(lines1[0]["status"], "waking");
    assert_eq!(lines1.last().unwrap()["status"], "no_peer");
    assert_eq!(lines1.last().unwrap()["saved"], false);

    // Persisted meta on disk records the member cooldown without advancing min_bundle_gen.
    let store = open_test_store(data.path());
    let (meta, _) = store.load_meta(&board).await.expect("load_meta");
    assert!(meta.last_member_wake_ms > 0);
    assert_eq!(meta.min_bundle_gen, 0);

    // Restart a fresh server process against the same DATA_DIR (cold memory caches).
    let st1 = server1.stop_gracefully().await;
    assert!(st1.success());

    let server2 = ServerProcess::spawn(
        data.path(),
        &relay,
        ServerSpawnOpts {
            wake_grace_secs: 1,
            wake_no_peer_secs: 2,
            wake_cap_secs: 15,
            cooldown_member_secs: 60,
            cooldown_restricted_secs: 300,
            ..Default::default()
        },
    )
    .await;
    let (_, info2) = fetch_info(&client, server2.base_url()).await;
    assert_eq!(
        info2.endpoint_id, info1.endpoint_id,
        "server endpoint identity must persist across restarts"
    );
    assert_eq!(info2.device_id, info1.device_id);

    // Fresh wake request immediately returns 429 + Retry-After before flushing 200 OK.
    let wake2 = build_device_wake_body(
        &board.topic(),
        &info2.endpoint_id,
        &admin,
        &ghost_addr,
        WakeReason::Catchup,
        now_secs(),
        rand::random(),
    );
    let resp2 = client
        .post(format!("{}/wake", server2.base_url()))
        .json(&wake2)
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry_after: u64 = resp2
        .headers()
        .get("retry-after")
        .expect("Retry-After header")
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        retry_after > 0 && retry_after <= 60,
        "unexpected Retry-After: {retry_after}"
    );
    let body2 = resp2.text().await.unwrap();
    assert!(
        !body2.contains("\"waking\""),
        "429 must reject before flushing NDJSON 200 OK; got {body2}"
    );

    let st2 = server2.stop_gracefully().await;
    assert!(st2.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peer_addr_ssrf_sanitization() {
    let relay = HermeticRelay::init().await;
    let data = TempDirGuard::new("ssrf");
    let admin_dir = TempDirGuard::new("ssrf-admin");

    // Bait UDP socket (direct loopback IP target) and bait TCP listener (disallowed relay URL).
    let bait_udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind bait udp");
    bait_udp.set_nonblocking(true).unwrap();
    let bait_udp_addr = bait_udp.local_addr().unwrap();

    let bait_tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind bait tcp");
    bait_tcp.set_nonblocking(true).unwrap();
    let bait_tcp_addr = bait_tcp.local_addr().unwrap();
    let disallowed_relay: Url = format!("http://{bait_tcp_addr}").parse().unwrap();

    let stop_baits = Arc::new(AtomicBool::new(false));
    let udp_hits = Arc::new(AtomicUsize::new(0));
    let tcp_hits = Arc::new(AtomicUsize::new(0));

    let stop_u = Arc::clone(&stop_baits);
    let hits_u = Arc::clone(&udp_hits);
    let udp_thread = std::thread::spawn(move || {
        let mut buf = [0u8; 2048];
        while !stop_u.load(Ordering::Relaxed) {
            match bait_udp.recv_from(&mut buf) {
                Ok((n, _)) if n > 0 => {
                    hits_u.fetch_add(1, Ordering::SeqCst);
                }
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    });

    let stop_t = Arc::clone(&stop_baits);
    let hits_t = Arc::clone(&tcp_hits);
    let tcp_thread = std::thread::spawn(move || {
        while !stop_t.load(Ordering::Relaxed) {
            match bait_tcp.accept() {
                Ok(_) => {
                    hits_t.fetch_add(1, Ordering::SeqCst);
                }
                _ => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    });

    let server = ServerProcess::spawn(
        data.path(),
        &relay,
        ServerSpawnOpts {
            wake_grace_secs: 1,
            wake_no_peer_secs: 2,
            wake_cap_secs: 25,
            cooldown_member_secs: 0,
            cooldown_restricted_secs: 0,
            ..Default::default()
        },
    )
    .await;
    let client = reqwest::Client::new();
    let (_, info) = fetch_info(&client, server.base_url()).await;

    let admin = DeviceKey::from_seed(&[0x31; 32]);

    // Part A: peer_addr containing ONLY direct loopback/private IPs + disallowed relay URL.
    // All addresses are stripped; neither bait socket is touched and wake ends with no_peer.
    let board_a = BoardSecret::CreatorBound {
        nonce: [0x32; 32],
        creator: admin.id(),
    };
    let genesis_a = admin.bound_genesis(&board_a.topic(), None);
    let poisoned_only_addr = EndpointAddr::from_parts(
        SecretKey::from_bytes(&rand::random()).public(),
        vec![
            TransportAddr::Ip(bait_udp_addr),
            TransportAddr::Ip(SocketAddr::from(([10, 255, 255, 1], 9999))),
            TransportAddr::Relay(RelayUrl::from(disallowed_relay.clone())),
        ],
    );
    enroll_claimed_board(
        &client,
        server.base_url(),
        &board_a,
        &poisoned_only_addr,
        &[genesis_a],
    )
    .await;

    let wake_a = build_device_wake_body(
        &board_a.topic(),
        &info.endpoint_id,
        &admin,
        &poisoned_only_addr,
        WakeReason::Catchup,
        now_secs(),
        rand::random(),
    );
    let resp_a = tokio::time::timeout(
        BUDGET,
        client
            .post(format!("{}/wake", server.base_url()))
            .json(&wake_a)
            .send(),
    )
    .await
    .expect("ssrf part A timeout")
    .unwrap();
    assert_eq!(resp_a.status(), StatusCode::OK);
    let lines_a = parse_ndjson(&resp_a.text().await.unwrap());
    assert_eq!(lines_a.last().unwrap()["status"], "no_peer");
    assert_eq!(udp_hits.load(Ordering::SeqCst), 0, "direct loopback UDP must never be dialed");
    assert_eq!(
        tcp_hits.load(Ordering::SeqCst),
        0,
        "disallowed relay URL must never be dialed"
    );

    // Part B: live Admin peer sends poisoned peer_addr with loopback IP, RFC1918 IP,
    // disallowed relay URL, AND the allowlisted hermetic relay. Server strips the bad
    // addresses and syncs strictly over the allowlisted hermetic relay.
    let board_b = BoardSecret::CreatorBound {
        nonce: [0x33; 32],
        creator: admin.id(),
    };
    let genesis_b = admin.bound_genesis(&board_b.topic(), None);
    let grant_server_b = admin.grant(info.device_id, Role::Member, [3; 16]);
    std::fs::write(admin_dir.path().join("ssrf.md"), "via allowlisted relay\n").unwrap();
    let admin_peer = LivePeer::start(
        admin_dir.path(),
        board_b,
        &relay.relay_url,
        DeviceKey::from_seed(&[0x31; 32]),
        true,
        &[genesis_b.clone(), grant_server_b.clone()],
        None,
    )
    .await;

    let poisoned_plus_allowed = EndpointAddr::from_parts(
        admin_peer.addr.id,
        vec![
            TransportAddr::Ip(bait_udp_addr),
            TransportAddr::Ip(SocketAddr::from(([192, 168, 1, 99], 4433))),
            TransportAddr::Relay(RelayUrl::from(disallowed_relay)),
            TransportAddr::Relay(RelayUrl::from(relay.relay_url.clone())),
        ],
    );
    enroll_claimed_board(
        &client,
        server.base_url(),
        &board_b,
        &poisoned_plus_allowed,
        &[genesis_b, grant_server_b],
    )
    .await;

    let wake_b = build_device_wake_body(
        &board_b.topic(),
        &info.endpoint_id,
        &admin,
        &poisoned_plus_allowed,
        WakeReason::Edit,
        now_secs(),
        rand::random(),
    );
    let resp_b = tokio::time::timeout(
        BUDGET,
        client
            .post(format!("{}/wake", server.base_url()))
            .json(&wake_b)
            .send(),
    )
    .await
    .expect("ssrf part B timeout")
    .unwrap();
    assert_eq!(resp_b.status(), StatusCode::OK);
    let lines_b = parse_ndjson(&resp_b.text().await.unwrap());
    assert_eq!(
        lines_b.last().unwrap()["status"],
        "settled",
        "must connect over allowlisted relay; lines={lines_b:?}\nlogs:\n{}",
        server.stderr_logs()
    );
    assert_eq!(lines_b.last().unwrap()["saved"], true);

    let store = open_test_store(data.path());
    let (identity, _) = load_or_create_identity(store.storage(), store.crypto())
        .await
        .unwrap();
    let (meta_b, _) = store.load_meta(&board_b).await.expect("load meta_b");
    let (bundle, _) = store
        .load_bundle(&board_b, &meta_b, &identity.enc_key())
        .await
        .expect("load bundle_b");
    assert_eq!(
        extract_text_file(&bundle, "ssrf.md").as_deref(),
        Some(b"via allowlisted relay\n".as_slice())
    );

    assert_eq!(
        udp_hits.load(Ordering::SeqCst),
        0,
        "direct loopback UDP must still have 0 hits after sync"
    );
    assert_eq!(
        tcp_hits.load(Ordering::SeqCst),
        0,
        "disallowed relay TCP must still have 0 hits after sync"
    );

    stop_baits.store(true, Ordering::Relaxed);
    let _ = udp_thread.join();
    let _ = tcp_thread.join();
    admin_peer.stop();
    let st = server.stop_gracefully().await;
    assert!(st.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offline_join_request_cap_and_inbox_overflow() {
    let relay = HermeticRelay::init().await;
    let data = TempDirGuard::new("inbox-overflow");
    let admin_dir = TempDirGuard::new("inbox-admin");
    let client = reqwest::Client::new();

    // Phase 1: enroll claimed Restricted board and complete initial Admin seed wake.
    let server1 = ServerProcess::spawn(
        data.path(),
        &relay,
        ServerSpawnOpts {
            wake_grace_secs: 1,
            wake_no_peer_secs: 10,
            wake_cap_secs: 25,
            cooldown_member_secs: 0,
            cooldown_restricted_secs: 0,
            ..Default::default()
        },
    )
    .await;
    let (_, info) = fetch_info(&client, server1.base_url()).await;

    let admin = DeviceKey::from_seed(&[0x41; 32]);
    let board = BoardSecret::CreatorBound {
        nonce: [0x42; 32],
        creator: admin.id(),
    };
    let genesis = admin.bound_genesis(&board.topic(), None);
    let grant_server = admin.grant(info.device_id, Role::Member, [4; 16]);
    std::fs::write(admin_dir.path().join("board.md"), "restricted board\n").unwrap();

    let admin_peer1 = LivePeer::start(
        admin_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&[0x41; 32]),
        true,
        &[genesis.clone(), grant_server.clone()],
        None,
    )
    .await;

    enroll_claimed_board(
        &client,
        server1.base_url(),
        &board,
        &admin_peer1.addr,
        &[genesis.clone(), grant_server.clone()],
    )
    .await;

    let seed_wake = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &admin,
        &admin_peer1.addr,
        WakeReason::Edit,
        now_secs(),
        rand::random(),
    );
    let resp = tokio::time::timeout(
        BUDGET,
        client
            .post(format!("{}/wake", server1.base_url()))
            .json(&seed_wake)
            .send(),
    )
    .await
    .expect("seed wake timeout")
    .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let lines = parse_ndjson(&resp.text().await.unwrap());
    assert_eq!(lines.last().unwrap()["status"], "settled");

    // Stop Admin and Server #1 cleanly before pre-seeding 63 queued offline join requests.
    admin_peer1.stop();
    assert!(server1.stop_gracefully().await.success());

    // Pre-populate 63 valid pending JoinRequests in the persisted bundle so live wakes
    // drive request #64 (filling REQUEST_INBOX_CAP=64) and request #65 (triggering overflow).
    let store = open_test_store(data.path());
    let (identity, _) = load_or_create_identity(store.storage(), store.crypto())
        .await
        .unwrap();
    let (meta, meta_etag) = store.load_meta(&board).await.unwrap();
    let (mut bundle, bundle_etag) = store
        .load_bundle(&board, &meta, &identity.enc_key())
        .await
        .unwrap();
    assert!(bundle.pending_requests.is_empty());
    assert!(!bundle.inbox_overflow);
    let base_ts = now_ms();
    for i in 0..(REQUEST_INBOX_CAP - 1) {
        let mut seed = [0u8; 32];
        seed[0] = 0x80;
        seed[1] = i as u8;
        seed[2] = (i >> 8) as u8;
        let dk = DeviceKey::from_seed(&seed);
        let req = JoinRequest::create(&dk, format!("queued-{i:02}"));
        bundle.pending_requests.push((req, base_ts + i as u64));
    }
    store
        .commit_state(
            &board,
            &identity.device_key(),
            meta,
            Some(meta_etag),
            Some((bundle, Some(bundle_etag))),
            true,
            now_ms(),
        )
        .await
        .expect("commit 63 pre-queued requests");

    // Phase 2: restart server, connect unapproved peer #64 (fills cap=64, no overflow yet)
    // and unapproved peer #65 (triggers inbox_overflow=true and persists it).
    let server2 = ServerProcess::spawn(
        data.path(),
        &relay,
        ServerSpawnOpts {
            wake_grace_secs: 1,
            wake_no_peer_secs: 10,
            wake_cap_secs: 25,
            cooldown_member_secs: 0,
            cooldown_restricted_secs: 0,
            ..Default::default()
        },
    )
    .await;

    let j64_dir = TempDirGuard::new("inbox-j64");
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
    let wake64 = build_link_wake_body(
        &board,
        &info.endpoint_id,
        &j64.addr,
        WakeReason::Invite,
        now_secs(),
        rand::random(),
    );
    let r64 = tokio::time::timeout(
        BUDGET,
        client
            .post(format!("{}/wake", server2.base_url()))
            .json(&wake64)
            .send(),
    )
    .await
    .expect("wake64 timeout")
    .unwrap();
    assert_eq!(r64.status(), StatusCode::OK);
    let lines64 = parse_ndjson(&r64.text().await.unwrap());
    assert_eq!(lines64.last().unwrap()["status"], "settled");
    assert_eq!(lines64.last().unwrap()["saved"], true);
    j64.stop();

    let (meta_64, _) = store.load_meta(&board).await.unwrap();
    let (bundle_after_64, _) = store
        .load_bundle(&board, &meta_64, &identity.enc_key())
        .await
        .unwrap();
    assert_eq!(
        bundle_after_64.pending_requests.len(),
        REQUEST_INBOX_CAP,
        "64th request must fill the inbox to REQUEST_INBOX_CAP"
    );
    assert!(
        !bundle_after_64.inbox_overflow,
        "64 requests must not set inbox_overflow yet"
    );

    let j65_dir = TempDirGuard::new("inbox-j65");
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
    let wake65 = build_link_wake_body(
        &board,
        &info.endpoint_id,
        &j65.addr,
        WakeReason::Invite,
        now_secs(),
        rand::random(),
    );
    let r65 = tokio::time::timeout(
        BUDGET,
        client
            .post(format!("{}/wake", server2.base_url()))
            .json(&wake65)
            .send(),
    )
    .await
    .expect("wake65 timeout")
    .unwrap();
    assert_eq!(r65.status(), StatusCode::OK);
    let lines65 = parse_ndjson(&r65.text().await.unwrap());
    assert_eq!(lines65.last().unwrap()["status"], "settled");
    assert_eq!(lines65.last().unwrap()["saved"], true);
    j65.stop();

    let (meta_65, _) = store.load_meta(&board).await.unwrap();
    let (bundle_after_65, _) = store
        .load_bundle(&board, &meta_65, &identity.enc_key())
        .await
        .unwrap();
    assert_eq!(bundle_after_65.pending_requests.len(), REQUEST_INBOX_CAP);
    assert!(
        bundle_after_65.inbox_overflow,
        "65th request must persist inbox_overflow = true"
    );

    // Phase 3: Admin reconnects and wakes server. Server replays all 64 pending requests
    // and broadcasts a signed MeshMsg::InboxOverflow that Admin verifies and surfaces.
    let admin_peer2 = LivePeer::start(
        admin_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&[0x41; 32]),
        true,
        &[genesis, grant_server],
        None,
    )
    .await;
    let admin_wake = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &admin,
        &admin_peer2.addr,
        WakeReason::Catchup,
        now_secs(),
        rand::random(),
    );
    let r_admin = tokio::time::timeout(
        BUDGET,
        client
            .post(format!("{}/wake", server2.base_url()))
            .json(&admin_wake)
            .send(),
    )
    .await
    .expect("admin reconnect wake timeout")
    .unwrap();
    assert_eq!(r_admin.status(), StatusCode::OK);
    let lines_admin = parse_ndjson(&r_admin.text().await.unwrap());
    assert_eq!(
        lines_admin.last().unwrap()["status"],
        "settled",
        "admin reconnect wake did not settle; lines={lines_admin:?}\nserver logs:\n{}",
        server2.stderr_logs()
    );

    // Admin's `.riftpipe-auth.json` must record verified inboxOverflow=true and 64 requests.
    let auth_state = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(v) = admin_peer2.read_auth_json() {
                let overflow = v["inboxOverflow"].as_bool().unwrap_or(false);
                let req_count = v["requests"].as_array().map(|a| a.len()).unwrap_or(0);
                if overflow && req_count == REQUEST_INBOX_CAP {
                    return v;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "Admin did not observe verified InboxOverflow + 64 replayed requests; last auth={:?}\nserver logs:\n{}",
            admin_peer2.read_auth_json(),
            server2.stderr_logs()
        )
    });
    assert_eq!(auth_state["inboxOverflow"], true);
    assert_eq!(
        auth_state["requests"].as_array().unwrap().len(),
        REQUEST_INBOX_CAP
    );

    admin_peer2.stop();
    assert!(server2.stop_gracefully().await.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn always_on_mode_syncs_and_flushes() {
    let relay = HermeticRelay::init().await;
    let data = TempDirGuard::new("always-on");
    let admin_dir = TempDirGuard::new("always-on-admin");
    let client = reqwest::Client::new();

    // Boot `riftpipe server --always-on`.
    let server = ServerProcess::spawn(
        data.path(),
        &relay,
        ServerSpawnOpts {
            always_on: true,
            wake_grace_secs: 1,
            wake_no_peer_secs: 8,
            wake_cap_secs: 15,
            cooldown_member_secs: 0,
            cooldown_restricted_secs: 0,
            ..Default::default()
        },
    )
    .await;
    let (_, info) = fetch_info(&client, server.base_url()).await;

    let admin = DeviceKey::from_seed(&[0x61; 32]);
    let board = BoardSecret::CreatorBound {
        nonce: [0x62; 32],
        creator: admin.id(),
    };
    let genesis = admin.bound_genesis(&board.topic(), None);
    let grant_server = admin.grant(info.device_id, Role::Member, [6; 16]);
    std::fs::write(admin_dir.path().join("initial.md"), "initial always-on\n").unwrap();

    let admin_peer = LivePeer::start(
        admin_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&[0x61; 32]),
        true,
        &[genesis.clone(), grant_server.clone()],
        None,
    )
    .await;

    // Enroll board (passing Admin's live address in the ticket); NEVER call POST /wake.
    enroll_claimed_board(
        &client,
        server.base_url(),
        &board,
        &admin_peer.addr,
        &[genesis, grant_server],
    )
    .await;

    let store = open_test_store(data.path());
    let (identity, _) = load_or_create_identity(store.storage(), store.crypto())
        .await
        .unwrap();

    // Wait for `--always-on` to connect, sync `initial.md`, and flush bundle + head.
    let first_bundle = tokio::time::timeout(BUDGET, async {
        loop {
            if let Ok((m, _)) = store.load_meta(&board).await {
                if let Ok((b, _)) = store.load_bundle(&board, &m, &identity.enc_key()).await {
                    if extract_text_file(&b, "initial.md").as_deref()
                        == Some(b"initial always-on\n".as_slice())
                    {
                        return b;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "--always-on did not flush initial.md without /wake\nserver logs:\n{}",
            server.stderr_logs()
        )
    });
    let gen_before = first_bundle.bundle_gen;
    assert!(gen_before >= 1);

    // Push a live edit on Admin WITHOUT calling POST /wake; `--always-on` must sync and flush it.
    admin_peer.write_and_notify("live.md", b"edited live without wake\n");

    let second_bundle = tokio::time::timeout(BUDGET, async {
        loop {
            if let Ok((m, _)) = store.load_meta(&board).await {
                if let Ok((b, _)) = store.load_bundle(&board, &m, &identity.enc_key()).await {
                    if b.bundle_gen > gen_before
                        && extract_text_file(&b, "live.md").as_deref()
                            == Some(b"edited live without wake\n".as_slice())
                    {
                        return b;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "--always-on did not flush live.md edit without /wake\nserver logs:\n{}",
            server.stderr_logs()
        )
    });
    assert_eq!(
        extract_text_file(&second_bundle, "initial.md").as_deref(),
        Some(b"initial always-on\n".as_slice())
    );
    assert_eq!(
        extract_text_file(&second_bundle, "live.md").as_deref(),
        Some(b"edited live without wake\n".as_slice())
    );

    // Verify encrypted head object exists and decrypts cleanly under Admin's EpochBook.
    let head_obj = store
        .storage()
        .get(&head_key(&board), 1024)
        .await
        .expect("head object written by --always-on");
    assert_eq!(head_obj.bytes.len(), HEAD_BLOB_LEN);
    let outer = open_head_outer(&board, &head_obj.bytes).expect("open_head_outer");
    assert_ne!(
        outer.epoch_id, [0u8; 8],
        "Restricted head must be epoch-keyed"
    );
    let mut book = EpochBook::new(&admin);
    let mut trust = TrustLog::new();
    trust.set_board(BoardBinding::from_secret(&board));
    trust.set_allow_dev_urls(true);
    for entry in &second_bundle.trust {
        trust.apply(entry.clone());
    }
    for ann in &second_bundle.epochs {
        let _ = book.ingest(ann.clone(), &trust);
    }
    let payload = open_head_state(&board, AccessMode::Restricted, &outer, &book)
        .expect("open_head_state with admin EpochBook");
    assert!(payload.updated_ms > 0);

    // Verify persisted meta reflects auth_caught_up + bundle generation.
    let (meta, _): (BoardMetaV1, String) = store.load_meta(&board).await.unwrap();
    assert!(meta.auth_caught_up);
    assert_eq!(meta.min_bundle_gen, second_bundle.bundle_gen);

    admin_peer.stop();
    let status = server.stop_gracefully().await;
    assert!(status.success(), "--always-on server must exit cleanly on SIGTERM");
}


/// Counting HTTP proxy + static head-object server for client-driven wake tests.
///
/// Serves `GET /heads/<id>` directly from `<data_dir>/heads/<id>` (counting `head_gets`),
/// and forwards `/info`, `/wake`, and `/admin/boards*` to `upstream_base_url` while counting
/// `POST /wake` calls in `wake_posts`.
struct CountingServerProxy {
    base_url: String,
    wake_posts: Arc<AtomicUsize>,
    head_gets: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl CountingServerProxy {
    fn start(data_dir: PathBuf, upstream_base: String) -> Self {
        let server = tiny_http::Server::http("127.0.0.1:0").expect("bind proxy tiny_http");
        let addr = server.server_addr().to_ip().expect("proxy socket addr");
        let base_url = format!("http://{addr}");
        let wake_posts = Arc::new(AtomicUsize::new(0));
        let head_gets = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let rt_handle = tokio::runtime::Handle::current();

        let wp = wake_posts.clone();
        let hg = head_gets.clone();
        let st = stop.clone();
        let thread = std::thread::spawn(move || {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs(35))
                .build()
                .expect("proxy reqwest client");
            while !st.load(Ordering::Relaxed) {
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

                // Forward to upstream server on a background thread so concurrent requests don't block.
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
                    let resp =
                        tiny_http::Response::from_data(res.1).with_status_code(res.0);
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

impl LivePeer {
    #[allow(clippy::too_many_arguments)]
    async fn start_with_wake_opts(
        dir: &Path,
        board: BoardSecret,
        relay_url: &Url,
        device_key: DeviceKey,
        restricted: bool,
        initial_trust: &[TrustEntry],
        server_hint: Option<ticket::ServerHint>,
        fresh_invite: bool,
    ) -> Self {
        let binding = BoardBinding::from_secret(&board);
        let mut peer = TreePeer::new();
        peer.set_board(binding);
        peer.set_allow_dev_urls(true);
        peer.set_identity(device_key, restricted);
        let _ = peer.restore_auth(dir);
        for entry in initial_trust {
            let _ = peer.add_trust(entry.clone());
        }
        if !initial_trust.is_empty() {
            peer.save_auth(dir);
        }

        let conn = MeshConn::join_with(JoinOpts {
            board,
            bootstrap: None,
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
        let mut opts = riftpipe::sync::mesh::RunOpts::default().with_watch(rx);
        if let Some(hint) = server_hint {
            opts = opts.with_server_hint(hint);
        }
        if fresh_invite {
            opts = opts.with_fresh_invite(true);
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
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_head_match_skips_wake() {
    // Configure short wake timers for deterministic testing (nextest isolates each test process).
    unsafe {
        std::env::set_var("ALLOW_DEV_URLS", "1");
        std::env::set_var("RIFTPIPE_WAKE_EDIT_SECS", "2");
        std::env::set_var("RIFTPIPE_WAKE_MISSING_SECS", "2");
    }

    let relay = HermeticRelay::init().await;
    let data = TempDirGuard::new("head-match-data");
    let admin_dir = TempDirGuard::new("head-match-admin");

    // Start proxy first with placeholder upstream? No, we need proxy's heads_url for server HEAD_BASE_URL.
    // Start a dedicated static heads server + proxy: actually ServerProcess reads HEAD_BASE_URL at startup,
    // so bind the server first, then start the proxy pointing to it, and put the proxy's heads_url in ServerSpec!
    let server = ServerProcess::spawn(
        data.path(),
        &relay,
        ServerSpawnOpts {
            wake_grace_secs: 1,
            ..Default::default()
        },
    )
    .await;
    let proxy = CountingServerProxy::start(data.path().to_path_buf(), server.base_url().to_string());
    let client = reqwest::Client::new();
    let (_, info) = fetch_info(&client, proxy.base_url()).await;

    let admin = DeviceKey::from_seed(&[0x61; 32]);
    let board = BoardSecret::CreatorBound {
        nonce: [0x62; 32],
        creator: admin.id(),
    };
    let spec = riftpipe_core::security::identity::ServerSpec {
        wake_url: proxy.wake_url(),
        head_base_url: Some(proxy.heads_url()),
        endpoint_id: info.endpoint_id,
        device_id: info.device_id,
    };
    let trust_entries = vec![
        admin.bound_genesis(&board.topic(), None),
        admin.grant(info.device_id, Role::Member, [1; 16]),
        admin.set_server(&board.topic(), Some(spec.clone()), 1, [2; 16]),
    ];

    std::fs::write(admin_dir.path().join("notes.md"), b"synced state\n").unwrap();

    // Seed the server with Admin's initial state via a first live peer + explicit wake.
    let admin_peer = LivePeer::start(
        admin_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&admin.seed()),
        true,
        &trust_entries,
        None,
    )
    .await;
    enroll_claimed_board(&client, proxy.base_url(), &board, &admin_peer.addr, &trust_entries).await;

    let wake_body = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &admin,
        &admin_peer.addr,
        WakeReason::Edit,
        now_secs(),
        [0x11; 16],
    );
    let resp = client
        .post(proxy.wake_url())
        .json(&wake_body)
        .send()
        .await
        .expect("seed wake");
    assert_eq!(resp.status(), StatusCode::OK);
    let lines = parse_ndjson(&resp.text().await.unwrap());
    assert!(
        lines.iter().any(|l| l["status"] == "settled"),
        "seed wake must settle: {lines:?}"
    );
    admin_peer.stop();

    // Reset counters and start a fresh client peer with the exact same synced state.
    // Its missing-peer timer (2s) should fire, GET the head object, observe UpToDate,
    // and skip POST /wake completely (wake_posts stays 0).
    proxy.reset_counters();
    let reader_peer = LivePeer::start_with_wake_opts(
        admin_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&admin.seed()),
        true,
        &trust_entries,
        None,
        false,
    )
    .await;

    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            if proxy.head_gets() >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("client must perform head check when missing-peer timer fires");

    // Wait a bit more to confirm no POST /wake is sent after the head match.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(
        proxy.wake_posts(),
        0,
        "matching head object must skip POST /wake (head_gets={})",
        proxy.head_gets()
    );

    reader_peer.stop();
    let _ = server.stop_gracefully().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn client_edit_debounce_and_invite_immediate_wake() {
    unsafe {
        std::env::set_var("ALLOW_DEV_URLS", "1");
        std::env::set_var("RIFTPIPE_WAKE_EDIT_SECS", "2");
        std::env::set_var("RIFTPIPE_WAKE_MISSING_SECS", "15");
    }

    let relay = HermeticRelay::init().await;
    let data = TempDirGuard::new("debounce-invite-data");
    let admin_dir = TempDirGuard::new("debounce-invite-admin");
    let joiner_dir = TempDirGuard::new("debounce-invite-joiner");

    let server = ServerProcess::spawn(
        data.path(),
        &relay,
        ServerSpawnOpts {
            wake_grace_secs: 1,
            ..Default::default()
        },
    )
    .await;
    let proxy = CountingServerProxy::start(data.path().to_path_buf(), server.base_url().to_string());
    let client = reqwest::Client::new();
    let (_, info) = fetch_info(&client, proxy.base_url()).await;

    let admin = DeviceKey::from_seed(&[0x71; 32]);
    let board = BoardSecret::Legacy([0x72; 32]);
    let spec = riftpipe_core::security::identity::ServerSpec {
        wake_url: proxy.wake_url(),
        head_base_url: Some(proxy.heads_url()),
        endpoint_id: info.endpoint_id,
        device_id: info.device_id,
    };
    let hint = ticket::ServerHint {
        wake_url: spec.wake_url.clone(),
        head_base_url: spec.head_base_url.clone(),
        endpoint_id: spec.endpoint_id,
    };

    // Enroll unclaimed Open board on server with seed_device_id and perform initial seed wake
    // so the board transitions past the pre-seed gate (`auth_caught_up = true`).
    let admin_peer = LivePeer::start_with_wake_opts(
        admin_dir.path(),
        board,
        &relay.relay_url,
        DeviceKey::from_seed(&admin.seed()),
        false,
        &[],
        Some(hint.clone()),
        false,
    )
    .await;
    let enroll_body = json!({
        "ticket": make_ticket(&board, &admin_peer.addr),
        "claimed": false,
        "seed_device_id": HEXLOWER.encode(&admin.id()),
    });
    let eresp = client
        .post(format!("{}/admin/boards", proxy.base_url()))
        .header("authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
        .json(&enroll_body)
        .send()
        .await
        .expect("enroll open board");
    assert_eq!(eresp.status(), StatusCode::OK);
    let seed_wake = build_device_wake_body(
        &board.topic(),
        &info.endpoint_id,
        &admin,
        &admin_peer.addr,
        WakeReason::Edit,
        now_secs(),
        [0x21; 16],
    );
    let sresp = client
        .post(proxy.wake_url())
        .json(&seed_wake)
        .send()
        .await
        .expect("seed open board");
    assert_eq!(sresp.status(), StatusCode::OK);
    let seed_lines = parse_ndjson(&sresp.text().await.unwrap());
    assert!(
        seed_lines.iter().any(|l| l["status"] == "settled"),
        "open board seed wake must settle: {seed_lines:?}"
    );

    // 1. Offline local edit on Admin triggers wake after the 2s edit debounce.
    proxy.reset_counters();
    admin_peer.write_and_notify("draft.md", b"debounced edit payload\n");

    let store = open_test_store(data.path());
    let (identity, _) = load_or_create_identity(store.storage(), store.crypto())
        .await
        .expect("server identity");
    tokio::time::timeout(BUDGET, async {
        loop {
            if let Ok((m, _)) = store.load_meta(&board).await {
                if let Ok((b, _)) = store.load_bundle(&board, &m, &identity.enc_key()).await {
                    if extract_text_file(&b, "draft.md").as_deref()
                        == Some(b"debounced edit payload\n".as_slice())
                    {
                        return;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "edit debounce wake did not persist draft.md (head_gets={}, wake_posts={})\nserver logs:\n{}",
            proxy.head_gets(),
            proxy.wake_posts(),
            server.stderr_logs()
        )
    });
    assert!(proxy.head_gets() >= 1, "head check must run before edit wake");
    assert!(proxy.wake_posts() >= 1, "edit debounce must trigger POST /wake");

    // Stop Admin so Joiner can ONLY get `draft.md` by waking the server.
    admin_peer.stop();
    tokio::time::sleep(Duration::from_millis(500)).await;

    // 2. Fresh t2. invite carrying ServerHint wakes immediately (0s, well before 15s missing-peer timer).
    proxy.reset_counters();
    let invite_started = Instant::now();
    let joiner_key = DeviceKey::from_seed(&[0x73; 32]);
    let joiner = LivePeer::start_with_wake_opts(
        joiner_dir.path(),
        board,
        &relay.relay_url,
        joiner_key,
        false,
        &[],
        Some(hint),
        true,
    )
    .await;

    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            if let Ok(bytes) = std::fs::read(joiner_dir.path().join("draft.md")) {
                if bytes == b"debounced edit payload\n" {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "fresh invite did not wake server and sync draft.md (elapsed={:?}, head_gets={}, wake_posts={})\nserver logs:\n{}",
            invite_started.elapsed(),
            proxy.head_gets(),
            proxy.wake_posts(),
            server.stderr_logs()
        )
    });
    assert!(
        invite_started.elapsed() < Duration::from_secs(12),
        "fresh invite wake should beat 15s missing-peer delay"
    );
    assert!(proxy.head_gets() >= 1, "invite wake must still check head first");
    assert!(proxy.wake_posts() >= 1, "invite mismatch must trigger POST /wake");

    joiner.stop();
    let _ = server.stop_gracefully().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cli_server_add_status_remove() {
    let relay = HermeticRelay::init().await;
    let data = TempDirGuard::new("cli-srv-data");
    let board_dir = TempDirGuard::new("cli-srv-board");

    // Bind proxy first? We need ServerProcess's base_url for proxy, and proxy's heads_url for ServerProcess.
    // Run a tiny static head server on its own port? Even simpler: bind a TcpListener? No, CountingServerProxy
    // only needs `data_dir` for `/heads/` and `upstream` for `/wake`, `/info`, `/admin/*`.
    // Start a tiny static head-file server first, OR start ServerProcess with HEAD_BASE_URL set to a
    // second tiny_http server — actually, we can just start ServerProcess with a proxy whose upstream
    // is filled in via OnceLock! Even simpler: just start a tiny static `/heads/` server + counting proxy
    // OR let `HEAD_BASE_URL` point directly to `heads_server` and `--url` point to `proxy/wake`.
    let server = ServerProcess::spawn(
        data.path(),
        &relay,
        ServerSpawnOpts {
            wake_grace_secs: 1,
            ..Default::default()
        },
    )
    .await;
    // Start a separate tiny server? No, CountingServerProxy already serves `/heads/` AND forwards `/info`!
    // Wait: `/info` from ServerProcess returns `head_base_url: null` if `HEAD_BASE_URL` wasn't set.
    // Let's start a tiny static `/heads/` server first, then spawn ServerProcess with `HEAD_BASE_URL`!
    drop(server);

    let heads_server = tiny_http::Server::http("127.0.0.1:0").expect("bind heads tiny_http");
    let heads_addr = heads_server.server_addr().to_ip().expect("heads addr");
    let heads_base_url = format!("http://{heads_addr}/heads");
    let heads_stop = Arc::new(AtomicBool::new(false));
    let heads_gets = Arc::new(AtomicUsize::new(0));
    let hs_stop = heads_stop.clone();
    let hs_gets = heads_gets.clone();
    let hs_data = data.path().to_path_buf();
    let heads_thread = std::thread::spawn(move || {
        while !hs_stop.load(Ordering::Relaxed) {
            let req = match heads_server.recv_timeout(Duration::from_millis(50)) {
                Ok(Some(r)) => r,
                Ok(None) => continue,
                Err(_) => break,
            };
            hs_gets.fetch_add(1, Ordering::SeqCst);
            let id = req.url().trim_start_matches("/heads/");
            match std::fs::read(hs_data.join("heads").join(id)) {
                Ok(bytes) => {
                    let _ = req.respond(tiny_http::Response::from_data(bytes).with_status_code(200));
                }
                Err(_) => {
                    let _ = req.respond(
                        tiny_http::Response::from_string("not found").with_status_code(404),
                    );
                }
            }
        }
    });

    let server = ServerProcess::spawn(
        data.path(),
        &relay,
        ServerSpawnOpts {
            wake_grace_secs: 1,
            head_base_url: Some(heads_base_url.clone()),
            ..Default::default()
        },
    )
    .await;
    let proxy = CountingServerProxy::start(data.path().to_path_buf(), server.base_url().to_string());

    // Initialize a claimed board directory with host identity + persisted .device admin + a file.
    let admin = riftpipe::sync::mesh::load_or_create_device(board_dir.path())
        .expect("load_or_create_device");
    let board = BoardSecret::CreatorBound {
        nonce: [0x82; 32],
        creator: admin.id(),
    };
    let host_sk = SecretKey::generate();
    riftpipe::sync::mesh::write_host(
        board_dir.path(),
        &riftpipe::sync::mesh::HostFile {
            version: 2,
            sk: host_sk.to_bytes(),
            board,
            auth_mark: 0,
            delegated: None,
        },
    )
    .expect("write_host");
    let mut peer = TreePeer::new();
    peer.set_board(BoardBinding::from_secret(&board));
    peer.set_allow_dev_urls(true);
    peer.set_identity(DeviceKey::from_seed(&admin.seed()), true);
    assert!(!peer.claim_self(board_dir.path()).is_empty());
    peer.save_auth(board_dir.path());
    std::fs::write(board_dir.path().join("README.md"), b"cli server lifecycle\n").unwrap();

    let run_cli = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_riftpipe"));
        cmd.args(args)
            .env("ALLOW_DEV_URLS", "1")
            .env("RIFTPIPE_IROH_RELAY", relay.relay_url.as_str())
            .env("RIFTPIPE_PORTMAPPER", "off");
        if let Some(pkarr) = &relay.pkarr_url {
            cmd.env("RIFTPIPE_IROH_PKARR", pkarr);
        } else {
            cmd.env_remove("RIFTPIPE_IROH_PKARR");
        }
        cmd.output().expect("run riftpipe cli")
    };

    // 1. `riftpipe server add <dir> --url <proxy/wake> --token <ADMIN_TOKEN>`
    let add_out = run_cli(&[
        "server",
        "add",
        board_dir.path().to_str().unwrap(),
        "--url",
        &proxy.wake_url(),
        "--token",
        TEST_ADMIN_TOKEN,
    ]);
    assert!(
        add_out.status.success(),
        "riftpipe server add failed:\nstdout: {}\nstderr: {}\nserver logs:\n{}",
        String::from_utf8_lossy(&add_out.stdout),
        String::from_utf8_lossy(&add_out.stderr),
        server.stderr_logs()
    );
    assert!(
        proxy.wake_posts() >= 1,
        "server add must perform initial seed wake"
    );

    // 2. `riftpipe server status <dir>` reads updated_ms from head object WITHOUT waking.
    proxy.reset_counters();
    heads_gets.store(0, Ordering::SeqCst);
    let status_out = run_cli(&["server", "status", board_dir.path().to_str().unwrap()]);
    let status_stdout = String::from_utf8_lossy(&status_out.stdout);
    assert!(
        status_out.status.success(),
        "riftpipe server status failed:\nstdout: {status_stdout}\nstderr: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    assert_eq!(
        proxy.wake_posts(),
        0,
        "riftpipe server status must NEVER call POST /wake"
    );
    assert!(
        heads_gets.load(Ordering::SeqCst) >= 1,
        "riftpipe server status must GET the head object"
    );
    assert!(
        status_stdout.contains("up-to-date") || status_stdout.contains("up_to_date"),
        "expected up-to-date in server status output, got:\n{status_stdout}"
    );

    // 3. `riftpipe server remove <dir> --token <ADMIN_TOKEN>` revokes server, rotates epoch, deletes board.
    let remove_out = run_cli(&[
        "server",
        "remove",
        board_dir.path().to_str().unwrap(),
        "--token",
        TEST_ADMIN_TOKEN,
    ]);
    assert!(
        remove_out.status.success(),
        "riftpipe server remove failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&remove_out.stdout),
        String::from_utf8_lossy(&remove_out.stderr)
    );

    // Verify local trust log no longer has a configured server and server device was revoked.
    let mut verify_peer = TreePeer::new();
    verify_peer.set_board(BoardBinding::from_secret(&board));
    verify_peer.set_allow_dev_urls(true);
    verify_peer.set_identity(DeviceKey::from_seed(&admin.seed()), true);
    let _ = verify_peer.restore_auth(board_dir.path());
    assert!(
        verify_peer.trust_log().server().is_none(),
        "server must be cleared from TrustLog after remove"
    );

    // Verify server deleted the board's metadata and head object.
    let store = open_test_store(data.path());
    assert!(
        store.load_meta(&board).await.is_err(),
        "board metadata must be deleted on server after `riftpipe server remove`"
    );
    assert!(
        store.storage().get(&head_key(&board), 1024).await.is_err(),
        "board head object must be deleted on server after `riftpipe server remove`"
    );

    heads_stop.store(true, Ordering::Relaxed);
    let _ = heads_thread.join();
    let _ = server.stop_gracefully().await;
}
