//! Native SSRF-safe HTTP client for public head checks, streaming `POST /wake`,
//! and admin board enrollment (`GET /info`, `POST /admin/boards`, `DELETE /admin/boards/{topic}`).
//!
//! Pure protocol and policy logic (`ActiveServer`, `resolve_active_server`, `HeadCheck`,
//! `evaluate_head_blob`, `WakeBackoff`) lives in `riftpipe-core` so native and browser
//! (`web/src/wake.rs`) stay in lockstep.

use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use iroh::EndpointAddr;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{AUTHORIZATION, RETRY_AFTER};
use reqwest::{redirect, Client, StatusCode};
use riftpipe_core::security::crypto::BoardSecret;
use riftpipe_core::security::epoch::{AccessMode, EpochBook};
use riftpipe_core::security::identity::{is_denied_ip, validate_server_url, DeviceKey, TrustLog};
use riftpipe_core::sync::head::{evaluate_head_blob, head_object_url, HEAD_BLOB_LEN};
use riftpipe_core::sync::Syncer;

pub use riftpipe_core::network::wake::{
    build_wake_request, parse_retry_after_secs, resolve_active_server, server_admin_board_url,
    server_admin_boards_url, server_info_url, ActiveServer, EnrollBoardRequest,
    EnrollBoardResponse, ServerInfo, WakeBackoff, WakeOutcome, WakeReason, WakeStreamLine,
    DEFAULT_WAKE_COOLDOWN_MS, DEFAULT_WAKE_EDIT_SECS, DEFAULT_WAKE_MISSING_SECS,
    WAKE_BACKOFF_SCHEDULE_MS,
};
pub use riftpipe_core::sync::head::HeadCheck;

const HEAD_FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const ADMIN_REQ_TIMEOUT: Duration = Duration::from_secs(15);
const WAKE_CHUNK_TIMEOUT: Duration = Duration::from_secs(30);
const WAKE_LINE_MAX_BYTES: usize = 8 * 1024;

/// Errors returned by native wake and server-admin HTTP operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WakeError {
    InvalidUrl(String),
    Unauthorized,
    RateLimited { retry_after_secs: Option<u64> },
    ServerError { status: u16, retry_after_secs: Option<u64> },
    Http(String),
    Protocol(String),
}

impl fmt::Display for WakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(u) => write!(f, "disallowed or invalid server URL: {u}"),
            Self::Unauthorized => write!(f, "server rejected wake/admin authentication (401)"),
            Self::RateLimited { retry_after_secs } => match retry_after_secs {
                Some(s) => write!(f, "server rate-limited request (429, retry after {s}s)"),
                None => write!(f, "server rate-limited request (429)"),
            },
            Self::ServerError { status, .. } => write!(f, "server returned HTTP {status}"),
            Self::Http(e) => write!(f, "HTTP error: {e}"),
            Self::Protocol(e) => write!(f, "wake protocol error: {e}"),
        }
    }
}

impl std::error::Error for WakeError {}

/// Check `RIFTPIPE_ALLOW_DEV_SERVER_URLS` / `ALLOW_DEV_URLS` for dev/test loopback URLs.
pub fn allow_dev_urls_from_env() -> bool {
    for key in ["RIFTPIPE_ALLOW_DEV_SERVER_URLS", "ALLOW_DEV_URLS"] {
        if let Ok(v) = std::env::var(key) {
            if matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes") {
                return true;
            }
        }
    }
    false
}

/// DNS resolver wrapper that rejects any resolved IP in the SSRF deny-list unless `allow_dev`.
struct SafeDnsResolver {
    allow_dev: bool,
}

impl Resolve for SafeDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let allow_dev = self.allow_dev;
        let host = name.as_str().to_string();
        let fut: Pin<
            Box<
                dyn Future<
                        Output = Result<Addrs, Box<dyn std::error::Error + Send + Sync>>,
                    > + Send,
            >,
        > = Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .collect();
            validate_resolved_addrs(&addrs, allow_dev)?;
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        });
        fut
    }
}

