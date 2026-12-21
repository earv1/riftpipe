//! Browser head-check and streaming wake client for the on-demand board server.
//!
//! Mirrors `src/sync/wake_client.rs` over `web_sys::Window::fetch_with_request`:
//! - Always sets `credentials: RequestCredentials::Omit` and `redirect: RequestRedirect::Error`
//!   so no ambient cookies are sent and cross-origin redirects fail closed.
//! - Reuses the shared pure protocol, two-layer head-check, server resolution, and backoff
//!   logic in `riftpipe_core::network::wake` and `riftpipe_core::sync::head`.
//! - Streams `POST /wake` NDJSON responses via `ReadableStreamDefaultReader` until a terminal
//!   `settled`, `timeout`, or `no_peer` line arrives.

use iroh::EndpointAddr;
use js_sys::{Reflect, Uint8Array};
use riftpipe_core::network::wake::{
    build_wake_request, parse_retry_after_secs, server_admin_board_url, server_admin_boards_url,
    server_info_url, WakeStreamLine,
};
use riftpipe_core::security::crypto::BoardSecret;
use riftpipe_core::security::identity::{validate_server_url, DeviceKey};
use riftpipe_core::sync::head::head_object_url;
use std::fmt;
use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    Headers, ReadableStreamDefaultReader, Request, RequestCredentials, RequestInit,
    RequestRedirect, Response,
};

pub use riftpipe_core::network::wake::{
    resolve_active_server, ActiveServer, EnrollBoardRequest, EnrollBoardResponse, ServerInfo,
    WakeBackoff, WakeOutcome, WakeReason,
};
pub use riftpipe_core::sync::head::{HeadCheck, HeadCheckSnapshot};

/// Maximum buffered NDJSON line length before aborting a malformed wake stream.
const WAKE_LINE_MAX_BYTES: usize = 64 * 1024;

/// Errors returned by browser wake and server-admin HTTP operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WakeError {
    InvalidUrl(String),
    Http(String),
    Unauthorized,
    RateLimited { retry_after_secs: Option<u64> },
    ServerError {
        status: u16,
        retry_after_secs: Option<u64>,
    },
    Protocol(String),
}

impl fmt::Display for WakeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(u) => write!(f, "invalid server URL: {u}"),
            Self::Http(e) => write!(f, "HTTP error: {e}"),
            Self::Unauthorized => write!(f, "server rejected credentials (401/403)"),
            Self::RateLimited { retry_after_secs } => {
                write!(f, "server rate-limited wake (429, retry_after={retry_after_secs:?})")
            }
            Self::ServerError {
                status,
                retry_after_secs,
            } => write!(
                f,
                "server error HTTP {status} (retry_after={retry_after_secs:?})"
            ),
            Self::Protocol(e) => write!(f, "wake protocol error: {e}"),
        }
    }
}

/// Whether the current page origin is a local development host (`localhost`, `127.0.0.1`, `::1`).
///
/// Production `https://` origins fail closed on `http://` and private-IP server URLs;
/// local dev / headless-Chrome test origins allow loopback URLs.
pub fn allow_dev_urls() -> bool {
    let Some(win) = web_sys::window() else {
        return false;
    };
    let Ok(host) = win.location().hostname() else {
        return false;
    };
    matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]")
}

fn unix_now_secs() -> u64 {
    (js_sys::Date::now() / 1000.0).max(0.0) as u64
}

fn fresh_nonce() -> [u8; 16] {
    let mut nonce = [0u8; 16];
    nonce.copy_from_slice(&riftpipe_core::security::crypto::generate_secret()[..16]);
    nonce
}

fn js_err_string(v: JsValue) -> String {
    v.as_string()
        .or_else(|| {
            js_sys::Reflect::get(&v, &JsValue::from_str("message"))
                .ok()
                .and_then(|m| m.as_string())
        })
        .unwrap_or_else(|| format!("{v:?}"))
}

fn build_request(
    url: &str,
    method: &str,
    json_body: Option<&str>,
    bearer_token: Option<&str>,
) -> Result<Request, WakeError> {
    let init = RequestInit::new();
    init.set_method(method);
    init.set_credentials(RequestCredentials::Omit);
    init.set_redirect(RequestRedirect::Error);

    let headers = Headers::new().map_err(|e| WakeError::Http(js_err_string(e)))?;
    if let Some(body) = json_body {
        headers
            .set("Content-Type", "application/json")
            .map_err(|e| WakeError::Http(js_err_string(e)))?;
        init.set_body(&JsValue::from_str(body));
    }
    if let Some(token) = bearer_token {
        headers
            .set("Authorization", &format!("Bearer {token}"))
            .map_err(|e| WakeError::Http(js_err_string(e)))?;
    }
    init.set_headers(&headers);

    Request::new_with_str_and_init(url, &init).map_err(|e| WakeError::Http(js_err_string(e)))
}

