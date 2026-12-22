//! On-demand board-server wake request authentication and replay protection.
//!
//! Devices authenticate `POST /wake` either with an Ed25519 signature ([`WakeAuth::Device`])
//! or a board-capability BLAKE3 keyed MAC ([`WakeAuth::Link`]) derived from
//! [`BoardSecret::wake_key`].

use std::collections::{HashMap, VecDeque};

use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use serde::{Deserialize, Serialize};

use crate::security::crypto::BoardSecret;
use crate::security::identity::{verify, DeviceId, DeviceKey, TrustEntry, TrustLog};
use crate::security::ticket::ServerHint;

/// Maximum allowed clock skew between client `ts` and server wall-clock time (seconds).
pub const WAKE_MAX_SKEW_SECS: u64 = 60;
/// Replay-cache retention window (seconds): covers the full `[-60, +60]` skew window.
pub const WAKE_REPLAY_TTL_SECS: u64 = 120;
/// Maximum number of `(topic, nonce)` entries kept in [`WakeReplayCache`].
pub const WAKE_REPLAY_CAP: usize = 4096;

/// Reason a client is waking the board server.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum WakeReason {
    Edit = 0,
    Catchup = 1,
    Invite = 2,
}

impl WakeReason {
    /// Canonical wire discriminant used in [`wake_signing_bytes`].
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Canonical lowercase JSON string representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Edit => "edit",
            Self::Catchup => "catchup",
            Self::Invite => "invite",
        }
    }

    /// Parse a wire reason string (`"edit"`, `"catchup"`, or `"invite"`).
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "edit" => Some(Self::Edit),
            "catchup" => Some(Self::Catchup),
            "invite" => Some(Self::Invite),
            _ => None,
        }
    }
}

/// Cryptographic proof attached to a `POST /wake` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WakeAuth {
    Device { device_id: DeviceId, sig: Vec<u8> },
    Link { mac: [u8; 32] },
}

/// Canonical domain-separated bytes signed or MAC'd by a wake requester.
///
/// Binds `topic`, `server_endpoint_id` (preventing hint-relay attacks), `ts`, `nonce`,
/// `peer_addr_bytes` (preventing dial redirection), and `reason`.
pub fn wake_signing_bytes(
    topic: &[u8; 32],
    server_endpoint_id: &[u8; 32],
    ts: u64,
    nonce: &[u8; 16],
    peer_addr_bytes: &[u8],
    reason: WakeReason,
) -> Vec<u8> {
    postcard::to_allocvec(&(
        "riftpipe-wake-v1",
        topic,
        server_endpoint_id,
        ts,
        nonce,
        peer_addr_bytes,
        reason.as_u8(),
    ))
    .expect("encode")
}

/// Sign a wake request using an enrolled device's Ed25519 key.
pub fn sign_wake_device(
    key: &DeviceKey,
    topic: &[u8; 32],
    server_endpoint_id: &[u8; 32],
    ts: u64,
    nonce: [u8; 16],
    peer_addr_bytes: &[u8],
    reason: WakeReason,
) -> WakeAuth {
    let msg = wake_signing_bytes(topic, server_endpoint_id, ts, &nonce, peer_addr_bytes, reason);
    WakeAuth::Device { device_id: key.id(), sig: key.sign(&msg).to_vec() }
}

/// Verify a [`WakeAuth::Device`] signature; returns the verified [`DeviceId`] on success.
pub fn verify_wake_device(
    auth: &WakeAuth,
    topic: &[u8; 32],
    server_endpoint_id: &[u8; 32],
    ts: u64,
    nonce: &[u8; 16],
    peer_addr_bytes: &[u8],
    reason: WakeReason,
) -> Option<DeviceId> {
    let WakeAuth::Device { device_id, sig } = auth else {
        return None;
    };
    let msg = wake_signing_bytes(topic, server_endpoint_id, ts, nonce, peer_addr_bytes, reason);
    verify(device_id, &msg, sig).then_some(*device_id)
}

/// Compute a [`WakeAuth::Link`] keyed MAC using [`BoardSecret::wake_key`].
pub fn mac_wake_link(
    board: &BoardSecret,
    topic: &[u8; 32],
    server_endpoint_id: &[u8; 32],
    ts: u64,
    nonce: &[u8; 16],
    peer_addr_bytes: &[u8],
    reason: WakeReason,
) -> WakeAuth {
    let msg = wake_signing_bytes(topic, server_endpoint_id, ts, nonce, peer_addr_bytes, reason);
    let mac = *blake3::keyed_hash(&board.wake_key(), &msg).as_bytes();
    WakeAuth::Link { mac }
}