/// Verify every resolved `SocketAddr` against the SSRF IP deny-list unless `allow_dev`.
pub(crate) fn validate_resolved_addrs(
    addrs: &[SocketAddr],
    allow_dev: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if addrs.is_empty() {
        return Err("DNS returned no addresses".into());
    }
    if !allow_dev {
        for addr in addrs {
            if is_denied_ip(addr.ip()) {
                return Err(format!("DNS resolved to denied IP address: {}", addr.ip()).into());
            }
        }
    }
    Ok(())
}

/// Build a hardened `reqwest::Client` for board-server HTTP requests:
/// - Disables all HTTP redirects (`redirect::Policy::none()`).
/// - Wraps DNS resolution to reject private, loopback, link-local, unspecified, ULA,
///   NAT64, and IPv4-mapped private IPs (DNS-rebinding defense) unless `allow_dev == true`.
pub fn build_safe_http_client(allow_dev: bool) -> Client {
    Client::builder()
        .redirect(redirect::Policy::none())
        .dns_resolver(Arc::new(SafeDnsResolver { allow_dev }))
        .connect_timeout(Duration::from_secs(10))
        .build()
        .expect("build safe reqwest client")
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn header_retry_after(resp: &reqwest::Response) -> Option<u64> {
    resp.headers()
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_retry_after_secs)
}

/// Fetch `{head_base_url}/{head_id_hex}` and run the `docs/server.md` §2 two-layer compare.
pub async fn check_head(
    client: &Client,
    server: &ActiveServer,
    board: &BoardSecret,
    mode: AccessMode,
    trust: &TrustLog,
    epochs: &EpochBook,
    syncer: &Syncer,
    is_pending: bool,
    allow_dev: bool,
) -> HeadCheck {
    let Some(base) = server.head_base_url.as_deref() else {
        return HeadCheck::Unavailable;
    };
    if !validate_server_url(base, allow_dev) {
        return HeadCheck::Unavailable;
    }
    let url = head_object_url(base, board);
    let resp = match client.get(&url).timeout(HEAD_FETCH_TIMEOUT).send().await {
        Ok(r) => r,
        Err(_) => return HeadCheck::Unavailable,
    };
    if resp.status() == StatusCode::NOT_FOUND {
        return HeadCheck::NeedsWake;
    }
    if !resp.status().is_success() {
        return HeadCheck::Unavailable;
    }
    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(_) => return HeadCheck::Unavailable,
    };
    if bytes.len() != HEAD_BLOB_LEN {
        eprintln!(
            "[wake] head object unexpected size {} (expected {HEAD_BLOB_LEN})",
            bytes.len()
        );
        return HeadCheck::Unavailable;
    }
    let res = evaluate_head_blob(
        &bytes,
        board,
        mode,
        trust,
        epochs,
        &syncer.head_state_input(),
        is_pending,
    );
    if res == HeadCheck::Unavailable {
        eprintln!("[wake] head object outer AEAD verification failed");
    }
    res
}
/// Fetch the public head object and compare it against a pre-captured [`HeadCheckSnapshot`].
pub async fn check_head_snapshot(
    client: &Client,
    server: &ActiveServer,
    snapshot: &riftpipe_core::sync::head::HeadCheckSnapshot,
    allow_dev: bool,
) -> HeadCheck {
    let Some(base) = server.head_base_url.as_deref() else {
        return HeadCheck::Unavailable;
    };
    if !validate_server_url(base, allow_dev) {
        return HeadCheck::Unavailable;
    }
    let url = head_object_url(base, &snapshot.board);
    let resp = match client.get(&url).timeout(HEAD_FETCH_TIMEOUT).send().await {
        Ok(r) => r,
        Err(_) => return HeadCheck::Unavailable,
    };
    if resp.status() == StatusCode::NOT_FOUND {
        return HeadCheck::NeedsWake;
    }
    if !resp.status().is_success() {
        return HeadCheck::Unavailable;
    }
    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(_) => return HeadCheck::Unavailable,
    };
    if bytes.len() != HEAD_BLOB_LEN {
        eprintln!(
            "[wake] head object unexpected size {} (expected {HEAD_BLOB_LEN})",
            bytes.len()
        );
        return HeadCheck::Unavailable;
    }
    let res = snapshot.evaluate(&bytes);
    if res == HeadCheck::Unavailable {
        eprintln!("[wake] head object outer AEAD verification failed");
    }
    res
}

