//! HTTP server (`axum`) for the on-demand board server.
//!
//! Implements:
//! - `GET /healthz` (kubelet-only, no CORS)
//! - `GET /info` (public server identity JSON, wildcard CORS)
//! - `POST /admin/boards` and `DELETE /admin/boards/{topic_hex}` (`Bearer <ADMIN_TOKEN>`, no wildcard CORS)
//! - `OPTIONS /wake` and `POST /wake` (authenticated streaming wake admission gate, wildcard CORS)

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::header::{self, HeaderName, HeaderValue};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use futures_util::stream;
use iroh::EndpointAddr;
use riftpipe_core::security::crypto::BoardSecret;
use riftpipe_core::sync::head::head_id_hex;
use riftpipe_core::security::identity::{validate_server_url, DeviceId, Role, TrustEntry, TrustLog};
use riftpipe_core::security::epoch::AccessMode;
use riftpipe_core::sync::PROTOCOL_VERSION;
use riftpipe_core::security::ticket;
use riftpipe_core::network::wake::{
    verify_wake_device, verify_wake_link, within_clock_skew, WakeAuth, WakeReason, WakeReplayCache,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex as AsyncMutex, RwLock};
use url::Url;
use zeroize::Zeroizing;

use crate::net::transport::IrohNet;
use crate::server::blob_store::{ServerBoardBlobStore, DEFAULT_MAX_BOARD_BLOB_BYTES};
use crate::server::bundle::{
    bundle_key, head_key, meta_key, verify_trust_log, BoardMetaV1, BoardRegistryV1, BoardStore,
    BundleError, EnrolledBoard, ServerIdentityV1, FORMAT_V1, MAX_COMMIT_RETRIES,
    MAX_META_COMPRESSED, MAX_META_DECODED, MAX_REGISTRY_COMPRESSED, MAX_REGISTRY_DECODED,
    REGISTRY_KEY,
};
use crate::server::pickup::{
    CommitPickupInput, PickupBlobDescriptor, PickupLimits, PickupStore, PickupStoreError,
    DEFAULT_MAX_PICKUPS, DEFAULT_MAX_PICKUP_BLOB_BYTES, DEFAULT_MAX_PICKUP_ENVELOPE_BYTES,
    DEFAULT_MAX_PICKUP_TTL_SECS, DEFAULT_MAX_TOTAL_PICKUP_BYTES, MAX_PICKUP_CHUNK_CIPHERTEXT_BYTES,
};
use crate::server::storage::StorageError;

pub const DEFAULT_PORT: u16 = 8080;
pub const MIN_ADMIN_TOKEN_LEN: usize = 32;
pub const DEFAULT_MAX_BOARDS: usize = 64;
pub const DEFAULT_WAKE_GRACE_SECS: u64 = 5;
pub const DEFAULT_WAKE_CAP_SECS: u64 = 60;
pub const MAX_WAKE_CAP_SECS: u64 = 120;
pub const DEFAULT_WAKE_NO_PEER_SECS: u64 = 15;
pub const DEFAULT_COOLDOWN_MEMBER_SECS: u64 = 30;
pub const DEFAULT_COOLDOWN_RESTRICTED_SECS: u64 = 300;
pub const MAX_CONCURRENT_SESSIONS: usize = 4;
pub const MAX_CALLERS_PER_BOARD: usize = 16;
pub const ADMIN_BODY_LIMIT: usize = 64 * 1024;
pub const WAKE_BODY_LIMIT: usize = 4 * 1024;
pub const RETRY_AFTER_CONCURRENCY_SECS: u64 = 15;
const CALLER_WINDOW_MAX_ENTRIES: usize = 4096;

/// Runtime configuration for `riftpipe server`.
#[derive(Clone)]
pub struct ServerConfig {
    pub port: u16,
    admin_token: Zeroizing<String>,
    admin_token_mac_key: [u8; 32],
    admin_token_mac: blake3::Hash,
    deposit_token: Option<Zeroizing<String>>,
    deposit_token_mac_key: [u8; 32],
    deposit_token_mac: Option<blake3::Hash>,
    pub head_base_url: Option<String>,
    pub max_boards: usize,
    pub allowed_relays: Vec<Url>,
    pub admin_cors_origins: Vec<String>,
    pub allow_dev_urls: bool,
    pub wake_grace_secs: u64,
    pub wake_cap_secs: u64,
    pub wake_no_peer_secs: u64,
    pub cooldown_member_secs: u64,
    pub cooldown_restricted_secs: u64,
    pub max_pickups: usize,
    pub max_pickup_envelope_bytes: usize,
    pub max_pickup_blob_bytes: u64,
    pub max_total_pickup_bytes: u64,
    pub max_pickup_ttl_secs: u64,
    pub max_board_blob_bytes: u64,
}

impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerConfig")
            .field("port", &self.port)
            .field("admin_token", &"[REDACTED]")
            .field(
                "deposit_token",
                &self.deposit_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("head_base_url", &self.head_base_url)
            .field("max_boards", &self.max_boards)
            .field("allowed_relays", &self.allowed_relays)
            .field("admin_cors_origins", &self.admin_cors_origins)
            .field("allow_dev_urls", &self.allow_dev_urls)
            .field("wake_grace_secs", &self.wake_grace_secs)
            .field("wake_cap_secs", &self.wake_cap_secs)
            .field("wake_no_peer_secs", &self.wake_no_peer_secs)
            .field("cooldown_member_secs", &self.cooldown_member_secs)
            .field("cooldown_restricted_secs", &self.cooldown_restricted_secs)
            .field("max_pickups", &self.max_pickups)
            .field("max_pickup_envelope_bytes", &self.max_pickup_envelope_bytes)
            .field("max_pickup_blob_bytes", &self.max_pickup_blob_bytes)
            .field("max_total_pickup_bytes", &self.max_total_pickup_bytes)
            .field("max_pickup_ttl_secs", &self.max_pickup_ttl_secs)
            .field("max_board_blob_bytes", &self.max_board_blob_bytes)
            .finish()
    }
}

impl ServerConfig {
    /// Construct a configuration with defaults and a validated `ADMIN_TOKEN` (≥ 32 bytes).
    pub fn new(admin_token: String) -> Result<Self, String> {
        if admin_token.len() < MIN_ADMIN_TOKEN_LEN {
            return Err(format!(
                "ADMIN_TOKEN must be at least {MIN_ADMIN_TOKEN_LEN} bytes"
            ));
        }
        let admin_token_mac_key: [u8; 32] = rand::random();
        let admin_token_mac = blake3::keyed_hash(&admin_token_mac_key, admin_token.as_bytes());
        Ok(Self {
            port: DEFAULT_PORT,
            admin_token: Zeroizing::new(admin_token),
            admin_token_mac_key,
            admin_token_mac,
            deposit_token: None,
            deposit_token_mac_key: rand::random(),
            deposit_token_mac: None,
            head_base_url: None,
            max_boards: DEFAULT_MAX_BOARDS,
            allowed_relays: default_allowed_relays(),
            admin_cors_origins: Vec::new(),
            allow_dev_urls: false,
            wake_grace_secs: DEFAULT_WAKE_GRACE_SECS,
            wake_cap_secs: DEFAULT_WAKE_CAP_SECS,
            wake_no_peer_secs: DEFAULT_WAKE_NO_PEER_SECS,
            cooldown_member_secs: DEFAULT_COOLDOWN_MEMBER_SECS,
            cooldown_restricted_secs: DEFAULT_COOLDOWN_RESTRICTED_SECS,
            max_pickups: DEFAULT_MAX_PICKUPS,
            max_pickup_envelope_bytes: DEFAULT_MAX_PICKUP_ENVELOPE_BYTES,
            max_pickup_blob_bytes: DEFAULT_MAX_PICKUP_BLOB_BYTES,
            max_total_pickup_bytes: DEFAULT_MAX_TOTAL_PICKUP_BYTES,
            max_pickup_ttl_secs: DEFAULT_MAX_PICKUP_TTL_SECS,
            max_board_blob_bytes: DEFAULT_MAX_BOARD_BLOB_BYTES,
        })
    }

    /// Configure an optional dedicated `SERVER_DEPOSIT_TOKEN` (≥ 32 bytes when set).
    pub fn set_deposit_token(&mut self, token: Option<String>) -> Result<(), String> {
        match token {
            Some(tok) => {
                if tok.len() < MIN_ADMIN_TOKEN_LEN {
                    return Err(format!(
                        "SERVER_DEPOSIT_TOKEN must be at least {MIN_ADMIN_TOKEN_LEN} bytes"
                    ));
                }
                let key: [u8; 32] = rand::random();
                let mac = blake3::keyed_hash(&key, tok.as_bytes());
                self.deposit_token = Some(Zeroizing::new(tok));
                self.deposit_token_mac_key = key;
                self.deposit_token_mac = Some(mac);
                Ok(())
            }
            None => {
                self.deposit_token = None;
                self.deposit_token_mac = None;
                Ok(())
            }
        }
    }

    /// Parse configuration from environment variables.
    pub fn from_env() -> Result<Self, String> {
        let admin_token = std::env::var("ADMIN_TOKEN")
            .map_err(|_| "ADMIN_TOKEN environment variable is required".to_string())?;
        let mut cfg = Self::new(admin_token)?;

        if let Ok(raw) = std::env::var("SERVER_DEPOSIT_TOKEN") {
            let trimmed = raw.trim().to_string();
            if !trimmed.is_empty() {
                cfg.set_deposit_token(Some(trimmed))?;
            }
        }

        cfg.allow_dev_urls = parse_bool_env("ALLOW_DEV_URLS", false)?;
        cfg.port = parse_u16_env("PORT", DEFAULT_PORT)?;
        cfg.max_boards = parse_usize_env("MAX_BOARDS", DEFAULT_MAX_BOARDS)?;
        if cfg.max_boards == 0 {
            return Err("MAX_BOARDS must be at least 1".to_string());
        }

        if let Ok(raw) = std::env::var("HEAD_BASE_URL") {
            let trimmed = raw.trim().trim_end_matches('/').to_string();
            if !trimmed.is_empty() {
                if !validate_server_url(&trimmed, cfg.allow_dev_urls) {
                    return Err("HEAD_BASE_URL is not a valid allowed server URL".to_string());
                }
                cfg.head_base_url = Some(trimmed);
            }
        }

        if let Ok(raw) = std::env::var("ALLOWED_RELAYS") {
            let parsed = parse_relay_list(&raw)?;
            if !parsed.is_empty() {
                cfg.allowed_relays = parsed;
            }
        }

        if let Ok(raw) = std::env::var("ADMIN_CORS_ORIGINS") {
            cfg.admin_cors_origins = parse_origin_list(&raw, cfg.allow_dev_urls)?;
        }

        cfg.wake_grace_secs = parse_u64_env("WAKE_GRACE_SECS", DEFAULT_WAKE_GRACE_SECS)?;
        cfg.wake_cap_secs = parse_u64_env("WAKE_CAP_SECS", DEFAULT_WAKE_CAP_SECS)?;
        if cfg.wake_cap_secs == 0 || cfg.wake_cap_secs > MAX_WAKE_CAP_SECS {
            return Err(format!(
                "WAKE_CAP_SECS must be between 1 and {MAX_WAKE_CAP_SECS}"
            ));
        }
        cfg.wake_no_peer_secs = parse_u64_env("WAKE_NO_PEER_SECS", DEFAULT_WAKE_NO_PEER_SECS)?;
        if cfg.wake_no_peer_secs == 0 {
            return Err("WAKE_NO_PEER_SECS must be at least 1".to_string());
        }
        cfg.cooldown_member_secs =
            parse_u64_env("COOLDOWN_MEMBER_SECS", DEFAULT_COOLDOWN_MEMBER_SECS)?;
        cfg.cooldown_restricted_secs =
            parse_u64_env("COOLDOWN_RESTRICTED_SECS", DEFAULT_COOLDOWN_RESTRICTED_SECS)?;

        cfg.max_pickups = parse_usize_env("SERVER_MAX_PICKUPS", DEFAULT_MAX_PICKUPS)?;
        if cfg.max_pickups == 0 {
            return Err("SERVER_MAX_PICKUPS must be at least 1".to_string());
        }
        cfg.max_pickup_envelope_bytes = parse_usize_env(
            "SERVER_MAX_PICKUP_ENVELOPE_BYTES",
            DEFAULT_MAX_PICKUP_ENVELOPE_BYTES,
        )?;
        if cfg.max_pickup_envelope_bytes == 0 {
            return Err("SERVER_MAX_PICKUP_ENVELOPE_BYTES must be at least 1".to_string());
        }
        cfg.max_pickup_blob_bytes =
            parse_u64_env("SERVER_MAX_PICKUP_BLOB_BYTES", DEFAULT_MAX_PICKUP_BLOB_BYTES)?;
        cfg.max_total_pickup_bytes = parse_u64_env(
            "SERVER_MAX_TOTAL_PICKUP_BYTES",
            DEFAULT_MAX_TOTAL_PICKUP_BYTES,
        )?;
        cfg.max_pickup_ttl_secs =
            parse_u64_env("SERVER_MAX_PICKUP_TTL_SECS", DEFAULT_MAX_PICKUP_TTL_SECS)?;
        if cfg.max_pickup_ttl_secs == 0 {
            return Err("SERVER_MAX_PICKUP_TTL_SECS must be at least 1".to_string());
        }
        cfg.max_board_blob_bytes =
            parse_u64_env("SERVER_MAX_BOARD_BLOB_BYTES", DEFAULT_MAX_BOARD_BLOB_BYTES)?;

        Ok(cfg)
    }