/// Verify a [`WakeAuth::Link`] MAC in constant time using `blake3::Hash::eq`.
#[allow(clippy::too_many_arguments)]
pub fn verify_wake_link(
    board: &BoardSecret,
    auth: &WakeAuth,
    topic: &[u8; 32],
    server_endpoint_id: &[u8; 32],
    ts: u64,
    nonce: &[u8; 16],
    peer_addr_bytes: &[u8],
    reason: WakeReason,
) -> bool {
    let WakeAuth::Link { mac } = auth else {
        return false;
    };
    let msg = wake_signing_bytes(topic, server_endpoint_id, ts, nonce, peer_addr_bytes, reason);
    let expected = blake3::keyed_hash(&board.wake_key(), &msg);
    expected == blake3::Hash::from(*mac)
}

/// Return `true` when `ts` is within `±WAKE_MAX_SKEW_SECS` of `now_secs`.
pub fn within_clock_skew(now_secs: u64, ts: u64) -> bool {
    now_secs.abs_diff(ts) <= WAKE_MAX_SKEW_SECS
}

type WakeReplayKey = ([u8; 32], [u8; 16]);

/// Bounded in-memory replay cache keyed by `(topic, nonce)` failing closed at [`WAKE_REPLAY_CAP`].
#[derive(Default, Debug)]
pub struct WakeReplayCache {
    seen: HashMap<WakeReplayKey, u64>,
    order: VecDeque<(WakeReplayKey, u64)>,
}

impl WakeReplayCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.seen.len()
    }

    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }

    /// Return `true` when `(topic, nonce)` was recorded within [`WAKE_REPLAY_TTL_SECS`].
    /// Checked before verifying a signature/MAC so replays are rejected without crypto work.
    pub fn contains(&self, topic: [u8; 32], nonce: [u8; 16], now_secs: u64) -> bool {
        self.seen
            .get(&(topic, nonce))
            .is_some_and(|&inserted_at| now_secs.saturating_sub(inserted_at) <= WAKE_REPLAY_TTL_SECS)
    }

    /// Record `(topic, nonce)` after cryptographic verification succeeds. Returns `false` if
    /// already seen within [`WAKE_REPLAY_TTL_SECS`] or if [`WAKE_REPLAY_CAP`] unexpired entries
    /// are held (fails closed without evicting unexpired entries).
    pub fn insert(&mut self, topic: [u8; 32], nonce: [u8; 16], now_secs: u64) -> bool {
        while let Some(&(old_key, inserted_at)) = self.order.front() {
            if now_secs.saturating_sub(inserted_at) > WAKE_REPLAY_TTL_SECS {
                self.order.pop_front();
                if self.seen.get(&old_key) == Some(&inserted_at) {
                    self.seen.remove(&old_key);
                }
            } else {
                break;
            }
        }
        let key = (topic, nonce);
        if self.seen.contains_key(&key) {
            return false;
        }
        if self.seen.len() >= WAKE_REPLAY_CAP {
            return false;
        }
        self.seen.insert(key, now_secs);
        self.order.push_back((key, now_secs));
        true
    }
}
/// Default minimum cooldown between wakes (30 s).
pub const DEFAULT_WAKE_COOLDOWN_MS: u64 = 30_000;
/// Exponential backoff schedule on HTTP 429/5xx (`30 s -> 60 s -> 5 min`).
pub const WAKE_BACKOFF_SCHEDULE_MS: [u64; 3] = [30_000, 60_000, 300_000];
/// Default local-edit debounce before waking the server (10 s).
pub const DEFAULT_WAKE_EDIT_SECS: u64 = 10;
/// Default missing-peer delay before waking the server (5 s).
pub const DEFAULT_WAKE_MISSING_SECS: u64 = 5;

/// Resolved board server endpoint for client head checks and wake requests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveServer {
    pub wake_url: String,
    pub head_base_url: Option<String>,
    pub endpoint_id: [u8; 32],
    pub device_id: Option<DeviceId>,
    /// `true` when resolved from authenticated `TrustLog::server()`,
    /// `false` when resolved from an untrusted `ServerHint` (must use `"link"` auth only).
    pub trusted: bool,
}