/// Send `POST /wake` and stream NDJSON lines until `settled`, `timeout`, or `no_peer`.
///
/// Signs with `"device"` **only** when `server.trusted && device_key.is_some()`, else uses
/// a `"link"` MAC derived from `BoardSecret::wake_key()`.
pub async fn send_wake(
    client: &Client,
    server: &ActiveServer,
    board: &BoardSecret,
    device_key: Option<&DeviceKey>,
    peer_addr: &EndpointAddr,
    reason: WakeReason,
    allow_dev: bool,
) -> Result<WakeOutcome, WakeError> {
    if !validate_server_url(&server.wake_url, allow_dev) {
        return Err(WakeError::InvalidUrl(server.wake_url.clone()));
    }
    let peer_addr_bytes =
        postcard::to_allocvec(peer_addr).map_err(|e| WakeError::Protocol(e.to_string()))?;
    let ts = unix_now_secs();
    let nonce: [u8; 16] = rand::random();
    let payload = build_wake_request(
        server,
        board,
        device_key,
        &peer_addr_bytes,
        reason,
        ts,
        nonce,
    );

    let resp = client
        .post(&server.wake_url)
        .json(&payload)
        .send()
        .await
        .map_err(|e| WakeError::Http(e.to_string()))?;

    let status = resp.status();
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return Err(WakeError::Unauthorized);
    }
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Err(WakeError::RateLimited {
            retry_after_secs: header_retry_after(&resp),
        });
    }
    if !status.is_success() {
        return Err(WakeError::ServerError {
            status: status.as_u16(),
            retry_after_secs: header_retry_after(&resp),
        });
    }

    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk_res) = tokio::time::timeout(WAKE_CHUNK_TIMEOUT, stream.next())
        .await
        .map_err(|_| WakeError::Http("wake stream chunk timed out".into()))?
    {
        let chunk = chunk_res.map_err(|e| WakeError::Http(e.to_string()))?;
        buf.extend_from_slice(&chunk);
        while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = buf.drain(..=nl).collect();
            let line = std::str::from_utf8(&line_bytes)
                .map_err(|e| WakeError::Protocol(format!("non-UTF8 wake line: {e}")))?
                .trim();
            if line.is_empty() {
                continue;
            }
            let parsed: WakeStreamLine = serde_json::from_str(line)
                .map_err(|e| WakeError::Protocol(format!("malformed wake JSON line: {e}")))?;
            if let Some(outcome) = parsed.into_outcome() {
                return Ok(outcome);
            }
        }
        if buf.len() > WAKE_LINE_MAX_BYTES {
            return Err(WakeError::Protocol("wake NDJSON line exceeded limit".into()));
        }
    }

    if !buf.is_empty() {
        let line = std::str::from_utf8(&buf)
            .map_err(|e| WakeError::Protocol(format!("non-UTF8 wake trailing line: {e}")))?
            .trim();
        if !line.is_empty() {
            let parsed: WakeStreamLine = serde_json::from_str(line)
                .map_err(|e| WakeError::Protocol(format!("malformed wake JSON line: {e}")))?;
            if let Some(outcome) = parsed.into_outcome() {
                return Ok(outcome);
            }
        }
    }

    Err(WakeError::Protocol(
        "wake stream closed without terminal status".into(),
    ))
}