    /// Constant-time comparison against `ADMIN_TOKEN` via BLAKE3 keyed hash.
    pub fn verify_admin_token(&self, candidate: &str) -> bool {
        let _ = &self.admin_token;
        blake3::keyed_hash(&self.admin_token_mac_key, candidate.as_bytes()) == self.admin_token_mac
    }

    /// Constant-time comparison against `SERVER_DEPOSIT_TOKEN` (if configured) or `ADMIN_TOKEN`.
    pub fn verify_deposit_token(&self, candidate: &str) -> bool {
        if let Some(expected) = self.deposit_token_mac {
            let _ = &self.deposit_token;
            if blake3::keyed_hash(&self.deposit_token_mac_key, candidate.as_bytes()) == expected {
                return true;
            }
        }
        self.verify_admin_token(candidate)
    }

    /// Construct [`PickupLimits`] derived from this server configuration.
    pub fn pickup_limits(&self) -> PickupLimits {
        PickupLimits {
            max_pickups: self.max_pickups,
            max_envelope_bytes: self.max_pickup_envelope_bytes,
            max_blob_bytes: self.max_pickup_blob_bytes,
            max_total_bytes: self.max_total_pickup_bytes,
            max_ttl_ms: self.max_pickup_ttl_secs.saturating_mul(1000),
        }
    }

    pub fn head_url_for(&self, head_id: &str) -> Option<String> {
        self.head_base_url
            .as_deref()
            .map(|base| format!("{}/{head_id}", base.trim_end_matches('/')))
    }

    /// Whether `origin` is explicitly allowed for cross-origin `/admin/*` requests.
    ///
    /// Never matches wildcard `*`: requires either an exact match in `admin_cors_origins`
    /// or, when `allow_dev_urls` is enabled, a loopback `http://` origin.
    pub fn is_allowed_admin_origin(&self, origin: &str) -> bool {
        let Some(normalized) = normalize_origin(origin) else {
            return false;
        };
        if self.admin_cors_origins.iter().any(|allowed| allowed == &normalized) {
            return true;
        }
        if self.allow_dev_urls {
            if let Ok(parsed) = Url::parse(&normalized) {
                if parsed.scheme() == "http" {
                    return matches!(
                        parsed.host_str(),
                        Some("localhost" | "127.0.0.1" | "[::1]")
                    );
                }
            }
        }
        false
    }
}

/// Default relay allowlist: `RIFTPIPE_IROH_RELAY` if set, else iroh's configured relay map.
pub fn default_allowed_relays() -> Vec<Url> {
    if let Some(relay) = IrohNet::from_env().relay {
        return vec![Url::from(relay)];
    }
    let relay_urls = |map: &iroh::RelayMap| -> Vec<Url> {
        map.urls::<Vec<iroh::RelayUrl>>()
            .into_iter()
            .map(Url::from)
            .collect()
    };
    match iroh::endpoint::default_relay_mode() {
        iroh::RelayMode::Custom(map) => relay_urls(&map),
        iroh::RelayMode::Default => relay_urls(&iroh::defaults::prod::default_relay_map()),
        iroh::RelayMode::Staging => relay_urls(&iroh::defaults::staging::default_relay_map()),
        iroh::RelayMode::Disabled => Vec::new(),
    }
}

fn parse_relay_list(raw: &str) -> Result<Vec<Url>, String> {
    let mut out = Vec::new();
    for part in raw.split(|c: char| c == ',' || c.is_whitespace()) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let url =
            Url::parse(part).map_err(|e| format!("invalid ALLOWED_RELAYS URL {part:?}: {e}"))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(format!(
                "ALLOWED_RELAYS entry must be an http(s) URL with host: {part:?}"
            ));
        }
        out.push(url);
    }
    Ok(out)
}

fn normalize_origin(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "*" {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || (parsed.path() != "" && parsed.path() != "/")
    {
        return None;
    }
    let host = parsed.host_str()?;
    match parsed.port() {
        Some(port) => Some(format!("{}://{host}:{port}", parsed.scheme())),
        None => Some(format!("{}://{host}", parsed.scheme())),
    }
}

fn parse_origin_list(raw: &str, allow_dev_urls: bool) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for part in raw.split(|c: char| c == ',' || c.is_whitespace()) {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let normalized = normalize_origin(part)
            .ok_or_else(|| format!("invalid ADMIN_CORS_ORIGINS origin {part:?}"))?;
        let parsed = Url::parse(&normalized)
            .map_err(|e| format!("invalid ADMIN_CORS_ORIGINS origin {part:?}: {e}"))?;
        let scheme_ok = parsed.scheme() == "https"
            || (allow_dev_urls
                && parsed.scheme() == "http"
                && matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")));
        if !scheme_ok {
            return Err(format!(
                "ADMIN_CORS_ORIGINS origin must use https:// (or loopback http:// with ALLOW_DEV_URLS): {part:?}"
            ));
        }
        if !out.contains(&normalized) {
            out.push(normalized);
        }
    }
    Ok(out)
}

fn parse_bool_env(name: &str, default: bool) -> Result<bool, String> {
    match std::env::var(name) {
        Ok(val) => match val.trim().to_ascii_lowercase().as_str() {
            "" => Ok(default),
            "1" | "true" | "yes" | "on" => Ok(true),
            "0" | "false" | "no" | "off" => Ok(false),
            other => Err(format!("invalid boolean for {name}: {other:?}")),
        },
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(e) => Err(format!("failed to read {name}: {e}")),
    }
}

fn parse_u16_env(name: &str, default: u16) -> Result<u16, String> {
    match std::env::var(name) {
        Ok(val) if !val.trim().is_empty() => val
            .trim()
            .parse::<u16>()
            .map_err(|e| format!("invalid {name}: {e}")),
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(default),
        Err(e) => Err(format!("failed to read {name}: {e}")),
    }
}

fn parse_u64_env(name: &str, default: u64) -> Result<u64, String> {
    match std::env::var(name) {
        Ok(val) if !val.trim().is_empty() => val
            .trim()
            .parse::<u64>()
            .map_err(|e| format!("invalid {name}: {e}")),
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(default),
        Err(e) => Err(format!("failed to read {name}: {e}")),
    }
}

fn parse_usize_env(name: &str, default: usize) -> Result<usize, String> {
    match std::env::var(name) {
        Ok(val) if !val.trim().is_empty() => val
            .trim()
            .parse::<usize>()
            .map_err(|e| format!("invalid {name}: {e}")),
        Ok(_) | Err(std::env::VarError::NotPresent) => Ok(default),
        Err(e) => Err(format!("failed to read {name}: {e}")),
    }
}

/// Verified and admitted `POST /wake` payload handed to the wake session manager.
#[derive(Clone, Debug)]
pub struct AdmittedWake {
    pub topic: [u8; 32],
    pub enrolled: EnrolledBoard,
    pub meta: BoardMetaV1,
    pub meta_etag: String,
    pub peer_addr: EndpointAddr,
    pub reason: WakeReason,
    pub caller_is_member: bool,
    pub caller_device_id: Option<DeviceId>,
    pub now_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WakeDispatchError {
    TooManySessions,
    TooManyCallers,
    /// The existing session for this topic has started its exit/commit sequence
    /// (`ActiveSession::closing`) and is no longer reading `attach_tx`. Reject
    /// rather than attach to a channel nobody drains, or race its in-flight
    /// `commit_state` with a brand-new session over stale `meta`/`meta_etag`
    /// (TOCTOU between `is_active`/`load_or_cached_meta` and `attach_or_start`).
    SessionClosing,
    Internal(String),
}

/// Interface between the HTTP admission gate and the wake session coordinator.
#[async_trait]
pub trait WakeSessionManager: Send + Sync {
    /// Whether a wake session for `topic` is currently active.
    async fn is_active(&self, topic: &[u8; 32]) -> bool;

    /// Attach to an active board wake session or start a new one, returning the
    /// NDJSON response body whose first chunk is `{"status":"waking"}\n`.
    async fn attach_or_start(&self, wake: AdmittedWake) -> Result<Body, WakeDispatchError>;

    /// Cancel an active wake session (if any) when a board is administratively removed.
    async fn cancel_board(&self, topic: &[u8; 32]);
}

/// Default stub session manager that immediately emits `{"status":"waking"}\n`.
/// Used in HTTP admission unit tests; production wires [`crate::server::wake_loop::WakeCoordinator`].
#[derive(Default)]
pub struct StubWakeManager;

#[async_trait]
impl WakeSessionManager for StubWakeManager {
    async fn is_active(&self, _topic: &[u8; 32]) -> bool {
        false
    }

    async fn attach_or_start(&self, _wake: AdmittedWake) -> Result<Body, WakeDispatchError> {
        let chunks = vec![Ok::<_, std::io::Error>(bytes::Bytes::from_static(
            b"{\"status\":\"waking\"}\n",
        ))];
        Ok(Body::from_stream(stream::iter(chunks)))
    }

    async fn cancel_board(&self, _topic: &[u8; 32]) {}
}

#[derive(Clone)]
struct CachedRegistry {
    registry: BoardRegistryV1,
    etag: Option<String>,
}

#[derive(Clone)]
pub struct CachedMeta {
    pub meta: BoardMetaV1,
    pub etag: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum CallerKey {
    Device(DeviceId),
    Endpoint([u8; 32]),
}

/// Shared state for all HTTP handlers.
pub struct ServerState {
    config: ServerConfig,
    store: Arc<BoardStore>,
    pickup_store: Arc<PickupStore>,
    blob_store: Arc<ServerBoardBlobStore>,
    identity: ServerIdentityV1,
    endpoint_id_bytes: [u8; 32],
    admin_lock: AsyncMutex<()>,
    registry: RwLock<CachedRegistry>,
    meta_cache: RwLock<HashMap<[u8; 32], CachedMeta>>,
    replay_cache: Mutex<WakeReplayCache>,
    caller_windows: Mutex<HashMap<([u8; 32], CallerKey), u64>>,
    sessions: RwLock<Arc<dyn WakeSessionManager>>,
    registry_notify: tokio::sync::Notify,
}

impl ServerState {
    /// Load `server/boards.enc` (initializing an empty in-memory registry if absent)
    /// and construct shared HTTP server state.
    pub async fn new(
        config: ServerConfig,
        store: Arc<BoardStore>,
        identity: ServerIdentityV1,
        sessions: Arc<dyn WakeSessionManager>,
    ) -> Result<Self, BundleError> {
        let cached_reg = load_registry_from_store(&store).await?;
        let endpoint_id_bytes = *identity.endpoint_secret_key().public().as_bytes();
        let pickup_store = Arc::new(PickupStore::new(
            store.storage_arc(),
            store.crypto().clone(),
            config.pickup_limits(),
        ));
        let blob_store = Arc::new(ServerBoardBlobStore::new(
            store.storage_arc(),
            store.crypto().clone(),
            config.max_board_blob_bytes,
        ));
        Ok(Self {
            config,
            store,
            pickup_store,
            blob_store,
            identity,
            endpoint_id_bytes,
            admin_lock: AsyncMutex::new(()),
            registry: RwLock::new(cached_reg),
            meta_cache: RwLock::new(HashMap::new()),
            replay_cache: Mutex::new(WakeReplayCache::new()),
            caller_windows: Mutex::new(HashMap::new()),
            sessions: RwLock::new(sessions),
            registry_notify: tokio::sync::Notify::new(),
        })
    }

    /// Replace the wake session manager (used when constructing `WakeCoordinator` with a
    /// back-reference to `Arc<ServerState>`).
    pub async fn set_session_manager(&self, sessions: Arc<dyn WakeSessionManager>) {
        *self.sessions.write().await = sessions;
    }

    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    pub fn store(&self) -> &Arc<BoardStore> {
        &self.store
    }

    pub fn pickup_store(&self) -> &Arc<PickupStore> {
        &self.pickup_store
    }

    pub fn board_blob_store(&self) -> &Arc<ServerBoardBlobStore> {
        &self.blob_store
    }

    pub fn identity(&self) -> &ServerIdentityV1 {
        &self.identity
    }

    pub fn endpoint_id_bytes(&self) -> [u8; 32] {
        self.endpoint_id_bytes
    }

    pub fn registry_notify(&self) -> &tokio::sync::Notify {
        &self.registry_notify
    }

    /// Snapshot all currently enrolled boards (used by `--always-on` supervisor).
    pub async fn enrolled_boards(&self) -> Vec<([u8; 32], EnrolledBoard)> {
        let reg = self.registry.read().await;
        reg.registry
            .boards
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect()
    }

    /// Update the warm in-memory metadata cache after a wake commit.
    pub async fn update_cached_meta(&self, topic: [u8; 32], meta: BoardMetaV1, etag: String) {
        self.meta_cache
            .write()
            .await
            .insert(topic, CachedMeta { meta, etag });
    }

    /// Read a board's metadata from warm cache, or load and verify it from storage.
    pub async fn load_or_cached_meta(
        &self,
        board: &BoardSecret,
    ) -> Result<(BoardMetaV1, String), BundleError> {
        let topic = board.topic();
        if let Some(hit) = self.meta_cache.read().await.get(&topic).cloned() {
            return Ok((hit.meta, hit.etag));
        }
        let (meta, etag) = self.store.load_meta(board).await?;
        self.meta_cache.write().await.insert(
            topic,
            CachedMeta {
                meta: meta.clone(),
                etag: etag.clone(),
            },
        );
        Ok((meta, etag))
    }

    fn check_and_record_caller_cooldown(
        &self,
        topic: [u8; 32],
        caller: CallerKey,
        now_ms: u64,
        cooldown_ms: u64,
        record: bool,
    ) -> Option<u64> {
        let mut guard = self.caller_windows.lock().expect("caller_windows mutex");
        let max_ttl_ms = self
            .config
            .cooldown_restricted_secs
            .max(self.config.cooldown_member_secs)
            .saturating_mul(1000);
        if let Some(&last_ms) = guard.get(&(topic, caller)) {
            let elapsed = now_ms.saturating_sub(last_ms);
            if elapsed < cooldown_ms {
                let remaining_ms = cooldown_ms - elapsed;
                return Some(remaining_ms.div_ceil(1000).max(1));
            }
        }
        if record {
            if guard.len() >= CALLER_WINDOW_MAX_ENTRIES {
                guard.retain(|_, &mut ts| now_ms.saturating_sub(ts) < max_ttl_ms);
            }
            if guard.len() < CALLER_WINDOW_MAX_ENTRIES || guard.contains_key(&(topic, caller)) {
                guard.insert((topic, caller), now_ms);
            }
        }
        None
    }
}

async fn load_registry_from_store(store: &BoardStore) -> Result<CachedRegistry, BundleError> {
    match store.storage().get(REGISTRY_KEY, MAX_REGISTRY_COMPRESSED).await {
        Ok(obj) => {
            let registry: BoardRegistryV1 =
                store
                    .crypto()
                    .open(REGISTRY_KEY, &obj.bytes, MAX_REGISTRY_DECODED)?;
            if registry.format != FORMAT_V1 {
                return Err(BundleError::Invalid(format!(
                    "unsupported registry format {}",
                    registry.format
                )));
            }
            Ok(CachedRegistry {
                registry,
                etag: Some(obj.etag),
            })
        }
        Err(StorageError::NotFound) => Ok(CachedRegistry {
            registry: BoardRegistryV1::default(),
            etag: None,
        }),
        Err(e) => Err(BundleError::from(e)),
    }
}

/// Build the `axum::Router` for the board server.
pub fn router(state: Arc<ServerState>) -> Router {
    let admin_enroll = post(handle_enroll_board)
        .options(handle_admin_options)
        .layer(DefaultBodyLimit::max(ADMIN_BODY_LIMIT))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            add_admin_cors_headers,
        ));
    let admin_delete = delete(handle_delete_board)
        .options(handle_admin_options)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            add_admin_cors_headers,
        ));
    let wake_route = post(handle_wake)
        .options(handle_wake_options)
        .layer(DefaultBodyLimit::max(WAKE_BODY_LIMIT))
        .layer(axum::middleware::map_response(add_public_cors_headers));
    let info_route = get(handle_info).layer(axum::middleware::map_response(add_public_cors_headers));

    let pickup_blob_route = put(handle_stage_pickup_blob_chunk)
        .layer(DefaultBodyLimit::max(MAX_PICKUP_CHUNK_CIPHERTEXT_BYTES))
        .get(handle_get_pickup_blob_chunk)
        .layer(axum::middleware::map_response(add_pickup_security_headers));
    let pickup_item_route = put(handle_commit_pickup)
        .layer(DefaultBodyLimit::max(state.config.max_pickup_envelope_bytes))
        .delete(handle_revoke_pickup)
        .layer(axum::middleware::map_response(add_pickup_security_headers));
    let pickup_claim_route = post(handle_claim_pickup)
        .layer(DefaultBodyLimit::max(1024))
        .layer(axum::middleware::map_response(add_pickup_security_headers));
    let pickup_complete_route = post(handle_complete_pickup_lease)
        .layer(DefaultBodyLimit::max(1024))
        .layer(axum::middleware::map_response(add_pickup_security_headers));

    Router::new()
        .route("/healthz", get(handle_healthz))
        .route("/info", info_route)
        .route("/admin/boards", admin_enroll)
        .route("/admin/boards/{topic_hex}", admin_delete)
        .route("/wake", wake_route)
        .route(
            "/v1/pickups/{pickup_id}/blobs/{blinded_blob_id}/{chunk_index}",
            pickup_blob_route,
        )
        .route("/v1/pickups/{pickup_id}", pickup_item_route)
        .route("/v1/pickups/{pickup_id}/claim", pickup_claim_route)
        .route("/v1/pickups/{pickup_id}/complete", pickup_complete_route)
        .with_state(state)
}