/// Resolve the active board server with strict trust precedence:
/// - If `TrustLog::server()` is present (and passes URL validation), always use it (`trusted = true`).
/// - On a claimed board (`claimed == true` or `trust.founder().is_some()`), `TrustLog::server()`
///   always overrides `hint`, including `None` suppressing a stale `ServerHint`.
/// - On unclaimed boards or before `TrustLog` arrives, falls back to `hint` (if valid) with
///   `trusted = false` (forcing `"link"` auth only, never `"device"`).
pub fn resolve_active_server(
    claimed: bool,
    trust: &TrustLog,
    hint: Option<&ServerHint>,
    allow_dev: bool,
) -> Option<ActiveServer> {
    if let Some(spec) = trust.server() {
        return spec.validate_urls(allow_dev).then(|| ActiveServer {
            wake_url: spec.wake_url.clone(),
            head_base_url: spec.head_base_url.clone(),
            endpoint_id: spec.endpoint_id,
            device_id: Some(spec.device_id),
            trusted: true,
        });
    }
    if claimed || trust.founder().is_some() {
        return None;
    }
    let h = hint?;
    h.validate_urls(allow_dev).then(|| ActiveServer {
        wake_url: h.wake_url.clone(),
        head_base_url: h.head_base_url.clone(),
        endpoint_id: h.endpoint_id,
        device_id: None,
        trusted: false,
    })
}

/// Client-side wake cooldown and exponential backoff state (`30 s -> 60 s -> 5 min`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeBackoff {
    cooldown_ms: u64,
    next_allowed_ms: u64,
    consecutive_failures: u32,
}

impl Default for WakeBackoff {
    fn default() -> Self {
        Self::new()
    }
}

impl WakeBackoff {
    pub fn new() -> Self {
        Self::with_cooldown_ms(DEFAULT_WAKE_COOLDOWN_MS)
    }

    pub fn with_cooldown_ms(cooldown_ms: u64) -> Self {
        Self {
            cooldown_ms,
            next_allowed_ms: 0,
            consecutive_failures: 0,
        }
    }

    /// Whether a wake attempt is permitted at `now_ms`.
    pub fn can_wake(&self, now_ms: u64) -> bool {
        now_ms >= self.next_allowed_ms
    }

    /// Milliseconds remaining until the next wake attempt is allowed (0 if ready).
    pub fn remaining_ms(&self, now_ms: u64) -> u64 {
        self.next_allowed_ms.saturating_sub(now_ms)
    }

    /// Record a completed wake: resets failure streak and starts the normal cooldown.
    pub fn record_success(&mut self, now_ms: u64) {
        self.consecutive_failures = 0;
        self.next_allowed_ms = now_ms.saturating_add(self.cooldown_ms);
    }

    /// Record a `429` / `5xx` / transport failure: advances the `30 s -> 60 s -> 5 min`
    /// backoff schedule and honors `Retry-After` when larger.
    pub fn record_backoff(&mut self, now_ms: u64, retry_after_secs: Option<u64>) {
        let idx = (self.consecutive_failures as usize).min(WAKE_BACKOFF_SCHEDULE_MS.len() - 1);
        let step_ms = WAKE_BACKOFF_SCHEDULE_MS[idx];
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let retry_ms = retry_after_secs.map_or(0, |s| s.saturating_mul(1000));
        self.next_allowed_ms = now_ms.saturating_add(step_ms.max(retry_ms));
    }

    /// Clear any active cooldown/backoff (e.g. when the configured server changes).
    pub fn reset(&mut self) {
        self.next_allowed_ms = 0;
        self.consecutive_failures = 0;
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }
}

/// Pending board-server wake triggers (invite, debounced edit, missing-peer catchup).
///
/// Shared by native and browser loops so failed wakes re-arm the dispatched reason
/// and retry once [`WakeBackoff`] allows the next attempt.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WakeTriggers {
    pub invite_due: bool,
    pub edit_due_ms: Option<u64>,
    pub missing_due_ms: Option<u64>,
}

impl WakeTriggers {
    pub fn arm_invite(&mut self) {
        self.invite_due = true;
    }

    pub fn arm_edit(&mut self, due_ms: u64) {
        self.edit_due_ms = Some(due_ms);
    }

    pub fn arm_missing_if_unset(&mut self, due_ms: u64) {
        if self.missing_due_ms.is_none() {
            self.missing_due_ms = Some(due_ms);
        }
    }

    pub fn clear_all(&mut self) {
        self.invite_due = false;
        self.edit_due_ms = None;
        self.missing_due_ms = None;
    }