/// Fetch `GET /info` from the server derived from `wake_url`.
pub async fn fetch_server_info(
    client: &Client,
    wake_url: &str,
    allow_dev: bool,
) -> Result<ServerInfo, WakeError> {
    if !validate_server_url(wake_url, allow_dev) {
        return Err(WakeError::InvalidUrl(wake_url.to_string()));
    }
    let url = server_info_url(wake_url);
    let resp = client
        .get(&url)
        .timeout(ADMIN_REQ_TIMEOUT)
        .send()
        .await
        .map_err(|e| WakeError::Http(e.to_string()))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(WakeError::ServerError {
            status: status.as_u16(),
            retry_after_secs: header_retry_after(&resp),
        });
    }
    resp.json::<ServerInfo>()
        .await
        .map_err(|e| WakeError::Protocol(format!("invalid /info JSON: {e}")))
}

/// Enroll a board via `POST /admin/boards` with `Bearer <admin_token>`.
pub async fn enroll_board_admin(
    client: &Client,
    wake_url: &str,
    admin_token: &str,
    req: &EnrollBoardRequest,
    allow_dev: bool,
) -> Result<EnrollBoardResponse, WakeError> {
    if !validate_server_url(wake_url, allow_dev) {
        return Err(WakeError::InvalidUrl(wake_url.to_string()));
    }
    let url = server_admin_boards_url(wake_url);
    let resp = client
        .post(&url)
        .header(AUTHORIZATION, format!("Bearer {admin_token}"))
        .json(req)
        .timeout(ADMIN_REQ_TIMEOUT)
        .send()
        .await
        .map_err(|e| WakeError::Http(e.to_string()))?;
    let status = resp.status();
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return Err(WakeError::Unauthorized);
    }
    if !status.is_success() {
        return Err(WakeError::ServerError {
            status: status.as_u16(),
            retry_after_secs: header_retry_after(&resp),
        });
    }
    resp.json::<EnrollBoardResponse>()
        .await
        .map_err(|e| WakeError::Protocol(format!("invalid /admin/boards JSON: {e}")))
}

/// Unenroll a board via `DELETE /admin/boards/{topic_hex}` with `Bearer <admin_token>`.
pub async fn unenroll_board_admin(
    client: &Client,
    wake_url: &str,
    admin_token: &str,
    topic: &[u8; 32],
    allow_dev: bool,
) -> Result<(), WakeError> {
    if !validate_server_url(wake_url, allow_dev) {
        return Err(WakeError::InvalidUrl(wake_url.to_string()));
    }
    let url = server_admin_board_url(wake_url, topic);
    let resp = client
        .delete(&url)
        .header(AUTHORIZATION, format!("Bearer {admin_token}"))
        .timeout(ADMIN_REQ_TIMEOUT)
        .send()
        .await
        .map_err(|e| WakeError::Http(e.to_string()))?;
    let status = resp.status();
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return Err(WakeError::Unauthorized);
    }
    if status == StatusCode::NO_CONTENT || status == StatusCode::NOT_FOUND || status.is_success() {
        return Ok(());
    }
    Err(WakeError::ServerError {
        status: status.as_u16(),
        retry_after_secs: header_retry_after(&resp),
    })
}

fn decode_hex32(s: &str, label: &str) -> Result<[u8; 32], String> {
    let bytes = data_encoding::HEXLOWER_PERMISSIVE
        .decode(s.trim().as_bytes())
        .map_err(|_| format!("invalid {label} hex: {s:?}"))?;
    bytes
        .try_into()
        .map_err(|_| format!("invalid {label} length (expected 32 bytes)"))
}

/// Summary returned by [`server_add_board`].
#[derive(Clone, Debug)]
pub struct ServerAddResult {
    pub wake_url: String,
    pub head_base_url: Option<String>,
    pub device_id_hex: String,
    pub topic: String,
    pub head_id: String,
    pub head_hex: Option<String>,
    pub saved: bool,
}

/// Summary returned by [`server_status_board`].
#[derive(Clone, Debug)]
pub struct ServerStatusReport {
    pub configured: bool,
    pub wake_url: Option<String>,
    pub head_base_url: Option<String>,
    pub device_id_hex: Option<String>,
    pub head_check: HeadCheck,
    pub last_synced_ms: Option<u64>,
}