async fn fetch_request(req: &Request) -> Result<Response, WakeError> {
    let win = web_sys::window().ok_or_else(|| WakeError::Http("window unavailable".into()))?;
    let resp_val = JsFuture::from(win.fetch_with_request(req))
        .await
        .map_err(|e| WakeError::Http(js_err_string(e)))?;
    resp_val
        .dyn_into::<Response>()
        .map_err(|_| WakeError::Http("fetch did not return a Response".into()))
}

fn response_retry_after(resp: &Response) -> Option<u64> {
    let raw = resp.headers().get("retry-after").ok().flatten()?;
    parse_retry_after_secs(&raw)
}

/// Perform a zero-wake two-layer head check against the server's public-read head object.
///
/// Uses `credentials: Omit` and `redirect: Error`. Never wakes the server.
pub async fn check_head_snapshot(
    server: &ActiveServer,
    snapshot: &HeadCheckSnapshot,
    allow_dev: bool,
) -> HeadCheck {
    let Some(base) = server.head_base_url.as_deref() else {
        return HeadCheck::Unavailable;
    };
    if !validate_server_url(base, allow_dev) {
        return HeadCheck::Unavailable;
    }
    let url = head_object_url(base, &snapshot.board);
    let Ok(req) = build_request(&url, "GET", None, None) else {
        return HeadCheck::Unavailable;
    };
    let Ok(resp) = fetch_request(&req).await else {
        return HeadCheck::Unavailable;
    };
    let status = resp.status();
    if status == 404 {
        return HeadCheck::NeedsWake;
    }
    if !(200..300).contains(&status) {
        return HeadCheck::Unavailable;
    }
    let Ok(buf_promise) = resp.array_buffer() else {
        return HeadCheck::Unavailable;
    };
    let Ok(buf_val) = JsFuture::from(buf_promise).await else {
        return HeadCheck::Unavailable;
    };
    let bytes = Uint8Array::new(&buf_val).to_vec();
    snapshot.evaluate(&bytes)
}

/// Send `POST /wake` and stream NDJSON status lines via `ReadableStreamDefaultReader`
/// until a terminal `settled`, `timeout`, or `no_peer` line arrives.
///
/// Signs with `"device"` **only** when `server.trusted && device_key.is_some()`, else uses
/// a `"link"` MAC derived from `BoardSecret::wake_key()`.
pub async fn send_wake(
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
    let payload = build_wake_request(
        server,
        board,
        device_key,
        &peer_addr_bytes,
        reason,
        unix_now_secs(),
        fresh_nonce(),
    );
    let body =
        serde_json::to_string(&payload).map_err(|e| WakeError::Protocol(e.to_string()))?;
    let req = build_request(&server.wake_url, "POST", Some(&body), None)?;
    let resp = fetch_request(&req).await?;

    let status = resp.status();
    if status == 401 || status == 403 {
        return Err(WakeError::Unauthorized);
    }
    if status == 429 {
        return Err(WakeError::RateLimited {
            retry_after_secs: response_retry_after(&resp),
        });
    }
    if !(200..300).contains(&status) {
        return Err(WakeError::ServerError {
            status,
            retry_after_secs: response_retry_after(&resp),
        });
    }

    let Some(stream) = resp.body() else {
        let text_val = JsFuture::from(
            resp.text()
                .map_err(|e| WakeError::Http(js_err_string(e)))?,
        )
        .await
        .map_err(|e| WakeError::Http(js_err_string(e)))?;
        let text = text_val.as_string().unwrap_or_default();
        return parse_wake_lines(&text);
    };

    let reader: ReadableStreamDefaultReader = stream
        .get_reader()
        .dyn_into()
        .map_err(|_| WakeError::Protocol("response body did not yield a default reader".into()))?;

    let mut buf: Vec<u8> = Vec::new();
    loop {
        let chunk_obj = JsFuture::from(reader.read())
            .await
            .map_err(|e| WakeError::Http(js_err_string(e)))?;
        let done = Reflect::get(&chunk_obj, &JsValue::from_str("done"))
            .ok()
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        if done {
            break;
        }
        if let Ok(val) = Reflect::get(&chunk_obj, &JsValue::from_str("value")) {
            if !val.is_undefined() && !val.is_null() {
                let bytes = Uint8Array::new(&val).to_vec();
                buf.extend_from_slice(&bytes);
                while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
                    let line_bytes: Vec<u8> = buf.drain(..=nl).collect();
                    let line = std::str::from_utf8(&line_bytes)
                        .map_err(|e| WakeError::Protocol(format!("non-UTF8 wake line: {e}")))?
                        .trim();
                    if line.is_empty() {
                        continue;
                    }
                    let parsed: WakeStreamLine = serde_json::from_str(line).map_err(|e| {
                        WakeError::Protocol(format!("malformed wake JSON line: {e}"))
                    })?;
                    if let Some(outcome) = parsed.into_outcome() {
                        let _ = reader.cancel();
                        return Ok(outcome);
                    }
                }
                if buf.len() > WAKE_LINE_MAX_BYTES {
                    let _ = reader.cancel();
                    return Err(WakeError::Protocol(
                        "wake NDJSON line exceeded limit".into(),
                    ));
                }
            }
        }
    }

    if !buf.is_empty() {
        let trailing = std::str::from_utf8(&buf)
            .map_err(|e| WakeError::Protocol(format!("non-UTF8 trailing wake line: {e}")))?;
        return parse_wake_lines(trailing);
    }

    Err(WakeError::Protocol(
        "wake stream ended without terminal status".into(),
    ))
}