    /// Next due wake reason at `now_ms`, in priority order (`Invite` > `Edit` > `Catchup`).
    pub fn next_due(&self, now_ms: u64, no_neighbors: bool) -> Option<WakeReason> {
        if self.invite_due {
            Some(WakeReason::Invite)
        } else if self.edit_due_ms.is_some_and(|due| now_ms >= due) {
            Some(WakeReason::Edit)
        } else if no_neighbors && self.missing_due_ms.is_some_and(|due| now_ms >= due) {
            Some(WakeReason::Catchup)
        } else {
            None
        }
    }

    /// Re-arm `reason` after a failed wake or unsaved timeout so the next tick after
    /// [`WakeBackoff`] expires retries it immediately.
    pub fn rearm(&mut self, reason: WakeReason, now_ms: u64) {
        match reason {
            WakeReason::Invite => self.invite_due = true,
            WakeReason::Edit => {
                self.edit_due_ms = Some(self.edit_due_ms.map_or(now_ms, |t| t.min(now_ms)));
            }
            WakeReason::Catchup => {
                self.missing_due_ms = Some(self.missing_due_ms.map_or(now_ms, |t| t.min(now_ms)));
            }
        }
    }
}

/// Parse an integer `Retry-After` HTTP header value (seconds).
pub fn parse_retry_after_secs(val: &str) -> Option<u64> {
    val.trim().parse::<u64>().ok()
}

/// Terminal outcome of a streaming `POST /wake` NDJSON session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WakeOutcome {
    Settled { head: Option<String>, saved: bool },
    Timeout { head: Option<String>, saved: bool },
    NoPeer { saved: bool },
}

/// Public identity JSON returned by `GET /info`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    pub protocol_version: u32,
    pub endpoint_id: String,
    pub device_id: String,
    pub enc_pubkey: String,
    #[serde(default)]
    pub head_base_url: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub max_pickup_ttl_secs: Option<u64>,
    #[serde(default)]
    pub max_pickup_blob_bytes: Option<u64>,
}

/// Request JSON sent to `POST /admin/boards`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EnrollBoardRequest {
    pub ticket: String,
    pub claimed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trust_entries: Option<Vec<TrustEntry>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub seed_device_id: Option<String>,
}

/// Response JSON returned by `POST /admin/boards`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollBoardResponse {
    pub topic: String,
    pub head_id: String,
    #[serde(default)]
    pub head_url: Option<String>,
}

/// JSON auth object inside `POST /wake`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum WakeAuthJson {
    Device { device_id: String, sig: String },
    Link { mac: String },
}

/// JSON body sent to `POST /wake`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeRequestJson {
    pub topic: String,
    pub ts: u64,
    pub nonce: String,
    pub peer_addr: String,
    pub reason: String,
    pub auth: WakeAuthJson,
}

/// Single NDJSON line streamed by `POST /wake`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WakeStreamLine {
    pub status: String,
    #[serde(default)]
    pub head: Option<String>,
    #[serde(default)]
    pub saved: Option<bool>,
}

impl WakeStreamLine {
    /// Convert a terminal status line (`settled`, `timeout`, `no_peer`) into a [`WakeOutcome`].
    pub fn into_outcome(self) -> Option<WakeOutcome> {
        match self.status.as_str() {
            "settled" => Some(WakeOutcome::Settled {
                head: self.head,
                saved: self.saved.unwrap_or(false),
            }),
            "timeout" => Some(WakeOutcome::Timeout {
                head: self.head,
                saved: self.saved.unwrap_or(false),
            }),
            "no_peer" => Some(WakeOutcome::NoPeer {
                saved: self.saved.unwrap_or(false),
            }),
            _ => None,
        }
    }
}

/// Whether this peer may authenticate `POST /wake` with `"device"` auth instead of `"link"` MAC.
///
/// Requires both a `TrustLog`-verified server (`active.trusted`) and this device being an
/// authorized member in `trust`. Pending joiners and link-only viewers on a claimed board have
/// `active.trusted == true` once `TrustLog` syncs, but are not authorized members: sending
/// `"device"` auth would fail with `401 Unauthorized` on the server's post-seed check.
pub fn should_use_device_wake_auth(
    active: &ActiveServer,
    trust: &TrustLog,
    device_id: &DeviceId,
) -> bool {
    active.trusted && trust.is_authorized(device_id)
}