/// Enroll a board directory on an on-demand board server:
/// 1. `GET /info` to discover server `endpoint_id`, `device_id`, `enc_pubkey`, `head_base_url`.
/// 2. On a claimed board, grant the server `Role::Member`, wrap the current epoch key, and
///    append `TrustEntry::Server { server: Some(spec) }`.
/// 3. `POST /admin/boards` with `claimed` + verified `trust_entries` / `seed_device_id`.
/// 4. Open a temporary mesh session and trigger an initial `"device"` seed wake so the
///    server settles and writes its initial bundle + head object.
pub async fn server_add_board(
    dir: &std::path::Path,
    wake_url: &str,
    admin_token: &str,
    allow_dev: bool,
) -> Result<ServerAddResult, String> {
    if crate::sync::control::peer_running(dir) {
        return Err(format!(
            "a riftpipe peer is currently running on {} — stop it before running `riftpipe server add`",
            dir.display()
        ));
    }
    let host = crate::sync::mesh::read_host(dir)
        .map_err(|e| format!("failed to read host file in {}: {e}", dir.display()))?
        .ok_or_else(|| {
            format!(
                "no board host identity in {} (.riftpipe-host[.v2] missing; run `riftpipe connect --accept {}` first)",
                dir.display(),
                dir.display()
            )
        })?;
    let device_key = crate::sync::mesh::load_or_create_device(dir)
        .map_err(|e| format!("failed to load device key in {}: {e}", dir.display()))?;
    let my_device_id = device_key.id();

    let mut peer = crate::sync::tree::TreePeer::new();
    peer.set_board(riftpipe_core::security::identity::BoardBinding::from_secret(
        &host.board,
    ));
    peer.set_allow_dev_urls(allow_dev);
    peer.set_identity(DeviceKey::from_seed(&device_key.seed()), false);
    let _ = peer.restore_auth(dir);
    peer.recover_auth(dir)
        .map_err(|e| format!("failed to recover auth state in {}: {e}", dir.display()))?;
    peer.seed(dir);
    let _ = peer.startup();

    let client = build_safe_http_client(allow_dev);
    let info = fetch_server_info(&client, wake_url, allow_dev)
        .await
        .map_err(|e| format!("GET /info failed: {e}"))?;
    let endpoint_id = decode_hex32(&info.endpoint_id, "server endpoint_id")?;
    let device_id = decode_hex32(&info.device_id, "server device_id")?;
    let enc_pub = decode_hex32(&info.enc_pubkey, "server enc_pubkey")?;

    let normalized_wake = wake_url.trim_end_matches('/').to_string();
    let spec = riftpipe_core::security::identity::ServerSpec {
        wake_url: normalized_wake.clone(),
        head_base_url: info.head_base_url.clone(),
        endpoint_id,
        device_id,
    };

    let claimed = peer.trust_log().founder().is_some();
    if claimed {
        if peer.trust_log().role(&my_device_id)
            != Some(riftpipe_core::security::identity::Role::Admin)
        {
            return Err("this device is not an Admin on this claimed board".to_string());
        }
        peer.add_server(spec.clone(), enc_pub, dir)
            .ok_or_else(|| "failed to add server to TrustLog (not an Admin or invalid server spec)".to_string())?;
    }

    let peers = crate::sync::mesh::load_peer_book(dir, host.board.topic());
    let conn = crate::sync::mesh::MeshConn::join_with(crate::sync::mesh::JoinOpts {
        board: host.board,
        bootstrap: None,
        secret_key: Some(host.secret_key()),
        peers,
        discovery: crate::net::rendezvous::DiscoveryConfig::default(),
        relay_only: false,
        allowed_relays: Vec::new(),
    })
    .await
    .map_err(|e| format!("failed to open mesh endpoint for seed wake: {e}"))?;
    let _ = tokio::time::timeout(Duration::from_secs(5), conn.endpoint().online()).await;
    let addr = crate::net::transport::local_addr(conn.endpoint()).await;
    let ticket = crate::sync::mesh::encode_ticket(&host.board, &addr, &[]);

    let req = EnrollBoardRequest {
        ticket,
        claimed,
        trust_entries: if claimed {
            Some(peer.trust_entries().to_vec())
        } else {
            None
        },
        seed_device_id: Some(data_encoding::HEXLOWER.encode(&my_device_id)),
    };
    let enrolled = enroll_board_admin(&client, &normalized_wake, admin_token, &req, allow_dev)
        .await
        .map_err(|e| format!("POST /admin/boards failed: {e}"))?;

    let active = ActiveServer {
        wake_url: spec.wake_url.clone(),
        head_base_url: spec.head_base_url.clone(),
        endpoint_id: spec.endpoint_id,
        device_id: Some(spec.device_id),
        trusted: true,
    };
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let board_copy = host.board;
    let wake_client = client.clone();
    let wake_active = active.clone();
    let wake_addr = addr.clone();
    let wake_key = DeviceKey::from_seed(&device_key.seed());
    let wake_task = tokio::spawn(async move {
        let res = send_wake(
            &wake_client,
            &wake_active,
            &board_copy,
            Some(&wake_key),
            &wake_addr,
            WakeReason::Edit,
            allow_dev,
        )
        .await;
        let _ = stop_tx.send(());
        res
    });

    let run_opts = crate::sync::mesh::RunOpts::new().with_shutdown(stop_rx);
    let run_res = crate::sync::mesh::run_with(conn, dir, &mut peer, run_opts).await;
    let wake_res = wake_task
        .await
        .map_err(|e| format!("seed wake task panicked: {e}"))?;
    if let Err(e) = run_res {
        eprintln!("[server] seed mesh session ended with warning: {e}");
    }
    let outcome = wake_res.map_err(|e| format!("initial seed wake failed: {e}"))?;
    let (head_hex, saved) = match outcome {
        WakeOutcome::Settled { head, saved } => (head, saved),
        WakeOutcome::Timeout { head, saved } => (head, saved),
        WakeOutcome::NoPeer { saved } => (None, saved),
    };

    Ok(ServerAddResult {
        wake_url: normalized_wake,
        head_base_url: info.head_base_url,
        device_id_hex: info.device_id,
        topic: enrolled.topic,
        head_id: enrolled.head_id,
        head_hex,
        saved,
    })
}