async fn add_pickup_security_headers(mut resp: Response) -> Response {
    let headers = resp.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

async fn add_public_cors_headers(mut resp: Response) -> Response {
    let headers = resp.headers_mut();
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, POST, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type"),
    );
    resp
}

async fn handle_admin_options(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
) -> Response {
    let allowed = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|origin| state.config.is_allowed_admin_origin(origin));
    if allowed {
        StatusCode::NO_CONTENT.into_response()
    } else {
        StatusCode::FORBIDDEN.into_response()
    }
}

async fn add_admin_cors_headers(
    State(state): State<Arc<ServerState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let allowed_origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .filter(|origin| state.config.is_allowed_admin_origin(origin))
        .and_then(|origin| HeaderValue::from_str(origin).ok());

    let mut resp = next.run(req).await;
    if let Some(origin_val) = allowed_origin {
        let headers = resp.headers_mut();
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin_val);
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("POST, DELETE, OPTIONS"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("Authorization, Content-Type"),
        );
        headers.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("600"),
        );
    }
    resp
}

async fn handle_healthz() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "ok\n",
    )
        .into_response()
}

#[derive(Serialize)]
struct InfoResponse {
    protocol_version: u32,
    endpoint_id: String,
    device_id: String,
    enc_pubkey: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    head_base_url: Option<String>,
    capabilities: Vec<&'static str>,
    max_pickup_ttl_secs: u64,
    max_pickup_blob_bytes: u64,
}

async fn handle_info(State(state): State<Arc<ServerState>>) -> Response {
    let body = InfoResponse {
        protocol_version: PROTOCOL_VERSION,
        endpoint_id: HEXLOWER.encode(&state.endpoint_id_bytes),
        device_id: HEXLOWER.encode(&state.identity.device_key().id()),
        enc_pubkey: HEXLOWER.encode(&state.identity.enc_key().public()),
        head_base_url: state.config.head_base_url.clone(),
        capabilities: vec!["wake", "blobs", "pickup-v1"],
        max_pickup_ttl_secs: state.config.max_pickup_ttl_secs,
        max_pickup_blob_bytes: state.config.max_pickup_blob_bytes,
    };
    (StatusCode::OK, Json(body)).into_response()
}

fn check_admin_auth(headers: &HeaderMap, config: &ServerConfig) -> bool {
    let Some(raw) = headers.get(header::AUTHORIZATION) else {
        return false;
    };
    let Ok(val) = raw.to_str() else {
        return false;
    };
    let Some(token) = val.strip_prefix("Bearer ") else {
        return false;
    };
    config.verify_admin_token(token)
}

fn check_deposit_auth(headers: &HeaderMap, config: &ServerConfig) -> bool {
    let Some(raw) = headers.get(header::AUTHORIZATION) else {
        return false;
    };
    let Ok(val) = raw.to_str() else {
        return false;
    };
    let Some(token) = val.strip_prefix("Bearer ") else {
        return false;
    };
    config.verify_deposit_token(token)
}

#[derive(Deserialize)]
struct EnrollBoardRequest {
    ticket: String,
    claimed: bool,
    #[serde(default)]
    trust_entries: Option<Vec<TrustEntry>>,
    #[serde(default)]
    seed_device_id: Option<String>,
}

#[derive(Serialize)]
struct EnrollBoardResponse {
    topic: String,
    head_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    head_url: Option<String>,
}

fn error_json(status: StatusCode, msg: &'static str) -> Response {
    (status, Json(serde_json::json!({ "error": msg }))).into_response()
}

fn decode_hex_array<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != N * 2 {
        return None;
    }
    let bytes = HEXLOWER.decode(s.as_bytes()).ok()?;
    bytes.try_into().ok()
}

async fn handle_enroll_board(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<EnrollBoardRequest>,
) -> Response {
    if !check_admin_auth(&headers, &state.config) {
        return error_json(StatusCode::UNAUTHORIZED, "unauthorized");
    }

    let decoded = match ticket::decode(&req.ticket) {
        Ok(t) => t,
        Err(_) => return error_json(StatusCode::BAD_REQUEST, "invalid ticket"),
    };
    let board = decoded.board;
    let topic = board.topic();
    let topic_hex = HEXLOWER.encode(&topic);

    let seed_device_id = match &req.seed_device_id {
        Some(hex) => match decode_hex_array::<32>(hex) {
            Some(id) => Some(id),
            None => return error_json(StatusCode::BAD_REQUEST, "invalid seed_device_id"),
        },
        None => None,
    };

    let trust_entries = req.trust_entries.unwrap_or_default();
    if req.claimed && trust_entries.is_empty() {
        return error_json(
            StatusCode::BAD_REQUEST,
            "claimed board requires verified initial trust_entries",
        );
    }

    let verified_trust = match verify_trust_log(&board, &trust_entries, state.config.allow_dev_urls)
    {
        Ok(log) => log,
        Err(_) => return error_json(StatusCode::BAD_REQUEST, "invalid trust_entries"),
    };
    if req.claimed {
        let has_admin = verified_trust
            .devices()
            .iter()
            .any(|(_, role)| *role == Role::Admin);
        if verified_trust.founder().is_none() || !has_admin {
            return error_json(
                StatusCode::BAD_REQUEST,
                "claimed board trust_entries must establish a founder and admin",
            );
        }
    }

    let _guard = state.admin_lock.lock().await;

    let mut current = state.registry.read().await.clone();
    let already_enrolled = if let Some(existing) = current.registry.boards.get(&topic) {
        if existing.board != board {
            return error_json(StatusCode::CONFLICT, "topic conflict");
        }
        true
    } else {
        false
    };

    if !already_enrolled {
        let now_ms = current_time_ms();
        let enrolled = EnrolledBoard {
            board,
            host_addr: decoded.host,
            enrolled_ms: now_ms,
        };

        let mut saved = false;
        for attempt in 0..=MAX_COMMIT_RETRIES {
            if let Some(existing) = current.registry.boards.get(&topic) {
                if existing.board != board {
                    return error_json(StatusCode::CONFLICT, "topic conflict");
                }
                saved = true;
                break;
            }
            if current.registry.boards.len() >= state.config.max_boards {
                return error_json(StatusCode::TOO_MANY_REQUESTS, "board limit reached");
            }

            let mut next = current.registry.clone();
            next.format = FORMAT_V1;
            next.boards.insert(topic, enrolled.clone());

            let sealed = match state.store.crypto().seal(
                REGISTRY_KEY,
                &next,
                MAX_REGISTRY_DECODED,
                MAX_REGISTRY_COMPRESSED,
            ) {
                Ok(b) => b,
                Err(_) => return error_json(StatusCode::INTERNAL_SERVER_ERROR, "storage error"),
            };

            let put_res = match &current.etag {
                Some(etag) => {
                    state
                        .store
                        .storage()
                        .put_if_match(REGISTRY_KEY, sealed, etag)
                        .await
                }
                None => state.store.storage().put_if_absent(REGISTRY_KEY, sealed).await,
            };
            match put_res {
                Ok(new_etag) => {
                    current = CachedRegistry {
                        registry: next,
                        etag: Some(new_etag),
                    };
                    *state.registry.write().await = current.clone();
                    saved = true;
                    break;
                }
                Err(StorageError::PreconditionFailed) if attempt < MAX_COMMIT_RETRIES => {
                    match load_registry_from_store(&state.store).await {
                        Ok(refreshed) => current = refreshed,
                        Err(_) => {
                            return error_json(StatusCode::INTERNAL_SERVER_ERROR, "storage error")
                        }
                    }
                }
                Err(_) => return error_json(StatusCode::INTERNAL_SERVER_ERROR, "storage error"),
            }
        }
        if !saved {
            return error_json(StatusCode::INTERNAL_SERVER_ERROR, "storage conflict");
        }
    }

    // Ensure initial `meta/<topic_hex>.rpm` exists (idempotent: keep existing meta if present).
    let mkey = meta_key(&topic);
    let initial_meta = BoardMetaV1 {
        format: FORMAT_V1,
        topic,
        meta_gen: 1,
        min_bundle_gen: 0,
        claimed: req.claimed,
        auth_caught_up: false,
        seed_device_id,
        last_member_wake_ms: 0,
        last_link_wake_ms: 0,
        trust: trust_entries,
    };
    let sealed_meta = match state.store.crypto().seal(
        &mkey,
        &initial_meta,
        MAX_META_DECODED,
        MAX_META_COMPRESSED,
    ) {
        Ok(b) => b,
        Err(_) => return error_json(StatusCode::INTERNAL_SERVER_ERROR, "storage error"),
    };
    match state
        .store
        .storage()
        .put_if_absent(&mkey, sealed_meta)
        .await
    {
        Ok(meta_etag) => {
            state
                .update_cached_meta(topic, initial_meta, meta_etag)
                .await;
        }
        Err(StorageError::PreconditionFailed) => {
            if let Ok((existing_meta, existing_etag)) = state.store.load_meta(&board).await {
                state
                    .update_cached_meta(topic, existing_meta, existing_etag)
                    .await;
            }
        }
        Err(_) => return error_json(StatusCode::INTERNAL_SERVER_ERROR, "storage error"),
    }

    let head_id = head_id_hex(&board);
    let head_url = state.config.head_url_for(&head_id);
    eprintln!("[server] enrolled board {}", &topic_hex[..8]);
    state.registry_notify.notify_waiters();
    (
        StatusCode::OK,
        Json(EnrollBoardResponse {
            topic: topic_hex,
            head_id,
            head_url,
        }),
    )
        .into_response()
}