/// Build and authenticate a `POST /wake` request body.
///
/// Signs with `"device"` **only** when `server.trusted && device_key.is_some()`, else uses a
/// `"link"` MAC derived from `BoardSecret::wake_key()`.
pub fn build_wake_request(
    server: &ActiveServer,
    board: &BoardSecret,
    device_key: Option<&DeviceKey>,
    peer_addr_bytes: &[u8],
    reason: WakeReason,
    ts: u64,
    nonce: [u8; 16],
) -> WakeRequestJson {
    let topic = board.topic();
    let auth = match (server.trusted, device_key) {
        (true, Some(key)) => match sign_wake_device(
            key,
            &topic,
            &server.endpoint_id,
            ts,
            nonce,
            peer_addr_bytes,
            reason,
        ) {
            WakeAuth::Device { device_id, sig } => WakeAuthJson::Device {
                device_id: HEXLOWER.encode(&device_id),
                sig: HEXLOWER.encode(&sig),
            },
            WakeAuth::Link { .. } => unreachable!(),
        },
        _ => match mac_wake_link(
            board,
            &topic,
            &server.endpoint_id,
            ts,
            &nonce,
            peer_addr_bytes,
            reason,
        ) {
            WakeAuth::Link { mac } => WakeAuthJson::Link {
                mac: HEXLOWER.encode(&mac),
            },
            WakeAuth::Device { .. } => unreachable!(),
        },
    };
    WakeRequestJson {
        topic: HEXLOWER.encode(&topic),
        ts,
        nonce: HEXLOWER.encode(&nonce),
        peer_addr: BASE64URL_NOPAD.encode(peer_addr_bytes),
        reason: reason.as_str().to_string(),
        auth,
    }
}

/// Derive a server's `GET /info` URL from its `wake_url` (replacing a trailing `/wake` path
/// with `/info`, or appending `/info`).
pub fn server_info_url(wake_url: &str) -> String {
    let trimmed = wake_url.trim_end_matches('/');
    if let Some(base) = trimmed.strip_suffix("/wake") {
        format!("{base}/info")
    } else {
        format!("{trimmed}/info")
    }
}

/// Derive a server's `POST /admin/boards` URL from its `wake_url`.
pub fn server_admin_boards_url(wake_url: &str) -> String {
    let trimmed = wake_url.trim_end_matches('/');
    if let Some(base) = trimmed.strip_suffix("/wake") {
        format!("{base}/admin/boards")
    } else {
        format!("{trimmed}/admin/boards")
    }
}