/// Remove the configured board server from `<dir>`:
/// revokes the server's `device_id`, rotates the epoch, appends `TrustEntry::Server { server: None }`,
/// and calls `DELETE /admin/boards/{topic}` when `admin_token` is provided.
pub async fn server_remove_board(
    dir: &std::path::Path,
    admin_token: Option<&str>,
    allow_dev: bool,
) -> Result<String, String> {
    if crate::sync::control::peer_running(dir) {
        return Err(format!(
            "a riftpipe peer is currently running on {} — stop it before running `riftpipe server remove`",
            dir.display()
        ));
    }
    let host = crate::sync::mesh::read_host(dir)
        .map_err(|e| format!("failed to read host file in {}: {e}", dir.display()))?
        .ok_or_else(|| format!("no board host identity in {}", dir.display()))?;
    let device_key = crate::sync::mesh::load_or_create_device(dir)
        .map_err(|e| format!("failed to load device key in {}: {e}", dir.display()))?;

    let mut peer = crate::sync::tree::TreePeer::new();
    peer.set_board(riftpipe_core::security::identity::BoardBinding::from_secret(
        &host.board,
    ));
    peer.set_allow_dev_urls(allow_dev);
    peer.set_identity(DeviceKey::from_seed(&device_key.seed()), false);
    let _ = peer.restore_auth(dir);
    peer.recover_auth(dir)
        .map_err(|e| format!("failed to recover auth state in {}: {e}", dir.display()))?;

    let spec = peer
        .trust_log()
        .server()
        .cloned()
        .ok_or_else(|| "no board server is currently configured in TrustLog".to_string())?;
    peer.remove_server(dir)
        .ok_or_else(|| "failed to remove server from TrustLog (this device must be an Admin)".to_string())?;

    if let Some(token) = admin_token {
        let client = build_safe_http_client(allow_dev);
        unenroll_board_admin(&client, &spec.wake_url, token, &host.board.topic(), allow_dev)
            .await
            .map_err(|e| format!("DELETE /admin/boards failed: {e}"))?;
    }

    Ok(spec.wake_url)
}