async fn handle_delete_board(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(topic_hex): Path<String>,
) -> Response {
    if !check_admin_auth(&headers, &state.config) {
        return error_json(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(topic) = decode_hex_array::<32>(&topic_hex) else {
        return error_json(StatusCode::BAD_REQUEST, "invalid topic");
    };

    let _guard = state.admin_lock.lock().await;

    let mut current = state.registry.read().await.clone();
    let mut removed_board: Option<EnrolledBoard> = None;

    for attempt in 0..=MAX_COMMIT_RETRIES {
        let mut next = current.registry.clone();
        if let Some(removed) = next.boards.remove(&topic) {
            removed_board = Some(removed);
            next.format = FORMAT_V1;
            let sealed = match state.store.crypto().seal(
                REGISTRY_KEY,
                &next,
                MAX_REGISTRY_DECODED,
                MAX_REGISTRY_COMPRESSED,
            ) {
                Ok(b) => b,
                Err(_) => return error_json(StatusCode::INTERNAL_SERVER_ERROR, "storage error"),
            };
            let put_res = match &current.etag {
                Some(etag) => {
                    state
                        .store
                        .storage()
                        .put_if_match(REGISTRY_KEY, sealed, etag)
                        .await
                }
                None => state.store.storage().put_if_absent(REGISTRY_KEY, sealed).await,
            };
            match put_res {
                Ok(new_etag) => {
                    current = CachedRegistry {
                        registry: next,
                        etag: Some(new_etag),
                    };
                    *state.registry.write().await = current;
                    break;
                }
                Err(StorageError::PreconditionFailed) if attempt < MAX_COMMIT_RETRIES => {
                    match load_registry_from_store(&state.store).await {
                        Ok(refreshed) => current = refreshed,
                        Err(_) => {
                            return error_json(StatusCode::INTERNAL_SERVER_ERROR, "storage error")
                        }
                    }
                }
                Err(_) => return error_json(StatusCode::INTERNAL_SERVER_ERROR, "storage error"),
            }
        } else {
            break;
        }
    }

    // Cancel any active wake session, evict caches, and delete persisted objects.
    let sessions = state.sessions.read().await.clone();
    sessions.cancel_board(&topic).await;
    state.meta_cache.write().await.remove(&topic);
    state.store.clear_watermark(&topic);

    let mut keys = vec![meta_key(&topic), bundle_key(&topic)];
    if let Some(enrolled) = removed_board {
        keys.push(head_key(&enrolled.board));
    }
    for key in keys {
        match state.store.storage().delete(&key).await {
            Ok(()) | Err(StorageError::NotFound) => {}
            Err(_) => return error_json(StatusCode::INTERNAL_SERVER_ERROR, "storage error"),
        }
    }
    if state.blob_store.delete_board_blobs(&topic).await.is_err() {
        return error_json(StatusCode::INTERNAL_SERVER_ERROR, "storage error");
    }

    eprintln!("[server] removed board {}", &topic_hex[..8]);
    state.registry_notify.notify_waiters();
    StatusCode::NO_CONTENT.into_response()
}

async fn handle_wake_options() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Deserialize)]
struct WakeRequestJson {
    topic: String,
    ts: u64,
    nonce: String,
    peer_addr: String,
    reason: String,
    auth: WakeAuthJson,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum WakeAuthJson {
    Device { device_id: String, sig: String },
    Link { mac: String },
}

fn wake_unauthorized() -> Response {
    error_json(StatusCode::UNAUTHORIZED, "unauthorized")
}

fn wake_rate_limited(retry_after_secs: u64) -> Response {
    let mut resp = error_json(StatusCode::TOO_MANY_REQUESTS, "rate limited");
    if let Ok(val) = HeaderValue::from_str(&retry_after_secs.max(1).to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, val);
    }
    resp
}

async fn handle_wake(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<WakeRequestJson>,
) -> Response {
    let Some(topic) = decode_hex_array::<32>(&req.topic) else {
        return wake_unauthorized();
    };
    let Some(nonce) = decode_hex_array::<16>(&req.nonce) else {
        return wake_unauthorized();
    };
    let Some(reason) = WakeReason::parse(&req.reason) else {
        return wake_unauthorized();
    };
    let Ok(peer_addr_bytes) = BASE64URL_NOPAD.decode(req.peer_addr.as_bytes()) else {
        return wake_unauthorized();
    };
    let Ok((peer_addr, rest)) = postcard::take_from_bytes::<EndpointAddr>(&peer_addr_bytes) else {
        return wake_unauthorized();
    };
    if !rest.is_empty() {
        return wake_unauthorized();
    }

    // 1. Lookup topic in cached `server/boards.enc` (zero storage I/O on unknown topic).
    let enrolled = {
        let reg = state.registry.read().await;
        match reg.registry.boards.get(&topic) {
            Some(b) => b.clone(),
            None => return wake_unauthorized(),
        }
    };

    // 2. Check timestamp skew and in-memory replay cache before cryptographic verification.
    let now_ms = current_time_ms();
    let now_secs = now_ms / 1000;
    if !within_clock_skew(now_secs, req.ts) {
        return wake_unauthorized();
    }
    {
        let cache = state.replay_cache.lock().expect("replay_cache mutex");
        if cache.contains(topic, nonce, now_secs) {
            return wake_unauthorized();
        }
    }

    // 3. Verify cryptographic proof (the nonce is recorded in the replay cache only
    //    after step 4 authorization succeeds, below).
    let verified_device: Option<DeviceId> = match req.auth {
        WakeAuthJson::Device { device_id, sig } => {
            let Some(dev_id) = decode_hex_array::<32>(&device_id) else {
                return wake_unauthorized();
            };
            let Some(sig_bytes) = decode_hex_array::<64>(&sig) else {
                return wake_unauthorized();
            };
            let auth = WakeAuth::Device {
                device_id: dev_id,
                sig: sig_bytes.to_vec(),
            };
            let Some(verified) = verify_wake_device(
                &auth,
                &topic,
                &state.endpoint_id_bytes,
                req.ts,
                &nonce,
                &peer_addr_bytes,
                reason,
            ) else {
                return wake_unauthorized();
            };
            Some(verified)
        }
        WakeAuthJson::Link { mac } => {
            let Some(mac_bytes) = decode_hex_array::<32>(&mac) else {
                return wake_unauthorized();
            };
            let auth = WakeAuth::Link { mac: mac_bytes };
            if !verify_wake_link(
                &enrolled.board,
                &auth,
                &topic,
                &state.endpoint_id_bytes,
                req.ts,
                &nonce,
                &peer_addr_bytes,
                reason,
            ) {
                return wake_unauthorized();
            }
            None
        }
    };

    // 4. Load/read cached `meta/<topic_hex>.rpm` (re-verifying `trust` on cold load) and
    //    enforce pre-seed gate + post-seed authorization.
    let (meta, meta_etag) = match state.load_or_cached_meta(&enrolled.board).await {
        Ok(m) => m,
        Err(BundleError::Storage(StorageError::NotFound)) => return wake_unauthorized(),
        Err(_) => return error_json(StatusCode::INTERNAL_SERVER_ERROR, "metadata error"),
    };
    let trust = match verify_trust_log(&enrolled.board, &meta.trust, state.config.allow_dev_urls) {
        Ok(t) => t,
        Err(_) => return error_json(StatusCode::INTERNAL_SERVER_ERROR, "metadata error"),
    };

    if !meta.auth_caught_up {
        // Pre-seed window: reject all "link" wakes; allow "device" only from Admin in
        // `meta.trust` (claimed) or `meta.seed_device_id` (unclaimed).
        let Some(dev_id) = verified_device else {
            return wake_unauthorized();
        };
        let allowed = if meta.claimed {
            trust.role(&dev_id) == Some(Role::Admin)
        } else {
            meta.seed_device_id == Some(dev_id) || trust.role(&dev_id) == Some(Role::Admin)
        };
        if !allowed {
            return wake_unauthorized();
        }
    } else if let Some(dev_id) = verified_device {
        if !trust.is_authorized(&dev_id) {
            return wake_unauthorized();
        }
    }

    // Only record the nonce in the replay cache once step 4 authorization has
    // succeeded, so an unauthorized caller (e.g. a revoked device replaying an
    // enrolled topic) cannot burn slots in the fail-closed cache and DoS /wake
    // for legitimately authorized callers.
    {
        let mut cache = state.replay_cache.lock().expect("replay_cache mutex");
        if !cache.insert(topic, nonce, now_secs) {
            return wake_unauthorized();
        }
    }

    // 5. Compute caller class and enforce persisted cooldown + per-caller window + concurrency cap.
    let board_is_restricted = effective_board_is_restricted(meta.claimed, &trust);
    let caller_is_member = verified_device.is_some();
    let member_cd_ms = state.config.cooldown_member_secs.saturating_mul(1000);
    let restricted_cd_ms = state.config.cooldown_restricted_secs.saturating_mul(1000);

    let (caller_key, caller_cd_ms, board_cd_ms, persisted_last_ms) = match verified_device {
        Some(dev_id) => (
            CallerKey::Device(dev_id),
            member_cd_ms,
            member_cd_ms,
            meta.last_member_wake_ms,
        ),
        None => {
            let ep_bytes = *peer_addr.id.as_bytes();
            if board_is_restricted {
                (
                    CallerKey::Endpoint(ep_bytes),
                    restricted_cd_ms,
                    restricted_cd_ms,
                    meta.last_link_wake_ms,
                )
            } else {
                let caller_cd = if reason == WakeReason::Invite {
                    restricted_cd_ms
                } else {
                    member_cd_ms
                };
                (
                    CallerKey::Endpoint(ep_bytes),
                    caller_cd,
                    member_cd_ms,
                    meta.last_link_wake_ms,
                )
            }
        }
    };

    let sessions = state.sessions.read().await.clone();
    let session_active = sessions.is_active(&topic).await;

    // When no wake session is currently active for `topic`, enforce persisted per-board cooldown.
    if !session_active && persisted_last_ms > 0 {
        let elapsed = now_ms.saturating_sub(persisted_last_ms);
        if elapsed < board_cd_ms {
            let retry_after = (board_cd_ms - elapsed).div_ceil(1000).max(1);
            return wake_rate_limited(retry_after);
        }
    }

    // Always enforce per-caller rate limit window (without recording yet until session admission succeeds).
    if let Some(retry_after) =
        state.check_and_record_caller_cooldown(topic, caller_key, now_ms, caller_cd_ms, false)
    {
        return wake_rate_limited(retry_after);
    }

    let admitted = AdmittedWake {
        topic,
        enrolled,
        meta,
        meta_etag,
        peer_addr,
        reason,
        caller_is_member,
        caller_device_id: verified_device,
        now_ms,
    };

    let body = match sessions.attach_or_start(admitted).await {
        Ok(body) => body,
        Err(
            WakeDispatchError::TooManySessions
            | WakeDispatchError::TooManyCallers
            | WakeDispatchError::SessionClosing,
        ) => {
            return wake_rate_limited(RETRY_AFTER_CONCURRENCY_SECS);
        }
        Err(WakeDispatchError::Internal(_)) => {
            return error_json(StatusCode::INTERNAL_SERVER_ERROR, "wake failed");
        }
    };

    // Record caller timestamp now that the wake was admitted.
    let _ = state.check_and_record_caller_cooldown(topic, caller_key, now_ms, caller_cd_ms, true);

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-ndjson")
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-accel-buffering", "no")
        .body(body)
        .unwrap_or_else(|_| error_json(StatusCode::INTERNAL_SERVER_ERROR, "response error"))
}

fn effective_board_is_restricted(claimed: bool, trust: &TrustLog) -> bool {
    if !claimed && trust.founder().is_none() {
        return false;
    }
    match trust.access() {
        Some(AccessMode::LinkEditor) | Some(AccessMode::LinkViewer) => false,
        Some(AccessMode::Restricted) | None => true,
    }
}

pub(crate) fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Serialize, Deserialize)]
struct PickupCommitMetaHeader {
    expires_at_ms: u64,
    #[serde(default)]
    max_uses: Option<u32>,
    claim_token_hash: String,
    revoke_token_hash: String,
    #[serde(default)]
    blobs: Vec<PickupBlobDescriptor>,
}

fn parse_hex_header_32(headers: &HeaderMap, name: &str) -> Option<[u8; 32]> {
    let raw = headers.get(name)?.to_str().ok()?.trim();
    decode_hex_array::<32>(raw)
}