fn parse_wake_lines(text: &str) -> Result<WakeOutcome, WakeError> {
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let parsed: WakeStreamLine = serde_json::from_str(line)
            .map_err(|e| WakeError::Protocol(format!("malformed wake JSON line: {e}")))?;
        if let Some(outcome) = parsed.into_outcome() {
            return Ok(outcome);
        }
    }
    Err(WakeError::Protocol(
        "wake stream ended without terminal status".into(),
    ))
}

/// Fetch `GET /info` from the server derived from `wake_url`.
pub async fn fetch_server_info(wake_url: &str, allow_dev: bool) -> Result<ServerInfo, WakeError> {
    if !validate_server_url(wake_url, allow_dev) {
        return Err(WakeError::InvalidUrl(wake_url.to_string()));
    }
    let url = server_info_url(wake_url);
    let req = build_request(&url, "GET", None, None)?;
    let resp = fetch_request(&req).await?;
    let status = resp.status();
    if !(200..300).contains(&status) {
        return Err(WakeError::ServerError {
            status,
            retry_after_secs: response_retry_after(&resp),
        });
    }
    let text_val = JsFuture::from(
        resp.text()
            .map_err(|e| WakeError::Http(js_err_string(e)))?,
    )
    .await
    .map_err(|e| WakeError::Http(js_err_string(e)))?;
    let text = text_val.as_string().unwrap_or_default();
    serde_json::from_str(&text)
        .map_err(|e| WakeError::Protocol(format!("invalid /info JSON: {e}")))
}

/// Enroll a board via `POST /admin/boards` with `Authorization: Bearer <admin_token>`.
pub async fn enroll_board_admin(
    wake_url: &str,
    admin_token: &str,
    req_body: &EnrollBoardRequest,
    allow_dev: bool,
) -> Result<EnrollBoardResponse, WakeError> {
    if !validate_server_url(wake_url, allow_dev) {
        return Err(WakeError::InvalidUrl(wake_url.to_string()));
    }
    let url = server_admin_boards_url(wake_url);
    let body =
        serde_json::to_string(req_body).map_err(|e| WakeError::Protocol(e.to_string()))?;
    let req = build_request(&url, "POST", Some(&body), Some(admin_token))?;
    let resp = fetch_request(&req).await?;
    let status = resp.status();
    if status == 401 || status == 403 {
        return Err(WakeError::Unauthorized);
    }
    if !(200..300).contains(&status) {
        return Err(WakeError::ServerError {
            status,
            retry_after_secs: response_retry_after(&resp),
        });
    }
    let text_val = JsFuture::from(
        resp.text()
            .map_err(|e| WakeError::Http(js_err_string(e)))?,
    )
    .await
    .map_err(|e| WakeError::Http(js_err_string(e)))?;
    let text = text_val.as_string().unwrap_or_default();
    serde_json::from_str(&text)
        .map_err(|e| WakeError::Protocol(format!("invalid /admin/boards JSON: {e}")))
}