/// Inspect the configured board server's head object for `<dir>` **without waking**.
pub async fn server_status_board(
    dir: &std::path::Path,
    allow_dev: bool,
) -> Result<ServerStatusReport, String> {
    let host = crate::sync::mesh::read_host(dir)
        .map_err(|e| format!("failed to read host file in {}: {e}", dir.display()))?
        .ok_or_else(|| format!("no board host identity in {}", dir.display()))?;

    let mut peer = crate::sync::tree::TreePeer::new();
    peer.set_board(riftpipe_core::security::identity::BoardBinding::from_secret(
        &host.board,
    ));
    peer.set_allow_dev_urls(allow_dev);
    if let Ok(key) = crate::sync::mesh::load_or_create_device(dir) {
        peer.set_identity(DeviceKey::from_seed(&key.seed()), false);
    }
    let _ = peer.restore_auth(dir);
    peer.recover_auth(dir)
        .map_err(|e| format!("failed to recover auth state in {}: {e}", dir.display()))?;
    peer.seed(dir);

    let active = riftpipe_core::network::wake::resolve_active_server(
        peer.trust_log().founder().is_some(),
        peer.trust_log(),
        None,
        allow_dev,
    );
    let recorded_sync_ms = crate::sync::status::read_sync_status(dir)
        .and_then(|s| s.last_server_sync_ms);

    let Some(active) = active else {
        return Ok(ServerStatusReport {
            configured: false,
            wake_url: None,
            head_base_url: None,
            device_id_hex: None,
            head_check: HeadCheck::Unavailable,
            last_synced_ms: recorded_sync_ms,
        });
    };

    let client = build_safe_http_client(allow_dev);
    let snapshot = riftpipe_core::sync::head::HeadCheckSnapshot::capture(
        host.board,
        peer.mode(),
        peer.trust_log(),
        peer.epochs(),
        &peer.syncer().head_state_input(),
        peer.is_pending_member(),
    );
    let head_check = check_head_snapshot(&client, &active, &snapshot, allow_dev).await;
    let last_synced_ms = match head_check {
        HeadCheck::UpToDate { updated_ms } => Some(updated_ms),
        _ => recorded_sync_ms,
    };

    Ok(ServerStatusReport {
        configured: true,
        wake_url: Some(active.wake_url),
        head_base_url: active.head_base_url,
        device_id_hex: active.device_id.map(|id| data_encoding::HEXLOWER.encode(&id)),
        head_check,
        last_synced_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    #[test]
    fn dns_rebinding_deny_list_blocks_private_loopback_link_local() {
        let denied = [
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 443),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 443),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(172, 16, 0, 5)), 443),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)), 443),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)), 443),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 443),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 443),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 443),
            SocketAddr::new(IpAddr::V6("fe80::1".parse().unwrap()), 443),
            SocketAddr::new(IpAddr::V6("fc00::1".parse().unwrap()), 443),
            SocketAddr::new(IpAddr::V6("::ffff:127.0.0.1".parse().unwrap()), 443),
        ];
        for addr in denied {
            assert!(
                validate_resolved_addrs(&[addr], false).is_err(),
                "must block {addr} when allow_dev=false"
            );
            assert!(
                validate_resolved_addrs(&[addr], true).is_ok(),
                "allow_dev=true permits {addr}"
            );
        }

        // Mixed public + private answer must still fail closed.
        let mixed = [
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 443),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)), 443),
        ];
        assert!(validate_resolved_addrs(&mixed, false).is_err());

        // Public IPs succeed.
        let public = [
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 443),
            SocketAddr::new(IpAddr::V6("2606:4700:4700::1111".parse().unwrap()), 443),
        ];
        assert!(validate_resolved_addrs(&public, false).is_ok());
    }
}