fn pickup_error_response(err: PickupStoreError) -> Response {
    match err {
        PickupStoreError::BadRequest(_) => error_json(StatusCode::BAD_REQUEST, "invalid pickup request"),
        PickupStoreError::Unauthorized => error_json(StatusCode::UNAUTHORIZED, "unauthorized"),
        PickupStoreError::NotFound => error_json(StatusCode::NOT_FOUND, "not found"),
        PickupStoreError::Conflict(_) => error_json(StatusCode::CONFLICT, "conflict"),
        PickupStoreError::Gone(_) => error_json(StatusCode::GONE, "gone"),
        PickupStoreError::PayloadTooLarge(_) => {
            error_json(StatusCode::PAYLOAD_TOO_LARGE, "payload too large")
        }
        PickupStoreError::TooManyRequests(_) => {
            error_json(StatusCode::TOO_MANY_REQUESTS, "too many requests")
        }
        PickupStoreError::Internal(_) => {
            error_json(StatusCode::INTERNAL_SERVER_ERROR, "storage error")
        }
    }
}

async fn handle_stage_pickup_blob_chunk(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path((pickup_id, blinded_blob_id, chunk_index)): Path<(String, String, u32)>,
    body: Bytes,
) -> Response {
    if !check_deposit_auth(&headers, &state.config) {
        return error_json(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match state
        .pickup_store
        .stage_blob_chunk(&pickup_id, &blinded_blob_id, chunk_index, body.to_vec())
        .await
    {
        Ok(()) => StatusCode::CREATED.into_response(),
        Err(e) => pickup_error_response(e),
    }
}

async fn handle_commit_pickup(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(pickup_id): Path<String>,
    body: Bytes,
) -> Response {
    if !check_deposit_auth(&headers, &state.config) {
        return error_json(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    let Some(raw_meta_hdr) = headers
        .get("x-riftpipe-pickup-meta")
        .and_then(|v| v.to_str().ok())
    else {
        return error_json(StatusCode::BAD_REQUEST, "missing pickup metadata header");
    };
    let Ok(meta_bytes) = BASE64URL_NOPAD.decode(raw_meta_hdr.trim().as_bytes()) else {
        return error_json(StatusCode::BAD_REQUEST, "invalid pickup metadata encoding");
    };
    let Ok(meta) = serde_json::from_slice::<PickupCommitMetaHeader>(&meta_bytes) else {
        return error_json(StatusCode::BAD_REQUEST, "invalid pickup metadata JSON");
    };
    let Some(claim_token_hash) = decode_hex_array::<32>(&meta.claim_token_hash) else {
        return error_json(StatusCode::BAD_REQUEST, "invalid claim_token_hash");
    };
    let Some(revoke_token_hash) = decode_hex_array::<32>(&meta.revoke_token_hash) else {
        return error_json(StatusCode::BAD_REQUEST, "invalid revoke_token_hash");
    };

    let input = CommitPickupInput {
        pickup_id_hex: pickup_id,
        claim_token_hash,
        revoke_token_hash,
        expires_at_ms: meta.expires_at_ms,
        max_uses: meta.max_uses,
        envelope_ciphertext: body.to_vec(),
        blobs: meta.blobs,
    };
    match state.pickup_store.commit_pickup(input, current_time_ms()).await {
        Ok(()) => StatusCode::CREATED.into_response(),
        Err(e) => pickup_error_response(e),
    }
}

async fn handle_claim_pickup(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(pickup_id): Path<String>,
) -> Response {
    // Uniform 404 on missing/malformed or wrong claim token so existence/state is never leaked.
    let Some(claim_token) = parse_hex_header_32(&headers, "x-riftpipe-claim-token") else {
        return error_json(StatusCode::NOT_FOUND, "not found");
    };
    match state
        .pickup_store
        .claim_pickup(&pickup_id, &claim_token, current_time_ms())
        .await
    {
        Ok(mut claimed) => {
            let mut resp = Response::new(Body::from(std::mem::take(
                &mut claimed.envelope_ciphertext,
            )));
            *resp.status_mut() = StatusCode::OK;
            let h = resp.headers_mut();
            h.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
            let rem_val = match claimed.remaining_uses {
                Some(n) => n.to_string(),
                None => "unlimited".to_string(),
            };
            if let Ok(v) = HeaderValue::from_str(&rem_val) {
                h.insert(HeaderName::from_static("x-riftpipe-remaining-uses"), v);
            }
            if let Ok(v) = HeaderValue::from_str(&claimed.expires_at_ms.to_string()) {
                h.insert(HeaderName::from_static("x-riftpipe-expires-at-ms"), v);
            }
            if let Some(lease) = claimed.lease_token {
                let lease_hex = HEXLOWER.encode(&lease);
                if let Ok(v) = HeaderValue::from_str(&lease_hex) {
                    h.insert(HeaderName::from_static("x-riftpipe-blob-lease"), v);
                }
            }
            resp
        }
        Err(e) => pickup_error_response(e),
    }
}

async fn handle_get_pickup_blob_chunk(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path((pickup_id, blinded_blob_id, chunk_index)): Path<(String, String, u32)>,
) -> Response {
    let Some(lease_token) = parse_hex_header_32(&headers, "x-riftpipe-blob-lease") else {
        return error_json(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    match state
        .pickup_store
        .get_blob_chunk(
            &pickup_id,
            &blinded_blob_id,
            chunk_index,
            &lease_token,
            current_time_ms(),
        )
        .await
    {
        Ok(bytes) => {
            let mut resp = Response::new(Body::from(bytes));
            *resp.status_mut() = StatusCode::OK;
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/octet-stream"),
            );
            resp
        }
        Err(e) => pickup_error_response(e),
    }
}

async fn handle_complete_pickup_lease(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(pickup_id): Path<String>,
) -> Response {
    let Some(lease_token) = parse_hex_header_32(&headers, "x-riftpipe-blob-lease") else {
        return error_json(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    match state
        .pickup_store
        .complete_lease(&pickup_id, &lease_token, current_time_ms())
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => pickup_error_response(e),
    }
}

async fn handle_revoke_pickup(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(pickup_id): Path<String>,
) -> Response {
    let is_admin = check_admin_auth(&headers, &state.config);
    let revoke_secret = parse_hex_header_32(&headers, "x-riftpipe-revoke-token");
    if !is_admin && revoke_secret.is_none() {
        return error_json(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    match state
        .pickup_store
        .revoke_pickup(&pickup_id, revoke_secret.as_ref(), is_admin)
        .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => pickup_error_response(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use riftpipe_core::security::identity::DeviceKey;
    use riftpipe_core::network::wake::{mac_wake_link, sign_wake_device};

    use crate::server::bundle::StorageCrypto;
    use crate::server::storage::LocalDirStorage;

    const TEST_ADMIN_TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let n: u64 = rand::random();
        let p = std::env::temp_dir().join(format!("riftpipe-http-{tag}-{n:x}"));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    struct RecordingWakeManager {
        calls: AtomicUsize,
        active: AtomicBool,
        fail_with: Mutex<Option<WakeDispatchError>>,
    }

    impl RecordingWakeManager {
        fn new() -> Self {
            Self {
                calls: AtomicUsize::new(0),
                active: AtomicBool::new(false),
                fail_with: Mutex::new(None),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl WakeSessionManager for RecordingWakeManager {
        async fn is_active(&self, _topic: &[u8; 32]) -> bool {
            self.active.load(Ordering::SeqCst)
        }

        async fn attach_or_start(&self, _wake: AdmittedWake) -> Result<Body, WakeDispatchError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(err) = self.fail_with.lock().unwrap().clone() {
                return Err(err);
            }
            let chunks = vec![Ok::<_, std::io::Error>(bytes::Bytes::from_static(
                b"{\"status\":\"waking\"}\n",
            ))];
            Ok(Body::from_stream(stream::iter(chunks)))
        }

        async fn cancel_board(&self, _topic: &[u8; 32]) {}
    }

    async fn spawn_test_server(
        dir: &std::path::Path,
        mut config: ServerConfig,
        sessions: Arc<dyn WakeSessionManager>,
    ) -> (String, Arc<ServerState>, tokio::task::JoinHandle<()>) {
        config.allow_dev_urls = true;
        spawn_test_server_raw(dir, config, sessions).await
    }

    async fn spawn_test_server_raw(
        dir: &std::path::Path,
        config: ServerConfig,
        sessions: Arc<dyn WakeSessionManager>,
    ) -> (String, Arc<ServerState>, tokio::task::JoinHandle<()>) {
        let storage: Arc<dyn crate::server::storage::Storage> =
            Arc::new(LocalDirStorage::new(dir).unwrap());
        let crypto = StorageCrypto::new([0x5a; 32], None);
        let store =
            Arc::new(BoardStore::new(storage, crypto).with_allow_dev_urls(config.allow_dev_urls));
        let (identity, _) =
            crate::server::bundle::load_or_create_identity(store.storage(), store.crypto())
                .await
                .unwrap();
        let state = Arc::new(
            ServerState::new(config, store, identity, sessions)
                .await
                .unwrap(),
        );
        let app = router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), state, handle)
    }

    fn make_peer_addr() -> (EndpointAddr, Vec<u8>, String) {
        let sk = iroh::SecretKey::from_bytes(&rand::random());
        let addr = EndpointAddr::new(sk.public());
        let bytes = postcard::to_allocvec(&addr).unwrap();
        let b64 = BASE64URL_NOPAD.encode(&bytes);
        (addr, bytes, b64)
    }

    fn make_wake_json(
        topic: [u8; 32],
        ts: u64,
        nonce: [u8; 16],
        peer_addr_b64: &str,
        reason: WakeReason,
        auth: WakeAuth,
    ) -> serde_json::Value {
        let auth_json = match auth {
            WakeAuth::Device { device_id, sig } => serde_json::json!({
                "type": "device",
                "device_id": HEXLOWER.encode(&device_id),
                "sig": HEXLOWER.encode(&sig),
            }),
            WakeAuth::Link { mac } => serde_json::json!({
                "type": "link",
                "mac": HEXLOWER.encode(&mac),
            }),
        };
        serde_json::json!({
            "topic": HEXLOWER.encode(&topic),
            "ts": ts,
            "nonce": HEXLOWER.encode(&nonce),
            "peer_addr": peer_addr_b64,
            "reason": reason.as_str(),
            "auth": auth_json,
        })
    }

    #[tokio::test]
    async fn healthz_and_info_and_cors() {
        let d = temp_dir("healthz-info");
        let mut cfg = ServerConfig::new(TEST_ADMIN_TOKEN.to_string()).unwrap();
        cfg.head_base_url = Some("http://127.0.0.1:9000/heads".to_string());
        let (base, state, handle) = spawn_test_server(&d, cfg, Arc::new(StubWakeManager)).await;
        let client = reqwest::Client::new();

        // /healthz: 200 ok\n and NO CORS headers
        let resp = client.get(format!("{base}/healthz")).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        assert!(resp.headers().get("access-control-allow-origin").is_none());
        assert_eq!(resp.text().await.unwrap(), "ok\n");

        // /info: 200 JSON + wildcard CORS
        let resp = client.get(format!("{base}/info")).send().await.unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(
            resp.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );
        let info: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(info["protocol_version"], PROTOCOL_VERSION);
        assert_eq!(
            info["endpoint_id"],
            HEXLOWER.encode(&state.endpoint_id_bytes())
        );
        assert_eq!(
            info["device_id"],
            HEXLOWER.encode(&state.identity().device_key().id())
        );
        assert_eq!(
            info["enc_pubkey"],
            HEXLOWER.encode(&state.identity().enc_key().public())
        );
        assert_eq!(info["head_base_url"], "http://127.0.0.1:9000/heads");

        // OPTIONS /wake preflight
        let resp = client
            .request(reqwest::Method::OPTIONS, format!("{base}/wake"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 204);
        assert_eq!(
            resp.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );
        assert_eq!(
            resp.headers()
                .get("access-control-allow-methods")
                .and_then(|v| v.to_str().ok()),
            Some("GET, POST, OPTIONS")
        );

        handle.abort();
        std::fs::remove_dir_all(&d).ok();
    }

    #[tokio::test]
    async fn admin_token_validation_and_enroll_lifecycle() {
        assert!(ServerConfig::new("too-short".to_string()).is_err());

        let d = temp_dir("admin-enroll");
        let mut cfg = ServerConfig::new(TEST_ADMIN_TOKEN.to_string()).unwrap();
        cfg.max_boards = 1;
        cfg.head_base_url = Some("http://127.0.0.1:9000/heads".to_string());
        let (base, state, handle) = spawn_test_server(&d, cfg, Arc::new(StubWakeManager)).await;
        let client = reqwest::Client::new();

        let founder = DeviceKey::from_seed(&[0x11; 32]);
        let board = BoardSecret::CreatorBound {
            nonce: [0x22; 32],
            creator: founder.id(),
        };
        let topic = board.topic();
        let topic_hex = HEXLOWER.encode(&topic);
        let (_, host_bytes, _) = make_peer_addr();
        let ticket_str = ticket::encode(&board, &host_bytes, &[]).unwrap();
        let genesis = founder.bound_genesis(&topic, None);

        // Unauthenticated admin request -> 401 and NO wildcard CORS
        let resp = client
            .post(format!("{base}/admin/boards"))
            .json(&serde_json::json!({ "ticket": ticket_str, "claimed": true, "trust_entries": [&genesis] }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
        assert!(resp.headers().get("access-control-allow-origin").is_none());

        // Wrong token -> 401
        let resp = client
            .post(format!("{base}/admin/boards"))
            .header("Authorization", "Bearer wrong-token-wrong-token-wrong-token!!")
            .json(&serde_json::json!({ "ticket": ticket_str, "claimed": true, "trust_entries": [&genesis] }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);

        // Claimed board without trust_entries -> 400
        let resp = client
            .post(format!("{base}/admin/boards"))
            .header("Authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
            .json(&serde_json::json!({ "ticket": ticket_str, "claimed": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);

        // Valid claimed enrollment -> 200
        let resp = client
            .post(format!("{base}/admin/boards"))
            .header("Authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
            .json(&serde_json::json!({
                "ticket": ticket_str,
                "claimed": true,
                "trust_entries": [&genesis],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert!(resp.headers().get("access-control-allow-origin").is_none());
        let body: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(body["topic"], topic_hex);
        let expected_head = head_id_hex(&board);
        assert_eq!(body["head_id"], expected_head);
        assert_eq!(
            body["head_url"],
            format!("http://127.0.0.1:9000/heads/{expected_head}")
        );

        // Idempotent repeat enrollment -> 200 even at MAX_BOARDS=1
        let resp = client
            .post(format!("{base}/admin/boards"))
            .header("Authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
            .json(&serde_json::json!({
                "ticket": ticket_str,
                "claimed": true,
                "trust_entries": [&genesis],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        // 2nd distinct board hits MAX_BOARDS=1 -> 429
        let board2 = BoardSecret::Legacy([0x33; 32]);
        let ticket2 = ticket::encode(&board2, &host_bytes, &[]).unwrap();
        let resp = client
            .post(format!("{base}/admin/boards"))
            .header("Authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
            .json(&serde_json::json!({
                "ticket": ticket2,
                "claimed": false,
                "seed_device_id": HEXLOWER.encode(&founder.id()),
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 429);

        // DELETE board -> 204 and clears meta, allowing board2 to enroll
        let resp = client
            .delete(format!("{base}/admin/boards/{topic_hex}"))
            .header("Authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 204);
        assert!(state.store().load_meta(&board).await.is_err());

        let resp = client
            .post(format!("{base}/admin/boards"))
            .header("Authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
            .json(&serde_json::json!({
                "ticket": ticket2,
                "claimed": false,
                "seed_device_id": HEXLOWER.encode(&founder.id()),
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        handle.abort();
        std::fs::remove_dir_all(&d).ok();
    }

    #[tokio::test]
    async fn wake_auth_replay_and_preseed_gate() {
        let d = temp_dir("wake-auth");
        let cfg = ServerConfig::new(TEST_ADMIN_TOKEN.to_string()).unwrap();
        let mgr = Arc::new(RecordingWakeManager::new());
        let (base, state, handle) = spawn_test_server(&d, cfg, mgr.clone()).await;
        let client = reqwest::Client::new();

        let founder = DeviceKey::from_seed(&[0x41; 32]);
        let member = DeviceKey::from_seed(&[0x42; 32]);
        let intruder = DeviceKey::from_seed(&[0x43; 32]);
        let board = BoardSecret::CreatorBound {
            nonce: [0x44; 32],
            creator: founder.id(),
        };
        let topic = board.topic();
        let (_, host_bytes, _) = make_peer_addr();
        let ticket_str = ticket::encode(&board, &host_bytes, &[]).unwrap();
        let genesis = founder.bound_genesis(&topic, None);
        let grant_member = founder.grant(member.id(), Role::Member, [1; 16]);

        let resp = client
            .post(format!("{base}/admin/boards"))
            .header("Authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
            .json(&serde_json::json!({
                "ticket": ticket_str,
                "claimed": true,
                "trust_entries": [&genesis, &grant_member],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        let srv_ep = state.endpoint_id_bytes();
        let now_secs = current_time_ms() / 1000;
        let (_, peer_bytes, peer_b64) = make_peer_addr();

        // Unknown topic -> 401 + CORS
        let unknown_topic = [0x99; 32];
        let auth = sign_wake_device(
            &founder,
            &unknown_topic,
            &srv_ep,
            now_secs,
            [1; 16],
            &peer_bytes,
            WakeReason::Catchup,
        );
        let r = client
            .post(format!("{base}/wake"))
            .json(&make_wake_json(
                unknown_topic,
                now_secs,
                [1; 16],
                &peer_b64,
                WakeReason::Catchup,
                auth,
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401);
        assert_eq!(
            r.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );

        // Skewed timestamp -> 401
        let old_ts = now_secs.saturating_sub(120);
        let auth = sign_wake_device(
            &founder,
            &topic,
            &srv_ep,
            old_ts,
            [2; 16],
            &peer_bytes,
            WakeReason::Catchup,
        );
        let r = client
            .post(format!("{base}/wake"))
            .json(&make_wake_json(
                topic,
                old_ts,
                [2; 16],
                &peer_b64,
                WakeReason::Catchup,
                auth,
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401);

        // Bad MAC -> 401
        let bad_mac = WakeAuth::Link { mac: [0xaa; 32] };
        let r = client
            .post(format!("{base}/wake"))
            .json(&make_wake_json(
                topic,
                now_secs,
                [3; 16],
                &peer_b64,
                WakeReason::Catchup,
                bad_mac,
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401);

        // Pre-seed link wake (even with valid MAC) -> 401
        let link_auth = mac_wake_link(
            &board,
            &topic,
            &srv_ep,
            now_secs,
            &[4; 16],
            &peer_bytes,
            WakeReason::Catchup,
        );
        let r = client
            .post(format!("{base}/wake"))
            .json(&make_wake_json(
                topic,
                now_secs,
                [4; 16],
                &peer_b64,
                WakeReason::Catchup,
                link_auth,
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401);

        // Pre-seed non-admin member device wake -> 401
        let member_auth = sign_wake_device(
            &member,
            &topic,
            &srv_ep,
            now_secs,
            [5; 16],
            &peer_bytes,
            WakeReason::Catchup,
        );
        let r = client
            .post(format!("{base}/wake"))
            .json(&make_wake_json(
                topic,
                now_secs,
                [5; 16],
                &peer_b64,
                WakeReason::Catchup,
                member_auth,
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401);

        // Unauthorized intruder device wake -> 401
        let intr_auth = sign_wake_device(
            &intruder,
            &topic,
            &srv_ep,
            now_secs,
            [6; 16],
            &peer_bytes,
            WakeReason::Catchup,
        );
        let r = client
            .post(format!("{base}/wake"))
            .json(&make_wake_json(
                topic,
                now_secs,
                [6; 16],
                &peer_b64,
                WakeReason::Catchup,
                intr_auth,
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401);
        assert_eq!(mgr.calls(), 0);
        // Card-4 finding 2 (P1): a caller who passes crypto verification (step 3) but
        // fails step-4 authorization must never occupy a replay-cache slot, so a
        // flood of such requests (distinct nonces, revoked/unauthorized devices)
        // cannot DoS the fail-closed cache for legitimately authorized callers.
        assert!(
            !state.replay_cache.lock().unwrap().contains(topic, [6; 16], now_secs),
            "an unauthorized caller's nonce must not be cached"
        );

        // Pre-seed Admin device wake -> 200 NDJSON
        let admin_auth = sign_wake_device(
            &founder,
            &topic,
            &srv_ep,
            now_secs,
            [7; 16],
            &peer_bytes,
            WakeReason::Catchup,
        );
        let req_body = make_wake_json(
            topic,
            now_secs,
            [7; 16],
            &peer_b64,
            WakeReason::Catchup,
            admin_auth,
        );
        let r = client
            .post(format!("{base}/wake"))
            .json(&req_body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(
            r.headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("application/x-ndjson")
        );
        assert_eq!(r.text().await.unwrap(), "{\"status\":\"waking\"}\n");
        assert_eq!(mgr.calls(), 1);

        // Exact replay of same (topic, nonce) -> 401
        let r = client
            .post(format!("{base}/wake"))
            .json(&req_body)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401);
        assert_eq!(mgr.calls(), 1);

        handle.abort();
        std::fs::remove_dir_all(&d).ok();
    }

    #[tokio::test]
    async fn wake_persisted_cooldown_and_concurrency_caps_return_429_before_200() {
        let d = temp_dir("wake-429");
        let cfg = ServerConfig::new(TEST_ADMIN_TOKEN.to_string()).unwrap();
        let mgr = Arc::new(RecordingWakeManager::new());
        let (base, state, handle) = spawn_test_server(&d, cfg.clone(), mgr.clone()).await;
        let client = reqwest::Client::new();

        let founder = DeviceKey::from_seed(&[0x51; 32]);
        let member = DeviceKey::from_seed(&[0x52; 32]);
        let board = BoardSecret::CreatorBound {
            nonce: [0x53; 32],
            creator: founder.id(),
        };
        let topic = board.topic();
        let (_, host_bytes, _) = make_peer_addr();
        let ticket_str = ticket::encode(&board, &host_bytes, &[]).unwrap();
        let genesis = founder.bound_genesis(&topic, None);
        let grant_member = founder.grant(member.id(), Role::Member, [2; 16]);

        let resp = client
            .post(format!("{base}/admin/boards"))
            .header("Authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
            .json(&serde_json::json!({
                "ticket": ticket_str,
                "claimed": true,
                "trust_entries": [&genesis, &grant_member],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        // Persist `auth_caught_up = true` and recent `last_link_wake_ms` + `last_member_wake_ms`
        // directly to storage, then spin up a brand-new server instance against the same DATA_DIR!
        let (mut meta, meta_etag) = state.store().load_meta(&board).await.unwrap();
        let now_ms = current_time_ms();
        meta.auth_caught_up = true;
        meta.last_link_wake_ms = now_ms.saturating_sub(10_000); // 10s ago -> still inside 300s Restricted cooldown
        meta.last_member_wake_ms = now_ms.saturating_sub(5_000); // 5s ago -> still inside 30s member cooldown
        let srv_dk = state.identity().device_key();
        state
            .store()
            .commit_state(&board, &srv_dk, meta, Some(meta_etag), None, false, now_ms)
            .await
            .unwrap();
        handle.abort();

        // Cold restart against same DATA_DIR: persisted cooldowns must return 429 before 200!
        let mgr2 = Arc::new(RecordingWakeManager::new());
        let (base2, state2, handle2) = spawn_test_server(&d, cfg, mgr2.clone()).await;
        let srv_ep = state2.endpoint_id_bytes();
        let now_secs = current_time_ms() / 1000;
        let (_, peer_bytes, peer_b64) = make_peer_addr();

        // Link wake on Restricted board -> 429 with Retry-After > 200s
        let link_auth = mac_wake_link(
            &board,
            &topic,
            &srv_ep,
            now_secs,
            &[10; 16],
            &peer_bytes,
            WakeReason::Catchup,
        );
        let r = client
            .post(format!("{base2}/wake"))
            .json(&make_wake_json(
                topic,
                now_secs,
                [10; 16],
                &peer_b64,
                WakeReason::Catchup,
                link_auth,
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 429);
        let retry_after: u64 = r
            .headers()
            .get("retry-after")
            .unwrap()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(retry_after >= 250, "expected ~290s retry_after, got {retry_after}");
        assert_eq!(mgr2.calls(), 0);

        // Member wake while session is NOT active -> 429 with Retry-After ~25s
        let mem_auth = sign_wake_device(
            &member,
            &topic,
            &srv_ep,
            now_secs,
            [11; 16],
            &peer_bytes,
            WakeReason::Edit,
        );
        let r = client
            .post(format!("{base2}/wake"))
            .json(&make_wake_json(
                topic,
                now_secs,
                [11; 16],
                &peer_b64,
                WakeReason::Edit,
                mem_auth,
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 429);
        assert_eq!(mgr2.calls(), 0);

        // When a session IS active for the board, a valid caller coalesces past per-board cooldown!
        mgr2.active.store(true, Ordering::SeqCst);
        let mem_auth2 = sign_wake_device(
            &member,
            &topic,
            &srv_ep,
            now_secs,
            [12; 16],
            &peer_bytes,
            WakeReason::Edit,
        );
        let r = client
            .post(format!("{base2}/wake"))
            .json(&make_wake_json(
                topic,
                now_secs,
                [12; 16],
                &peer_b64,
                WakeReason::Edit,
                mem_auth2,
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(mgr2.calls(), 1);

        // Global concurrency cap -> 429 Retry-After: 15
        *mgr2.fail_with.lock().unwrap() = Some(WakeDispatchError::TooManySessions);
        let admin_auth = sign_wake_device(
            &founder,
            &topic,
            &srv_ep,
            now_secs,
            [13; 16],
            &peer_bytes,
            WakeReason::Edit,
        );
        let r = client
            .post(format!("{base2}/wake"))
            .json(&make_wake_json(
                topic,
                now_secs,
                [13; 16],
                &peer_b64,
                WakeReason::Edit,
                admin_auth,
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 429);
        assert_eq!(
            r.headers().get("retry-after").and_then(|v| v.to_str().ok()),
            Some("15")
        );

        handle2.abort();
        std::fs::remove_dir_all(&d).ok();
    }

    #[tokio::test]
    async fn admin_cors_exact_origin_allowlist_and_no_wildcard() {
        let d = temp_dir("admin-cors");
        let mut cfg = ServerConfig::new(TEST_ADMIN_TOKEN.to_string()).unwrap();
        cfg.admin_cors_origins = vec!["https://riftboard.example.com".to_string()];
        cfg.allow_dev_urls = false;
        let (base, _state, handle) =
            spawn_test_server_raw(&d, cfg, Arc::new(StubWakeManager)).await;
        let client = reqwest::Client::new();

        // Allowlisted origin gets exact ACAO + Vary: Origin + Authorization header on preflight
        let resp = client
            .request(reqwest::Method::OPTIONS, format!("{base}/admin/boards"))
            .header("Origin", "https://riftboard.example.com")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 204);
        assert_eq!(
            resp.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("https://riftboard.example.com")
        );
        assert_eq!(
            resp.headers().get("vary").and_then(|v| v.to_str().ok()),
            Some("Origin")
        );
        assert_eq!(
            resp.headers()
                .get("access-control-allow-headers")
                .and_then(|v| v.to_str().ok()),
            Some("Authorization, Content-Type")
        );

        // Unlisted origin (including loopback when allow_dev_urls=false) gets 403 and NO CORS header
        for bad_origin in ["https://evil.example.com", "http://127.0.0.1:8141"] {
            let resp = client
                .request(reqwest::Method::OPTIONS, format!("{base}/admin/boards"))
                .header("Origin", bad_origin)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 403);
            assert!(resp.headers().get("access-control-allow-origin").is_none());
        }

        // POST /admin/boards with unlisted origin returns 401 and NO CORS header
        let resp = client
            .post(format!("{base}/admin/boards"))
            .header("Origin", "https://evil.example.com")
            .json(&serde_json::json!({ "ticket": "bad", "claimed": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
        assert!(resp.headers().get("access-control-allow-origin").is_none());

        handle.abort();

        // When allow_dev_urls=true, loopback http:// origins are allowed on /admin/*
        let mut dev_cfg = ServerConfig::new(TEST_ADMIN_TOKEN.to_string()).unwrap();
        dev_cfg.allow_dev_urls = true;
        let (dev_base, _dev_state, dev_handle) =
            spawn_test_server(&d, dev_cfg, Arc::new(StubWakeManager)).await;
        let resp = client
            .request(
                reqwest::Method::OPTIONS,
                format!("{dev_base}/admin/boards/{}", "aa".repeat(32)),
            )
            .header("Origin", "http://127.0.0.1:8145")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 204);
        assert_eq!(
            resp.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("http://127.0.0.1:8145")
        );
        dev_handle.abort();
        std::fs::remove_dir_all(&d).ok();
    }

    #[tokio::test]
    async fn pending_joiner_request_access_wake_uses_link_auth_not_device_401() {
        let d = temp_dir("pending-joiner-wake");
        let cfg = ServerConfig::new(TEST_ADMIN_TOKEN.to_string()).unwrap();
        let (base, state, handle) =
            spawn_test_server(&d, cfg, Arc::new(StubWakeManager)).await;
        let client = reqwest::Client::new();

        let founder = DeviceKey::from_seed(&[41; 32]);
        let pending = DeviceKey::from_seed(&[42; 32]);
        let board = BoardSecret::CreatorBound { nonce: [0x43; 32], creator: founder.id() };
        let topic = board.topic();
        let (_, host_bytes, _) = make_peer_addr();
        let ticket_str = ticket::encode(&board, &host_bytes, &[]).unwrap();
        let genesis = founder.bound_genesis(&topic, None);

        let resp = client
            .post(format!("{base}/admin/boards"))
            .header("Authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
            .json(&serde_json::json!({
                "ticket": ticket_str,
                "claimed": true,
                "trust_entries": [&genesis],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);

        let srv_ep = state.endpoint_id_bytes();
        let now_secs = current_time_ms() / 1000;
        let (_, peer_bytes, _) = make_peer_addr();

        // Admin seed wake sets auth_caught_up = true on the server.
        let active = riftpipe_core::network::wake::ActiveServer {
            wake_url: format!("{base}/wake"),
            head_base_url: None,
            endpoint_id: srv_ep,
            device_id: Some(state.identity.device_key().id()),
            trusted: true,
        };
        let seed_req = riftpipe_core::network::wake::build_wake_request(
            &active,
            &board,
            Some(&founder),
            &peer_bytes,
            WakeReason::Edit,
            now_secs,
            [1; 16],
        );
        let r = client
            .post(format!("{base}/wake"))
            .json(&seed_req)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        // StubWakeManager does not run the wake loop; flip auth_caught_up to simulate post-seed state.
        let (mut meta, meta_etag) = state.load_or_cached_meta(&board).await.unwrap();
        meta.auth_caught_up = true;
        state.update_cached_meta(topic, meta, meta_etag).await;

        let mut trust = riftpipe_core::security::identity::TrustLog::new();
        trust.set_board(riftpipe_core::security::identity::BoardBinding::from_secret(&board));
        assert!(trust.apply(genesis));

        // Pending joiner sees active.trusted == true, yet is not in TrustLog:
        // helper must select link auth, because device auth gets 401.
        assert!(!riftpipe_core::network::wake::should_use_device_wake_auth(
            &active,
            &trust,
            &pending.id(),
        ));
        let bad_dev_req = riftpipe_core::network::wake::build_wake_request(
            &active,
            &board,
            Some(&pending),
            &peer_bytes,
            WakeReason::Invite,
            now_secs,
            [2; 16],
        );
        let r_bad = client
            .post(format!("{base}/wake"))
            .json(&bad_dev_req)
            .send()
            .await
            .unwrap();
        assert_eq!(r_bad.status(), 401);

        let link_req = riftpipe_core::network::wake::build_wake_request(
            &active,
            &board,
            None,
            &peer_bytes,
            WakeReason::Invite,
            now_secs,
            [3; 16],
        );
        let r_ok = client
            .post(format!("{base}/wake"))
            .json(&link_req)
            .send()
            .await
            .unwrap();
        assert_eq!(r_ok.status(), 200);

        handle.abort();
        std::fs::remove_dir_all(&d).ok();
    }

    fn pickup_meta_header(
        claim_token: &[u8; 32],
        revoke_token: &[u8; 32],
        expires_at_ms: u64,
        max_uses: Option<u32>,
        blobs: Vec<crate::server::pickup::PickupBlobDescriptor>,
    ) -> String {
        let meta = PickupCommitMetaHeader {
            expires_at_ms,
            max_uses,
            claim_token_hash: HEXLOWER
                .encode(&riftpipe_core::security::pickup::claim_token_hash(claim_token)),
            revoke_token_hash: HEXLOWER
                .encode(&riftpipe_core::security::pickup::revoke_token_hash(revoke_token)),
            blobs,
        };
        BASE64URL_NOPAD.encode(&serde_json::to_vec(&meta).unwrap())
    }

    fn test_config(token: &str) -> ServerConfig {
        ServerConfig::new(token.to_string()).unwrap()
    }

    #[tokio::test]
    async fn pickup_atomic_max_uses_race() {
        let d = temp_dir("pickup-race");
        let sessions = Arc::new(RecordingWakeManager::new());
        let (base, _state, handle) =
            spawn_test_server(&d, test_config(TEST_ADMIN_TOKEN), sessions).await;
        let client = reqwest::Client::new();

        // /info advertises pickup-v1, blobs, wake capabilities.
        let info: riftpipe_core::network::wake::ServerInfo = client
            .get(format!("{base}/info"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(info.capabilities.iter().any(|c| c == "pickup-v1"));
        assert!(info.capabilities.iter().any(|c| c == "blobs"));
        assert!(info.capabilities.iter().any(|c| c == "wake"));
        assert!(info.max_pickup_ttl_secs.is_some());
        assert!(info.max_pickup_blob_bytes.is_some());

        let pickup_id = HEXLOWER.encode(&[0x71; 32]);
        let claim_token = [0x81; 32];
        let revoke_token = [0x91; 32];
        let expires_at_ms = current_time_ms() + 60_000;
        let meta_hdr = pickup_meta_header(&claim_token, &revoke_token, expires_at_ms, Some(1), vec![]);

        let put_resp = client
            .put(format!("{base}/v1/pickups/{pickup_id}"))
            .header("authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
            .header("x-riftpipe-pickup-meta", meta_hdr)
            .body(b"secret-envelope-ciphertext".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(put_resp.status(), 201);
        assert_eq!(
            put_resp.headers().get("cache-control").and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            put_resp
                .headers()
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );

        let claim_hex = HEXLOWER.encode(&claim_token);
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let c = client.clone();
            let url = format!("{base}/v1/pickups/{pickup_id}/claim");
            let tok = claim_hex.clone();
            tasks.push(tokio::spawn(async move {
                let r = c
                    .post(url)
                    .header("x-riftpipe-claim-token", tok)
                    .send()
                    .await
                    .unwrap();
                let status = r.status().as_u16();
                let body = r.bytes().await.unwrap().to_vec();
                (status, body)
            }));
        }

        let mut ok_count = 0usize;
        let mut gone_count = 0usize;
        for t in tasks {
            let (status, body) = t.await.unwrap();
            match status {
                200 => {
                    ok_count += 1;
                    assert_eq!(body, b"secret-envelope-ciphertext");
                }
                410 => gone_count += 1,
                other => panic!("unexpected status {other}"),
            }
        }
        assert_eq!(ok_count, 1, "exactly one concurrent claim must succeed");
        assert_eq!(gone_count, 7, "all other 7 concurrent claims must get 410 Gone");

        handle.abort();
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn pickup_blob_lease_lifecycle() {
        let d = temp_dir("pickup-lease");
        let sessions = Arc::new(RecordingWakeManager::new());
        let (base, _state, handle) =
            spawn_test_server(&d, test_config(TEST_ADMIN_TOKEN), sessions).await;
        let client = reqwest::Client::new();

        let pickup_id = HEXLOWER.encode(&[0x72; 32]);
        let blob_id = HEXLOWER.encode(&[0xa2; 32]);
        let claim_token = [0x82; 32];
        let revoke_token = [0x92; 32];
        let expires_at_ms = current_time_ms() + 60_000;

        // Stage 4 blob chunks.
        let chunks: Vec<Vec<u8>> = (0..4u32)
            .map(|i| format!("encrypted-chunk-payload-{i}").into_bytes())
            .collect();
        for (i, data) in chunks.iter().enumerate() {
            let r = client
                .put(format!("{base}/v1/pickups/{pickup_id}/blobs/{blob_id}/{i}"))
                .header("authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
                .body(data.clone())
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 201);
        }

        let total_bytes: u64 = chunks.iter().map(|c| c.len() as u64).sum();
        let meta_hdr = pickup_meta_header(
            &claim_token,
            &revoke_token,
            expires_at_ms,
            Some(1),
            vec![crate::server::pickup::PickupBlobDescriptor {
                blinded_blob_id_hex: blob_id.clone(),
                chunk_count: 4,
                total_ciphertext_bytes: total_bytes,
            }],
        );
        let put_resp = client
            .put(format!("{base}/v1/pickups/{pickup_id}"))
            .header("authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
            .header("x-riftpipe-pickup-meta", meta_hdr)
            .body(b"envelope-with-blobs".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(put_resp.status(), 201);

        // Claim #1 succeeds and returns a blob lease.
        let claim_hex = HEXLOWER.encode(&claim_token);
        let claim1 = client
            .post(format!("{base}/v1/pickups/{pickup_id}/claim"))
            .header("x-riftpipe-claim-token", &claim_hex)
            .send()
            .await
            .unwrap();
        assert_eq!(claim1.status(), 200);
        let lease_hex = claim1
            .headers()
            .get("x-riftpipe-blob-lease")
            .expect("blob lease header")
            .to_str()
            .unwrap()
            .to_string();
        assert_eq!(
            claim1
                .headers()
                .get("x-riftpipe-remaining-uses")
                .and_then(|v| v.to_str().ok()),
            Some("0")
        );
        assert_eq!(claim1.bytes().await.unwrap().as_ref(), b"envelope-with-blobs");

        // Claim #2 immediately gets 410 Gone.
        let claim2 = client
            .post(format!("{base}/v1/pickups/{pickup_id}/claim"))
            .header("x-riftpipe-claim-token", &claim_hex)
            .send()
            .await
            .unwrap();
        assert_eq!(claim2.status(), 410);

        // Missing or wrong lease gets 401.
        let r_missing = client
            .get(format!("{base}/v1/pickups/{pickup_id}/blobs/{blob_id}/0"))
            .send()
            .await
            .unwrap();
        assert_eq!(r_missing.status(), 401);
        let r_wrong = client
            .get(format!("{base}/v1/pickups/{pickup_id}/blobs/{blob_id}/0"))
            .header("x-riftpipe-blob-lease", HEXLOWER.encode(&[0xff; 32]))
            .send()
            .await
            .unwrap();
        assert_eq!(r_wrong.status(), 401);

        // Valid lease downloads all 4 chunks cleanly.
        for (i, expected) in chunks.iter().enumerate() {
            let r = client
                .get(format!("{base}/v1/pickups/{pickup_id}/blobs/{blob_id}/{i}"))
                .header("x-riftpipe-blob-lease", &lease_hex)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 200);
            assert_eq!(r.bytes().await.unwrap().as_ref(), expected.as_slice());
        }

        // POST /complete returns 204 and deletes all pickup objects immediately.
        let done = client
            .post(format!("{base}/v1/pickups/{pickup_id}/complete"))
            .header("x-riftpipe-blob-lease", &lease_hex)
            .send()
            .await
            .unwrap();
        assert_eq!(done.status(), 204);

        let pickup_dir = d.join("pickups").join(&pickup_id);
        assert!(!pickup_dir.join("meta.enc").exists());
        assert!(!pickup_dir.join("envelope.enc").exists());
        for i in 0..4 {
            assert!(!pickup_dir.join("blobs").join(&blob_id).join(format!("{i}.bin")).exists());
        }

        handle.abort();
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn pickup_wrong_claim_token_no_oracle() {
        let d = temp_dir("pickup-oracle");
        let sessions = Arc::new(RecordingWakeManager::new());
        let (base, state, handle) =
            spawn_test_server(&d, test_config(TEST_ADMIN_TOKEN), sessions).await;
        let client = reqwest::Client::new();

        let wrong_hex = HEXLOWER.encode(&[0xee; 32]);
        let now_ms = current_time_ms();

        // 1. Live pickup.
        let live_id = HEXLOWER.encode(&[0x73; 32]);
        let claim_tok = [0x83; 32];
        let revoke_tok = [0x93; 32];
        let meta_hdr = pickup_meta_header(&claim_tok, &revoke_tok, now_ms + 60_000, Some(2), vec![]);
        let r = client
            .put(format!("{base}/v1/pickups/{live_id}"))
            .header("authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
            .header("x-riftpipe-pickup-meta", meta_hdr)
            .body(b"live-env".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 201);

        let r_live_wrong = client
            .post(format!("{base}/v1/pickups/{live_id}/claim"))
            .header("x-riftpipe-claim-token", &wrong_hex)
            .send()
            .await
            .unwrap();
        assert_eq!(r_live_wrong.status(), 404);

        // 2. Expired pickup (committed via PickupStore with an already-past expires_at_ms relative to wall clock).
        let exp_id = HEXLOWER.encode(&[0x74; 32]);
        state
            .pickup_store()
            .commit_pickup(
                crate::server::pickup::CommitPickupInput {
                    pickup_id_hex: exp_id.clone(),
                    claim_token_hash: riftpipe_core::security::pickup::claim_token_hash(&claim_tok),
                    revoke_token_hash: riftpipe_core::security::pickup::revoke_token_hash(&revoke_tok),
                    expires_at_ms: now_ms.saturating_sub(1_000),
                    max_uses: Some(1),
                    envelope_ciphertext: b"expired-env".to_vec(),
                    blobs: vec![],
                },
                now_ms.saturating_sub(10_000),
            )
            .await
            .unwrap();

        let r_exp_wrong = client
            .post(format!("{base}/v1/pickups/{exp_id}/claim"))
            .header("x-riftpipe-claim-token", &wrong_hex)
            .send()
            .await
            .unwrap();
        assert_eq!(r_exp_wrong.status(), 404);

        // 3. Exhausted pickup (max_uses=1 with a blob so meta.enc stays alive while leased).
        let exh_id = HEXLOWER.encode(&[0x75; 32]);
        let blob_id = HEXLOWER.encode(&[0xa5; 32]);
        let _ = client
            .put(format!("{base}/v1/pickups/{exh_id}/blobs/{blob_id}/0"))
            .header("authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
            .body(b"blob-0".to_vec())
            .send()
            .await
            .unwrap();
        let exh_meta = pickup_meta_header(
            &claim_tok,
            &revoke_tok,
            now_ms + 60_000,
            Some(1),
            vec![crate::server::pickup::PickupBlobDescriptor {
                blinded_blob_id_hex: blob_id,
                chunk_count: 1,
                total_ciphertext_bytes: 6,
            }],
        );
        let r = client
            .put(format!("{base}/v1/pickups/{exh_id}"))
            .header("authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
            .header("x-riftpipe-pickup-meta", exh_meta)
            .body(b"exh-env".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 201);
        // Consume the single use.
        let r_ok = client
            .post(format!("{base}/v1/pickups/{exh_id}/claim"))
            .header("x-riftpipe-claim-token", HEXLOWER.encode(&claim_tok))
            .send()
            .await
            .unwrap();
        assert_eq!(r_ok.status(), 200);
        // Wrong token on exhausted pickup must still return 404 (not 410).
        let r_exh_wrong = client
            .post(format!("{base}/v1/pickups/{exh_id}/claim"))
            .header("x-riftpipe-claim-token", &wrong_hex)
            .send()
            .await
            .unwrap();
        assert_eq!(r_exh_wrong.status(), 404);

        handle.abort();
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn pickup_revoke_capability_and_admin() {
        let d = temp_dir("pickup-revoke");
        let sessions = Arc::new(RecordingWakeManager::new());
        let (base, _state, handle) =
            spawn_test_server(&d, test_config(TEST_ADMIN_TOKEN), sessions).await;
        let client = reqwest::Client::new();
        let now_ms = current_time_ms();

        // Pickup 1: revoked via revoke capability token (no admin token).
        let pid1 = HEXLOWER.encode(&[0x76; 32]);
        let claim_tok = [0x86; 32];
        let revoke_tok = [0x96; 32];
        let meta1 = pickup_meta_header(&claim_tok, &revoke_tok, now_ms + 60_000, Some(2), vec![]);
        let r = client
            .put(format!("{base}/v1/pickups/{pid1}"))
            .header("authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
            .header("x-riftpipe-pickup-meta", meta1)
            .body(b"env-1".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 201);

        // Wrong revoke token -> 401.
        let r_bad = client
            .delete(format!("{base}/v1/pickups/{pid1}"))
            .header("x-riftpipe-revoke-token", HEXLOWER.encode(&[0x00; 32]))
            .send()
            .await
            .unwrap();
        assert_eq!(r_bad.status(), 401);

        // Valid revoke token -> 204 without admin auth.
        let r_ok = client
            .delete(format!("{base}/v1/pickups/{pid1}"))
            .header("x-riftpipe-revoke-token", HEXLOWER.encode(&revoke_tok))
            .send()
            .await
            .unwrap();
        assert_eq!(r_ok.status(), 204);

        // Claiming revoked pickup now returns 404.
        let r_gone = client
            .post(format!("{base}/v1/pickups/{pid1}/claim"))
            .header("x-riftpipe-claim-token", HEXLOWER.encode(&claim_tok))
            .send()
            .await
            .unwrap();
        assert_eq!(r_gone.status(), 404);

        // Pickup 2: revoked via admin bearer token.
        let pid2 = HEXLOWER.encode(&[0x77; 32]);
        let meta2 = pickup_meta_header(&claim_tok, &revoke_tok, now_ms + 60_000, Some(2), vec![]);
        let r = client
            .put(format!("{base}/v1/pickups/{pid2}"))
            .header("authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
            .header("x-riftpipe-pickup-meta", meta2)
            .body(b"env-2".to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 201);

        let r_admin = client
            .delete(format!("{base}/v1/pickups/{pid2}"))
            .header("authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r_admin.status(), 204);

        handle.abort();
        let _ = std::fs::remove_dir_all(&d);
    }

    #[tokio::test]
    async fn viewer_and_drop_wake_enforcement_and_admin_endpoints_reject_non_admin() {
        let d = temp_dir("viewer-drop-wake");
        let cfg = ServerConfig::new(TEST_ADMIN_TOKEN.to_string()).unwrap();
        let mgr = Arc::new(RecordingWakeManager::new());
        let (base, state, handle) = spawn_test_server(&d, cfg, mgr.clone()).await;
        let client = reqwest::Client::new();

        let founder = DeviceKey::from_seed(&[0x61; 32]);
        let viewer = DeviceKey::from_seed(&[0x62; 32]);
        let dropper = DeviceKey::from_seed(&[0x63; 32]);
        let stranger = DeviceKey::from_seed(&[0x64; 32]);
        let board = BoardSecret::CreatorBound {
            nonce: [0x65; 32],
            creator: founder.id(),
        };
        let topic = board.topic();
        let (_, host_bytes, _) = make_peer_addr();
        let ticket_str = ticket::encode(&board, &host_bytes, &[]).unwrap();
        let genesis = founder.bound_genesis(&topic, None);
        let grant_viewer = founder.grant(viewer.id(), Role::Viewer, [1; 16]);
        let grant_drop = founder.grant_drop(dropper.id(), "drop-aabbccdd/".to_string(), [2; 16]);

        // Admin endpoint rejects missing/wrong bearer token (Viewer/Drop cannot call Admin endpoints).
        let r_unauth = client
            .post(format!("{base}/admin/boards"))
            .json(&serde_json::json!({
                "ticket": ticket_str,
                "claimed": true,
                "trust_entries": [&genesis, &grant_viewer, &grant_drop],
            }))
            .send()
            .await
            .unwrap();
        assert!(
            r_unauth.status() == StatusCode::UNAUTHORIZED
                || r_unauth.status() == StatusCode::FORBIDDEN
        );

        // Enroll claimed board with Viewer + Drop trust entries.
        let r_enroll = client
            .post(format!("{base}/admin/boards"))
            .header("Authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
            .json(&serde_json::json!({
                "ticket": ticket_str,
                "claimed": true,
                "trust_entries": [&genesis, &grant_viewer, &grant_drop],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(r_enroll.status(), 200);

        // Verify persisted metadata preserves GrantDrop alongside Viewer grant.
        let (mut meta, meta_etag) = state.store().load_meta(&board).await.unwrap();
        let persisted_trust = verify_trust_log(&board, &meta.trust, false).unwrap();
        assert_eq!(persisted_trust.role(&viewer.id()), Some(Role::Viewer));
        assert_eq!(persisted_trust.role(&dropper.id()), Some(Role::Drop));
        assert_eq!(persisted_trust.drop_prefix(&dropper.id()), Some("drop-aabbccdd/"));

        let srv_ep = state.endpoint_id_bytes();
        let now_secs = current_time_ms() / 1000;
        let (_, peer_bytes, peer_b64) = make_peer_addr();

        // Pre-seed window (`auth_caught_up = false`): Viewer and Drop wakes are rejected (401).
        for (idx, key) in [(10u8, &viewer), (11u8, &dropper)] {
            let auth = sign_wake_device(
                key,
                &topic,
                &srv_ep,
                now_secs,
                [idx; 16],
                &peer_bytes,
                WakeReason::Catchup,
            );
            let r = client
                .post(format!("{base}/wake"))
                .json(&make_wake_json(
                    topic,
                    now_secs,
                    [idx; 16],
                    &peer_b64,
                    WakeReason::Catchup,
                    auth,
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 401, "pre-seed wake must reject non-Admin");
        }

        // Mark `auth_caught_up = true` in both storage and the in-memory meta cache.
        let now_ms = current_time_ms();
        meta.auth_caught_up = true;
        let srv_dk = state.identity().device_key();
        let committed = state
            .store()
            .commit_state(&board, &srv_dk, meta, Some(meta_etag), None, false, now_ms)
            .await
            .unwrap();
        state
            .update_cached_meta(topic, committed.meta, committed.meta_etag)
            .await;
        // Post-catchup: Viewer can wake the pod (200).
        let viewer_auth = sign_wake_device(
            &viewer,
            &topic,
            &srv_ep,
            now_secs,
            [20; 16],
            &peer_bytes,
            WakeReason::Catchup,
        );
        let r_viewer = client
            .post(format!("{base}/wake"))
            .json(&make_wake_json(
                topic,
                now_secs,
                [20; 16],
                &peer_b64,
                WakeReason::Catchup,
                viewer_auth,
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r_viewer.status(), 200, "Viewer must be allowed to wake caught-up board");

        // Post-catchup: Drop peer can wake the pod (200) (coalesced while active).
        mgr.active.store(true, Ordering::SeqCst);
        let drop_auth = sign_wake_device(
            &dropper,
            &topic,
            &srv_ep,
            now_secs,
            [21; 16],
            &peer_bytes,
            WakeReason::Catchup,
        );
        let r_drop = client
            .post(format!("{base}/wake"))
            .json(&make_wake_json(
                topic,
                now_secs,
                [21; 16],
                &peer_b64,
                WakeReason::Catchup,
                drop_auth,
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r_drop.status(), 200, "Drop peer must be allowed to wake caught-up board");

        // Unknown stranger is still rejected (401).
        let stranger_auth = sign_wake_device(
            &stranger,
            &topic,
            &srv_ep,
            now_secs,
            [22; 16],
            &peer_bytes,
            WakeReason::Catchup,
        );
        let r_stranger = client
            .post(format!("{base}/wake"))
            .json(&make_wake_json(
                topic,
                now_secs,
                [22; 16],
                &peer_b64,
                WakeReason::Catchup,
                stranger_auth,
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r_stranger.status(), 401, "unknown device must be rejected");

        // Admin delete endpoint without admin bearer token is rejected.
        let r_del = client
            .delete(format!("{base}/admin/boards/{}", HEXLOWER.encode(&topic)))
            .send()
            .await
            .unwrap();
        assert!(
            r_del.status() == StatusCode::UNAUTHORIZED
                || r_del.status() == StatusCode::FORBIDDEN
        );

        handle.abort();
        let _ = std::fs::remove_dir_all(&d);
    }
}