/// Unenroll a board via `DELETE /admin/boards/{topic}` with `Authorization: Bearer <admin_token>`.
pub async fn unenroll_board_admin(
    wake_url: &str,
    admin_token: &str,
    topic: &[u8; 32],
    allow_dev: bool,
) -> Result<(), WakeError> {
    if !validate_server_url(wake_url, allow_dev) {
        return Err(WakeError::InvalidUrl(wake_url.to_string()));
    }
    let url = server_admin_board_url(wake_url, topic);
    let req = build_request(&url, "DELETE", None, Some(admin_token))?;
    let resp = fetch_request(&req).await?;
    let status = resp.status();
    if status == 401 || status == 403 {
        return Err(WakeError::Unauthorized);
    }
    if status == 204 || status == 404 || (200..300).contains(&status) {
        return Ok(());
    }
    Err(WakeError::ServerError {
        status,
        retry_after_secs: response_retry_after(&resp),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use riftpipe_core::security::identity::{BoardBinding, DeviceKey, Role, ServerSpec, TrustLog};
    use riftpipe_core::security::ticket::ServerHint;
    use wasm_bindgen_test::*;

    wasm_bindgen_test_configure!(run_in_browser);

    fn sample_spec(url: &str, device_id: [u8; 32]) -> ServerSpec {
        ServerSpec {
            wake_url: url.to_string(),
            head_base_url: Some("https://heads.example.com".to_string()),
            endpoint_id: [0x11; 32],
            device_id,
        }
    }

    fn sample_hint(url: &str) -> ServerHint {
        ServerHint {
            wake_url: url.to_string(),
            head_base_url: Some("https://hint-heads.example.com".to_string()),
            endpoint_id: [0x22; 32],
        }
    }

    #[wasm_bindgen_test]
    fn resolve_active_server_claimed_overrides_hint_including_none() {
        let founder = DeviceKey::from_seed(&[10; 32]);
        let srv = DeviceKey::from_seed(&[11; 32]);
        let board = BoardSecret::CreatorBound {
            nonce: [0x22; 32],
            creator: founder.id(),
        };
        let hint = sample_hint("https://hint.example.com/wake");

        // Unclaimed board uses hint with trusted=false.
        let empty = TrustLog::new();
        let active = resolve_active_server(false, &empty, Some(&hint), false).unwrap();
        assert!(!active.trusted);
        assert_eq!(active.wake_url, hint.wake_url);

        // Claimed board with no Server entry suppresses stale hint.
        let mut claimed_no_server = TrustLog::new();
        claimed_no_server.set_board(BoardBinding::from_secret(&board));
        assert!(claimed_no_server.apply(founder.bound_genesis(&board.topic(), None)));
        assert!(resolve_active_server(true, &claimed_no_server, Some(&hint), false).is_none());

        // Claimed board with Server entry overrides hint with trusted=true.
        let spec = sample_spec("https://real.example.com/wake", srv.id());
        assert!(claimed_no_server.apply(founder.grant(srv.id(), Role::Member, [1; 16])));
        assert!(claimed_no_server.apply(founder.set_server(
            &board.topic(),
            Some(spec.clone()),
            1,
            [2; 16],
        )));
        let active = resolve_active_server(true, &claimed_no_server, Some(&hint), false).unwrap();
        assert!(active.trusted);
        assert_eq!(active.wake_url, spec.wake_url);
        assert_eq!(active.device_id, Some(srv.id()));

        // Clearing Server entry suppresses hint again.
        assert!(claimed_no_server.apply(founder.set_server(&board.topic(), None, 2, [3; 16])));
        assert!(resolve_active_server(true, &claimed_no_server, Some(&hint), false).is_none());
    }

    #[wasm_bindgen_test]
    fn wake_backoff_follows_30s_60s_5m_and_retry_after() {
        let mut b = WakeBackoff::new();
        assert!(b.can_wake(0));
        b.record_success(1_000);
        assert!(!b.can_wake(30_999));
        assert!(b.can_wake(31_000));

        // 1st failure: 30s
        b.record_backoff(40_000, None);
        assert!(!b.can_wake(69_999));
        assert!(b.can_wake(70_000));

        // 2nd failure: 60s
        b.record_backoff(70_000, None);
        assert!(!b.can_wake(129_999));
        assert!(b.can_wake(130_000));

        // 3rd failure: 5m (300s)
        b.record_backoff(130_000, None);
        assert!(!b.can_wake(429_999));
        assert!(b.can_wake(430_000));

        // Larger Retry-After wins
        b.record_backoff(500_000, Some(600));
        assert!(!b.can_wake(1_099_999));
        assert!(b.can_wake(1_100_000));
    }

    #[wasm_bindgen_test]
    fn inbox_overflow_propagates_and_clears_when_drained() {
        use riftpipe_core::security::auth_session::{AuthConfig, AuthSession};
        use riftpipe_core::security::onboard::JoinRequest;
        use riftpipe_core::sync::{sign_inbox_overflow, MeshMsg};

        let founder = DeviceKey::from_seed(&[21; 32]);
        let server_key = DeviceKey::from_seed(&[22; 32]);
        let requester = DeviceKey::from_seed(&[23; 32]);
        let board = BoardSecret::CreatorBound {
            nonce: [0x44; 32],
            creator: founder.id(),
        };
        let binding = BoardBinding::from_secret(&board);

        let mut admin_sess = AuthSession::new(AuthConfig::browser());
        admin_sess.set_board(binding);
        admin_sess.set_identity(DeviceKey::from_seed(&founder.seed()), false, None);
        assert!(admin_sess.claim(None).is_some());
        let _ = admin_sess.grant(server_key.id(), Role::Member, [9; 16]);
        assert!(!admin_sess.inbox_overflow());

        // Receive a pending join request and an authenticated InboxOverflow from an authorized peer.
        let req = JoinRequest::create(&requester, "bob");
        let _ = admin_sess.accept(MeshMsg::Request(req), 1_000);
        let overflow_msg = sign_inbox_overflow(&server_key, &board.topic());
        let fx = admin_sess.accept(overflow_msg, 1_100);
        assert!(fx.auth_changed);
        assert!(admin_sess.inbox_overflow());

        // Draining the pending inbox clears inbox_overflow.
        let _ = admin_sess.grant(requester.id(), Role::Member, [10; 16]);
        assert!(admin_sess.pending_requests().is_empty());
        assert!(!admin_sess.inbox_overflow());
    }

    #[wasm_bindgen_test]
    fn unclaimed_server_hint_updates_and_clears_active_server() {
        use std::cell::RefCell;
        use std::rc::Rc;
        use riftpipe_core::security::identity::TrustLog;
        use riftpipe_core::security::ticket::ServerHint;

        let trust = TrustLog::new();
        let shared_hint: Rc<RefCell<Option<ServerHint>>> = Rc::new(RefCell::new(None));

        // Initially unclaimed with no hint -> no active server.
        assert!(resolve_active_server(false, &trust, shared_hint.borrow().as_ref(), false).is_none());

        // Simulating addServer on an unclaimed board updates shared server_hint.
        *shared_hint.borrow_mut() = Some(ServerHint {
            wake_url: "https://wake.example.com/wake".into(),
            head_base_url: Some("https://head.example.com/heads".into()),
            endpoint_id: [0x55; 32],
        });
        let active = resolve_active_server(false, &trust, shared_hint.borrow().as_ref(), false)
            .expect("unclaimed board must resolve newly added server hint");
        assert!(!active.trusted);
        assert_eq!(active.wake_url, "https://wake.example.com/wake");
        assert_eq!(active.endpoint_id, [0x55; 32]);

        // Simulating removeServer clears shared server_hint.
        *shared_hint.borrow_mut() = None;
        assert!(resolve_active_server(false, &trust, shared_hint.borrow().as_ref(), false).is_none());
    }

    #[wasm_bindgen_test]
    fn wake_triggers_rearm_after_failed_wake() {
        use riftpipe_core::network::wake::{WakeBackoff, WakeReason, WakeTriggers};

        let mut triggers = WakeTriggers::default();
        let mut backoff = WakeBackoff::new();
        triggers.arm_invite();
        let reason = triggers.next_due(1_000, false).expect("invite due");
        triggers.clear_all();

        // Simulate failed wake (5xx) -> backoff + rearm.
        backoff.record_backoff(1_500, None);
        triggers.rearm(reason, 1_500);
        assert!(!backoff.can_wake(31_499));
        assert!(backoff.can_wake(31_500));
        assert_eq!(triggers.next_due(31_500, false), Some(WakeReason::Invite));
    }
}
