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