/// Derive a server's `DELETE /admin/boards/{topic_hex}` URL from its `wake_url`.
pub fn server_admin_board_url(wake_url: &str, topic: &[u8; 32]) -> String {
    format!("{}/{}", server_admin_boards_url(wake_url), HEXLOWER.encode(topic))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reason_roundtrip() {
        for (reason, text, code) in [
            (WakeReason::Edit, "edit", 0),
            (WakeReason::Catchup, "catchup", 1),
            (WakeReason::Invite, "invite", 2),
        ] {
            assert_eq!(reason.as_str(), text);
            assert_eq!(reason.as_u8(), code);
            assert_eq!(WakeReason::parse(text), Some(reason));
        }
        assert_eq!(WakeReason::parse("unknown"), None);
    }

    #[test]
    fn device_sign_verify_and_tamper_checks() {
        let key = DeviceKey::from_seed(&[1u8; 32]);
        let topic = [2u8; 32];
        let ep = [3u8; 32];
        let ts = 1_766_000_000;
        let nonce = [4u8; 16];
        let addr = b"endpoint-addr-bytes";

        let auth = sign_wake_device(&key, &topic, &ep, ts, nonce, addr, WakeReason::Edit);
        assert_eq!(
            verify_wake_device(&auth, &topic, &ep, ts, &nonce, addr, WakeReason::Edit),
            Some(key.id())
        );

        // Tampering any bound field fails verification.
        assert_eq!(verify_wake_device(&auth, &[9u8; 32], &ep, ts, &nonce, addr, WakeReason::Edit), None);
        assert_eq!(verify_wake_device(&auth, &topic, &[9u8; 32], ts, &nonce, addr, WakeReason::Edit), None);
        assert_eq!(verify_wake_device(&auth, &topic, &ep, ts + 1, &nonce, addr, WakeReason::Edit), None);
        assert_eq!(verify_wake_device(&auth, &topic, &ep, ts, &[9u8; 16], addr, WakeReason::Edit), None);
        assert_eq!(verify_wake_device(&auth, &topic, &ep, ts, &nonce, b"other-addr", WakeReason::Edit), None);
        assert_eq!(verify_wake_device(&auth, &topic, &ep, ts, &nonce, addr, WakeReason::Catchup), None);

        // Cross-variant auth fails.
        let link_auth = mac_wake_link(&BoardSecret::Legacy([5u8; 32]), &topic, &ep, ts, &nonce, addr, WakeReason::Invite);
        assert_eq!(verify_wake_device(&link_auth, &topic, &ep, ts, &nonce, addr, WakeReason::Invite), None);
    }

    #[test]
    fn link_mac_verify_and_v1_v2_separation() {
        let raw = [0x42u8; 32];
        let v1 = BoardSecret::Legacy(raw);
        let v2 = BoardSecret::CreatorBound { nonce: raw, creator: [0x11; 32] };
        let ep = [0x77; 32];
        let ts = 1_766_000_123;
        let nonce = [0x88; 16];
        let addr = b"addr";

        let mac_v1 = mac_wake_link(&v1, &v1.topic(), &ep, ts, &nonce, addr, WakeReason::Invite);
        assert!(verify_wake_link(&v1, &mac_v1, &v1.topic(), &ep, ts, &nonce, addr, WakeReason::Invite));
        assert!(!verify_wake_link(&v2, &mac_v1, &v1.topic(), &ep, ts, &nonce, addr, WakeReason::Invite));
        assert!(!verify_wake_link(&v1, &mac_v1, &v1.topic(), &[0x99; 32], ts, &nonce, addr, WakeReason::Invite));
        assert!(!verify_wake_link(&v1, &mac_v1, &v1.topic(), &ep, ts, &nonce, b"tampered", WakeReason::Invite));
        assert!(!verify_wake_link(&v1, &mac_v1, &v1.topic(), &ep, ts, &nonce, addr, WakeReason::Edit));

        let mac_v2 = mac_wake_link(&v2, &v2.topic(), &ep, ts, &nonce, addr, WakeReason::Catchup);
        assert!(verify_wake_link(&v2, &mac_v2, &v2.topic(), &ep, ts, &nonce, addr, WakeReason::Catchup));
        assert!(!verify_wake_link(&v1, &mac_v2, &v2.topic(), &ep, ts, &nonce, addr, WakeReason::Catchup));
    }

    #[test]
    fn clock_skew_enforces_60s_bounds() {
        let now = 1_766_000_000;
        assert!(within_clock_skew(now, now));
        assert!(within_clock_skew(now, now - 60));
        assert!(within_clock_skew(now, now + 60));
        assert!(!within_clock_skew(now, now - 61));
        assert!(!within_clock_skew(now, now + 61));
    }

    #[test]
    fn replay_cache_splits_contains_insert_and_fails_closed_at_cap() {
        let mut cache = WakeReplayCache::new();
        let topic = [0xaa; 32];
        let nonce = [0xbb; 16];

        assert!(!cache.contains(topic, nonce, 1000));
        assert!(cache.insert(topic, nonce, 1000));
        assert!(cache.contains(topic, nonce, 1000));
        assert!(!cache.insert(topic, nonce, 1000));
        assert!(cache.contains(topic, nonce, 1000 + WAKE_REPLAY_TTL_SECS));
        assert!(!cache.insert(topic, nonce, 1000 + WAKE_REPLAY_TTL_SECS));
        assert!(!cache.contains(topic, nonce, 1000 + WAKE_REPLAY_TTL_SECS + 1));
        assert!(cache.insert(topic, nonce, 1000 + WAKE_REPLAY_TTL_SECS + 1));

        // Different topic with same nonce is distinct.
        assert!(!cache.contains([0xcc; 32], nonce, 1200));
        assert!(cache.insert([0xcc; 32], nonce, 1200));

        // Fill up to WAKE_REPLAY_CAP and verify failing closed without evicting unexpired entries.
        let mut capped = WakeReplayCache::new();
        for i in 0..WAKE_REPLAY_CAP {
            let mut n = [0u8; 16];
            n[..8].copy_from_slice(&(i as u64).to_le_bytes());
            assert!(capped.insert(topic, n, 2000));
        }
        assert_eq!(capped.len(), WAKE_REPLAY_CAP);

        let extra_nonce = [0xff; 16];
        assert!(!capped.contains(topic, extra_nonce, 2000));
        assert!(!capped.insert(topic, extra_nonce, 2000));
        assert_eq!(capped.len(), WAKE_REPLAY_CAP);

        // Oldest unexpired entry (i == 0) was NOT evicted.
        let first_nonce = [0u8; 16];
        assert!(capped.contains(topic, first_nonce, 2000));
        assert!(!capped.insert(topic, first_nonce, 2000));
        assert_eq!(capped.len(), WAKE_REPLAY_CAP);

        // Once the TTL expires, expired entries drain and new inserts succeed again.
        assert!(capped.insert(topic, extra_nonce, 2000 + WAKE_REPLAY_TTL_SECS + 1));
        assert_eq!(capped.len(), 1);
    }
    #[test]
    fn resolve_active_server_precedence_and_trust() {
        use crate::security::identity::{BoardBinding, ServerSpec};

        let admin = DeviceKey::from_seed(&[10; 32]);
        let server_dev = DeviceKey::from_seed(&[11; 32]);
        let board = BoardSecret::CreatorBound { nonce: [0x22; 32], creator: admin.id() };
        let hint = ServerHint {
            wake_url: "https://hint.example.com/wake".into(),
            head_base_url: Some("https://heads.example.com/heads".into()),
            endpoint_id: [0x33; 32],
        };

        // Unclaimed / before TrustLog arrives -> hint is used with trusted = false.
        let empty_trust = TrustLog::new();
        let resolved = resolve_active_server(false, &empty_trust, Some(&hint), false).expect("hint");
        assert!(!resolved.trusted);
        assert_eq!(resolved.wake_url, hint.wake_url);
        assert_eq!(resolved.device_id, None);

        // Claimed board with TrustLog having no server -> suppresses stale hint (returns None).
        let mut trust = TrustLog::new();
        trust.set_board(BoardBinding::from_secret(&board));
        assert!(trust.apply(admin.bound_genesis(&board.topic(), None)));
        assert_eq!(resolve_active_server(true, &trust, Some(&hint), false), None);
        // Even if caller passes claimed=false, trust.founder().is_some() still suppresses stale hint.
        assert_eq!(resolve_active_server(false, &trust, Some(&hint), false), None);

        // TrustLog::server() requires server device_id to be authorized.
        let spec = ServerSpec {
            wake_url: "https://real.example.com/wake".into(),
            head_base_url: Some("https://real-heads.example.com/heads".into()),
            endpoint_id: [0x44; 32],
            device_id: server_dev.id(),
        };
        assert!(trust.apply(admin.set_server(&board.topic(), Some(spec.clone()), 1, [7; 16])));
        assert_eq!(resolve_active_server(true, &trust, Some(&hint), false), None);

        // Once server device_id is admitted, TrustLog::server() overrides hint with trusted = true.
        assert!(trust.apply(admin.grant(server_dev.id(), crate::security::identity::Role::Member, [6; 16])));
        let active = resolve_active_server(true, &trust, Some(&hint), false).expect("trust server");
        assert!(active.trusted);
        assert_eq!(active.wake_url, spec.wake_url);
        assert_eq!(active.endpoint_id, spec.endpoint_id);
        assert_eq!(active.device_id, Some(server_dev.id()));

        // Clearing server via TrustEntry::Server { server: None } again suppresses hint.
        assert!(trust.apply(admin.set_server(&board.topic(), None, 2, [8; 16])));
        assert_eq!(resolve_active_server(true, &trust, Some(&hint), false), None);
    }

    #[test]
    fn wake_backoff_cooldown_exponential_and_retry_after() {
        let mut b = WakeBackoff::new();
        assert!(b.can_wake(1_000));

        // Success starts 30 s cooldown.
        b.record_success(1_000);
        assert!(!b.can_wake(30_999));
        assert_eq!(b.remaining_ms(20_000), 11_000);
        assert!(b.can_wake(31_000));

        // 429/5xx backoff: 30 s -> 60 s -> 5 min -> 5 min.
        b.record_backoff(100_000, None);
        assert_eq!(b.remaining_ms(100_000), 30_000);
        b.record_backoff(200_000, None);
        assert_eq!(b.remaining_ms(200_000), 60_000);
        b.record_backoff(300_000, None);
        assert_eq!(b.remaining_ms(300_000), 300_000);
        b.record_backoff(700_000, None);
        assert_eq!(b.remaining_ms(700_000), 300_000);

        // Retry-After larger than backoff step is honored.
        b.record_success(1_000_000);
        b.record_backoff(1_050_000, Some(120));
        assert_eq!(b.remaining_ms(1_050_000), 120_000);
        assert_eq!(parse_retry_after_secs(" 45 "), Some(45));
        assert_eq!(parse_retry_after_secs("invalid"), None);
    }

    #[test]
    fn build_wake_request_uses_device_only_when_trusted() {
        let key = DeviceKey::from_seed(&[21; 32]);
        let board = BoardSecret::Legacy([0x66; 32]);
        let untrusted = ActiveServer {
            wake_url: "https://hint.example.com/wake".into(),
            head_base_url: None,
            endpoint_id: [0x77; 32],
            device_id: None,
            trusted: false,
        };
        let req_hint = build_wake_request(&untrusted, &board, Some(&key), b"addr", WakeReason::Invite, 1000, [1; 16]);
        assert!(matches!(req_hint.auth, WakeAuthJson::Link { .. }), "untrusted hint must never send device auth");

        let trusted = ActiveServer { trusted: true, device_id: Some([0x88; 32]), ..untrusted };
        let req_dev = build_wake_request(&trusted, &board, Some(&key), b"addr", WakeReason::Edit, 1000, [2; 16]);
        assert!(matches!(req_dev.auth, WakeAuthJson::Device { .. }));

        let req_no_key = build_wake_request(&trusted, &board, None, b"addr", WakeReason::Catchup, 1000, [3; 16]);
        assert!(matches!(req_no_key.auth, WakeAuthJson::Link { .. }));
    }

    #[test]
    fn should_use_device_wake_auth_requires_trusted_server_and_authorized_member() {
        let founder = DeviceKey::from_seed(&[31; 32]);
        let member = DeviceKey::from_seed(&[32; 32]);
        let pending = DeviceKey::from_seed(&[33; 32]);
        let board = BoardSecret::CreatorBound { nonce: [0x55; 32], creator: founder.id() };
        let topic = board.topic();
        let mut trust = TrustLog::new();
        trust.set_board(crate::security::identity::BoardBinding::from_secret(&board));
        assert!(trust.apply(founder.bound_genesis(&topic, None)));
        assert!(trust.apply(founder.grant(member.id(), crate::security::identity::Role::Member, [7; 16])));

        let trusted = ActiveServer {
            wake_url: "https://srv.example.com/wake".into(),
            head_base_url: None,
            endpoint_id: [0x77; 32],
            device_id: Some([0x88; 32]),
            trusted: true,
        };
        let untrusted = ActiveServer { trusted: false, device_id: None, ..trusted.clone() };

        assert!(should_use_device_wake_auth(&trusted, &trust, &founder.id()));
        assert!(should_use_device_wake_auth(&trusted, &trust, &member.id()));
        assert!(
            !should_use_device_wake_auth(&trusted, &trust, &pending.id()),
            "pending joiner must fall back to link auth even after syncing TrustEntry::Server"
        );
        assert!(
            !should_use_device_wake_auth(&untrusted, &trust, &founder.id()),
            "untrusted hint must never use device auth"
        );
    }

    #[test]
    fn wake_triggers_rearm_on_failure_and_retry_after_backoff() {
        let mut triggers = WakeTriggers::default();
        let mut backoff = WakeBackoff::new();

        // Arm edit due at t=10_000, dispatch, then fail with 429 Retry-After: 45s.
        triggers.arm_edit(10_000);
        assert_eq!(triggers.next_due(9_999, false), None);
        let reason = triggers.next_due(10_000, false).expect("edit due");
        assert_eq!(reason, WakeReason::Edit);
        assert!(backoff.can_wake(10_000));
        triggers.clear_all();

        // Failure at t=11_000 records backoff and re-arms the dispatched reason.
        backoff.record_backoff(11_000, Some(45));
        triggers.rearm(reason, 11_000);
        assert_eq!(backoff.consecutive_failures(), 1);
        assert_eq!(triggers.next_due(11_000, false), Some(WakeReason::Edit));
        assert!(!backoff.can_wake(55_999));
        // Once backoff expires at 11_000 + 45_000 = 56_000, the edit wake retries.
        assert!(backoff.can_wake(56_000));
        assert_eq!(triggers.next_due(56_000, false), Some(WakeReason::Edit));

        // UpToDate / PendingNoChange resets failure streak.
        triggers.clear_all();
        backoff.record_success(56_500);
        assert_eq!(backoff.consecutive_failures(), 0);
        assert_eq!(triggers.next_due(90_000, false), None);

        // Unsaved timeout re-arms Invite and Catchup too.
        triggers.rearm(WakeReason::Invite, 90_000);
        assert_eq!(triggers.next_due(90_000, false), Some(WakeReason::Invite));
        triggers.clear_all();
        triggers.rearm(WakeReason::Catchup, 90_000);
        assert_eq!(triggers.next_due(90_000, false), None);
        assert_eq!(triggers.next_due(90_000, true), Some(WakeReason::Catchup));
    }
}
