//! SSRF-safe HTTP client for zero-knowledge E2EE offline pickup deposit, claim, and revocation.
//!
//! Uses [`crate::sync::wake_client::build_safe_http_client`] (no redirects, DNS-rebinding
//! protection) and [`riftpipe_core::security::pickup`] for all cryptography and validation.
//! Large-file blobs are streamed chunk-by-chunk in O(chunk) memory and staged/verified in full
//! before any final files are materialized on disk.

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use reqwest::StatusCode;
use riftpipe_core::security::identity::{validate_server_url, DeviceId, DeviceKey};
use riftpipe_core::security::invite::{BoardId, InviteLink};
use riftpipe_core::security::pickup::{
    format_offline_invite_url, is_safe_pickup_path, open_pickup_blob_chunk, open_pickup_envelope,
    revoke_token_hash, seal_pickup_blob_chunk, seal_pickup_envelope, sign_pickup_envelope,
    PickupBlobEntry, PickupEnvelopeV1, PickupError, PickupKeys, PickupTargetKind,
    MAX_PICKUP_ENVELOPE_BYTES, PICKUP_ENVELOPE_VERSION, PICKUP_NONCE_LEN,
};
use riftpipe_core::sync::filter::PathFilter;
use riftpipe_core::sync::share_mode::ShareMode;
use serde::Serialize;
use zeroize::Zeroizing;

use crate::server::pickup::PickupBlobDescriptor;
use crate::sync::blob_store::{self, BlobStaging};
use crate::sync::layout::{ContentTarget, StateLayout};
use crate::sync::tree::{atomic_write, TreePeer};
use crate::sync::wake_client::{build_safe_http_client, fetch_server_info, WakeError};

const PICKUP_REQ_TIMEOUT: Duration = Duration::from_secs(60);
const PICKUP_COMPLETE_TIMEOUT: Duration = Duration::from_secs(10);
const PICKUP_AEAD_TAG_LEN: usize = 16;

/// Errors returned by offline pickup client operations.
#[derive(Debug)]
pub enum PickupClientError {
    InvalidServerUrl(String),
    UnsupportedServer(String),
    Unauthorized(String),
    NotFound,
    Gone(String),
    QuotaExceeded(String),
    Network(String),
    Crypto(PickupError),
    Io(String),
}

impl fmt::Display for PickupClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidServerUrl(u) => write!(f, "invalid or disallowed server URL: {u}"),
            Self::UnsupportedServer(msg) => write!(f, "server does not support offline pickup: {msg}"),
            Self::Unauthorized(msg) => write!(f, "server rejected pickup authentication: {msg}"),
            Self::NotFound => write!(f, "offline pickup not found on server"),
            Self::Gone(msg) => write!(f, "offline pickup is no longer available: {msg}"),
            Self::QuotaExceeded(msg) => write!(f, "server pickup quota exceeded: {msg}"),
            Self::Network(msg) => write!(f, "pickup network error: {msg}"),
            Self::Crypto(e) => write!(f, "pickup cryptographic error: {e}"),
            Self::Io(msg) => write!(f, "pickup I/O error: {msg}"),
        }
    }
}

impl std::error::Error for PickupClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Crypto(e) => Some(e),
            _ => None,
        }
    }
}

impl From<PickupError> for PickupClientError {
    fn from(err: PickupError) -> Self {
        match err {
            PickupError::InvalidServerUrl(u) => Self::InvalidServerUrl(u),
            other => Self::Crypto(other),
        }
    }
}

/// Options for depositing an offline E2EE pickup onto a `riftpipe server`.
pub struct DepositPickupOpts<'a> {
    pub server_url: &'a str,
    pub deposit_token: &'a str,
    pub allow_dev_urls: bool,
    pub invite: InviteLink,
    pub host_key: &'a DeviceKey,
    pub share_mode: ShareMode,
    pub share_name: Option<String>,
    pub target: &'a ContentTarget,
    pub path_filter: Option<&'a PathFilter>,
    pub large_file_threshold: u64,
    pub max_uses: Option<u32>,
    pub now_ms: u64,
}

/// Summary returned after successfully depositing an offline E2EE pickup.
pub struct DepositedPickup {
    pub pickup_id_hex: String,
    pub server_url: String,
    pub invite_url: String,
    pub expires_at_ms: u64,
    pub max_uses: Option<u32>,
    pub revoke_secret: Zeroizing<[u8; 32]>,
    pub file_count: usize,
    pub blob_count: usize,
    pub total_bytes: u64,
}

impl fmt::Debug for DepositedPickup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DepositedPickup")
            .field("pickup_id_hex", &self.pickup_id_hex)
            .field("server_url", &self.server_url)
            .field("invite_url", &"[REDACTED]")
            .field("expires_at_ms", &self.expires_at_ms)
            .field("max_uses", &self.max_uses)
            .field("revoke_secret", &"[REDACTED]")
            .field("file_count", &self.file_count)
            .field("blob_count", &self.blob_count)
            .field("total_bytes", &self.total_bytes)
            .finish()
    }
}

/// Summary returned after successfully claiming and materializing an offline E2EE pickup.
#[derive(Debug, Clone)]
pub struct ClaimedPickupSummary {
    pub pickup_id_hex: String,
    pub server_url: String,
    pub board_id: BoardId,
    pub share_mode: ShareMode,
    pub target_kind: PickupTargetKind,
    pub share_name: Option<String>,
    pub host_device_id: DeviceId,
    pub target_path: PathBuf,
    pub file_count: usize,
    pub blob_count: usize,
    pub total_bytes: u64,
    pub remaining_uses: Option<u32>,
    pub expires_at_ms: u64,
}

#[derive(Serialize)]
struct PickupCommitMetaHeader {
    expires_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_uses: Option<u32>,
    claim_token_hash: String,
    revoke_token_hash: String,
    blobs: Vec<PickupBlobDescriptor>,
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn map_wake_error(err: WakeError) -> PickupClientError {
    match err {
        WakeError::InvalidUrl(u) => PickupClientError::InvalidServerUrl(u),
        WakeError::Unauthorized => PickupClientError::Unauthorized(err.to_string()),
        WakeError::RateLimited { .. } => PickupClientError::QuotaExceeded(err.to_string()),
        WakeError::ServerError { status, .. } => {
            PickupClientError::Network(format!("server /info returned HTTP {status}"))
        }
        WakeError::Http(e) | WakeError::Protocol(e) => PickupClientError::Network(e),
    }
}

fn map_http_status(status: StatusCode, context: &str) -> PickupClientError {
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            PickupClientError::Unauthorized(format!("{context}: HTTP {}", status.as_u16()))
        }
        StatusCode::NOT_FOUND => PickupClientError::NotFound,
        StatusCode::GONE => {
            PickupClientError::Gone(format!("{context}: pickup expired or exhausted"))
        }
        StatusCode::PAYLOAD_TOO_LARGE | StatusCode::TOO_MANY_REQUESTS => {
            PickupClientError::QuotaExceeded(format!("{context}: HTTP {}", status.as_u16()))
        }
        other => PickupClientError::Network(format!("{context}: HTTP {}", other.as_u16())),
    }
}

/// Snapshot `opts.target`, E2EE-seal all blobs and envelope, upload blobs first, and commit
/// the pickup atomically to `opts.server_url`.
pub async fn deposit_offline_pickup(
    opts: DepositPickupOpts<'_>,
) -> Result<DepositedPickup, PickupClientError> {
    if !validate_server_url(opts.server_url, opts.allow_dev_urls) {
        return Err(PickupClientError::InvalidServerUrl(
            opts.server_url.to_string(),
        ));
    }
    if opts.share_mode == ShareMode::Drop {
        return Err(PickupClientError::Crypto(PickupError::UnsupportedMode(
            opts.share_mode,
        )));
    }
    if opts.invite.expired(opts.now_ms) {
        return Err(PickupClientError::Crypto(PickupError::Expired));
    }
    if opts.deposit_token.trim().is_empty() {
        return Err(PickupClientError::Unauthorized(
            "missing deposit token".to_string(),
        ));
    }

    let base_url = opts.server_url.trim_end_matches('/');
    let client = build_safe_http_client(opts.allow_dev_urls);
    let info = fetch_server_info(&client, base_url, opts.allow_dev_urls)
        .await
        .map_err(map_wake_error)?;

    if !info.capabilities.iter().any(|c| c == "pickup-v1") {
        return Err(PickupClientError::UnsupportedServer(
            "server /info does not advertise capability \"pickup-v1\"".to_string(),
        ));
    }
    if let Some(max_ttl_secs) = info.max_pickup_ttl_secs {
        let requested_ttl_ms = opts.invite.expires_ms.saturating_sub(opts.now_ms);
        let max_ttl_ms = max_ttl_secs.saturating_mul(1000);
        if requested_ttl_ms > max_ttl_ms {
            return Err(PickupClientError::QuotaExceeded(format!(
                "requested TTL ({}s) exceeds server max ({max_ttl_secs}s)",
                requested_ttl_ms.div_ceil(1000)
            )));
        }
    }

    let target = opts
        .target
        .validate_and_prepare()
        .map_err(|e| PickupClientError::Io(format!("invalid target: {e}")))?;
    let target_kind = match &target {
        ContentTarget::Dir(_) => PickupTargetKind::Dir,
        ContentTarget::File(_) => {
            let name = target
                .single_file_name()
                .ok_or_else(|| {
                    PickupClientError::Io("single-file target has no valid filename".to_string())
                })?
                .to_string();
            PickupTargetKind::File { name }
        }
    };

    // Seed a temporary TreePeer using an isolated temp state_dir so content_root stays clean.
    let tmp_state = std::env::temp_dir().join(format!(
        "riftpipe-pickup-seed-{}-{:x}",
        std::process::id(),
        rand::random::<u64>()
    ));
    std::fs::create_dir_all(&tmp_state)
        .map_err(|e| PickupClientError::Io(format!("create temp seed state dir: {e}")))?;
    let _tmp_guard = TempDirGuard(tmp_state.clone());

    let layout = StateLayout::external(target.clone(), &tmp_state);
    let mut peer = TreePeer::new();
    peer.set_layout(layout);
    peer.set_large_file_threshold(opts.large_file_threshold);
    if let Some(pf) = opts.path_filter {
        peer.set_path_filter(pf.clone());
    }
    peer.seed(target.content_root());

    let snapshot = peer.export_bundle_state();
    let blob_paths: HashSet<String> = peer.active_blob_manifests().keys().cloned().collect();
    let files: Vec<(String, Vec<u8>)> = snapshot
        .files
        .into_iter()
        .filter(|(p, _)| !blob_paths.contains(p))
        .collect();

    let mut local_blobs = Vec::with_capacity(peer.active_blob_manifests().len());
    for (rel_path, (_ver, manifest)) in peer.active_blob_manifests() {
        if let Some(max_blob_bytes) = info.max_pickup_blob_bytes {
            if manifest.total_len > max_blob_bytes {
                return Err(PickupClientError::QuotaExceeded(format!(
                    "blob '{rel_path}' ({} bytes) exceeds server limit ({max_blob_bytes} bytes)",
                    manifest.total_len
                )));
            }
        }
        let disk_path = match &target {
            ContentTarget::Dir(d) => d.join(rel_path),
            ContentTarget::File(f) => f.clone(),
        };
        local_blobs.push((rel_path.clone(), disk_path, manifest.clone()));
    }

    let keys = PickupKeys::derive(&opts.invite);
    let pickup_id_hex = keys.pickup_id_hex();
    let revoke_secret = Zeroizing::new(rand::random::<[u8; 32]>());
    let auth_header = format!("Bearer {}", opts.deposit_token);

    // Upload blobs first (streaming chunk-by-chunk, constant memory).
    let mut blob_entries = Vec::with_capacity(local_blobs.len());
    let mut blob_descriptors = Vec::with_capacity(local_blobs.len());
    let mut total_bytes: u64 = files.iter().map(|(_, b)| b.len() as u64).sum();

    for (rel_path, disk_path, manifest) in local_blobs {
        let blinded_blob_id = keys.blinded_blob_id(&manifest.file_hash);
        let blinded_blob_id_hex = keys.blinded_blob_id_hex(&manifest.file_hash);
        let chunk_count = manifest.chunk_count() as u32;
        let mut total_ciphertext_bytes: u64 = 0;

        for chunk_index in 0..chunk_count {
            let plain = blob_store::read_verified_chunk(&disk_path, &manifest, chunk_index)
                .map_err(|e| {
                    PickupClientError::Io(format!(
                        "read blob chunk {rel_path}[{chunk_index}]: {e}"
                    ))
                })?;
            let nonce: [u8; PICKUP_NONCE_LEN] = rand::random();
            let ct = seal_pickup_blob_chunk(&plain, &manifest, chunk_index, &keys, &nonce)?;
            total_ciphertext_bytes = total_ciphertext_bytes.saturating_add(ct.len() as u64);

            let url = format!(
                "{base_url}/v1/pickups/{pickup_id_hex}/blobs/{blinded_blob_id_hex}/{chunk_index}"
            );
            let resp = client
                .put(&url)
                .header(AUTHORIZATION, &auth_header)
                .header(CONTENT_TYPE, "application/octet-stream")
                .timeout(PICKUP_REQ_TIMEOUT)
                .body(ct)
                .send()
                .await
                .map_err(|e| PickupClientError::Network(format!("upload blob chunk: {e}")))?;
            if !resp.status().is_success() {
                return Err(map_http_status(resp.status(), "upload blob chunk"));
            }
        }

        total_bytes = total_bytes.saturating_add(manifest.total_len);
        blob_descriptors.push(PickupBlobDescriptor {
            blinded_blob_id_hex,
            chunk_count,
            total_ciphertext_bytes,
        });
        blob_entries.push(PickupBlobEntry {
            path: rel_path,
            manifest,
            blinded_blob_id,
        });
    }

    let file_count = files.len() + blob_entries.len();
    let blob_count = blob_entries.len();

    let unsigned_env = PickupEnvelopeV1 {
        version: PICKUP_ENVELOPE_VERSION,
        board_id: opts.invite.board,
        share_mode: opts.share_mode,
        target_kind,
        share_name: opts.share_name,
        created_at_ms: opts.now_ms,
        expires_at_ms: opts.invite.expires_ms,
        host_device_id: opts.host_key.id(),
        files,
        blobs: blob_entries,
        host_sig: Vec::new(),
    };
    let signed_env = sign_pickup_envelope(unsigned_env, opts.host_key, &keys, &opts.invite)?;
    let env_nonce: [u8; PICKUP_NONCE_LEN] = rand::random();
    let sealed_env = seal_pickup_envelope(&signed_env, &opts.invite, &keys, &env_nonce)?;

    let meta_header = PickupCommitMetaHeader {
        expires_at_ms: opts.invite.expires_ms,
        max_uses: opts.max_uses,
        claim_token_hash: keys.claim_token_hash_hex(),
        revoke_token_hash: HEXLOWER.encode(&revoke_token_hash(&revoke_secret)),
        blobs: blob_descriptors,
    };
    let meta_json = serde_json::to_vec(&meta_header)
        .map_err(|e| PickupClientError::Io(format!("serialize pickup metadata: {e}")))?;
    let meta_b64 = BASE64URL_NOPAD.encode(&meta_json);

    let commit_url = format!("{base_url}/v1/pickups/{pickup_id_hex}");
    let resp = client
        .put(&commit_url)
        .header(AUTHORIZATION, &auth_header)
        .header("x-riftpipe-pickup-meta", meta_b64)
        .header(CONTENT_TYPE, "application/octet-stream")
        .timeout(PICKUP_REQ_TIMEOUT)
        .body(sealed_env)
        .send()
        .await
        .map_err(|e| PickupClientError::Network(format!("commit pickup: {e}")))?;
    if !resp.status().is_success() {
        return Err(map_http_status(resp.status(), "commit pickup"));
    }

    let invite_url = format_offline_invite_url(base_url, &opts.invite, opts.allow_dev_urls)?;
    Ok(DepositedPickup {
        pickup_id_hex,
        server_url: base_url.to_string(),
        invite_url,
        expires_at_ms: opts.invite.expires_ms,
        max_uses: opts.max_uses,
        revoke_secret,
        file_count,
        blob_count,
        total_bytes,
    })
}

fn discard_all_staged(staged: Vec<(PathBuf, BlobStaging)>) {
    for (_, s) in staged {
        s.discard();
    }
}

/// Claim an offline E2EE pickup from `server_url`, verify all cryptographic signatures and
/// blob chunks BEFORE writing any final files, and atomically materialize them into `dest_target`.
pub async fn claim_offline_pickup(
    server_url: &str,
    invite: &InviteLink,
    dest_target: &ContentTarget,
    state_dir: &Path,
    allow_dev_urls: bool,
    now_ms: u64,
) -> Result<ClaimedPickupSummary, PickupClientError> {
    if !validate_server_url(server_url, allow_dev_urls) {
        return Err(PickupClientError::InvalidServerUrl(server_url.to_string()));
    }
    if invite.expired(now_ms) {
        return Err(PickupClientError::Gone("invite expired".to_string()));
    }

    let base_url = server_url.trim_end_matches('/');
    let keys = PickupKeys::derive(invite);
    let pickup_id_hex = keys.pickup_id_hex();
    let client = build_safe_http_client(allow_dev_urls);

    let claim_url = format!("{base_url}/v1/pickups/{pickup_id_hex}/claim");
    let resp = client
        .post(&claim_url)
        .header("x-riftpipe-claim-token", keys.claim_token_hex())
        .timeout(PICKUP_REQ_TIMEOUT)
        .send()
        .await
        .map_err(|e| PickupClientError::Network(format!("claim pickup: {e}")))?;

    if !resp.status().is_success() {
        return Err(map_http_status(resp.status(), "claim pickup"));
    }

    let remaining_uses = resp
        .headers()
        .get("x-riftpipe-remaining-uses")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            if s.eq_ignore_ascii_case("unlimited") {
                None
            } else {
                s.parse::<u32>().ok()
            }
        });
    let expires_at_ms = resp
        .headers()
        .get("x-riftpipe-expires-at-ms")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(invite.expires_ms);
    let lease_token = resp
        .headers()
        .get("x-riftpipe-blob-lease")
        .and_then(|v| v.to_str().ok())
        .map(|s| Zeroizing::new(s.trim().to_string()));

    let ciphertext = read_bounded_body(resp, MAX_PICKUP_ENVELOPE_BYTES).await?;

    let env = open_pickup_envelope(&ciphertext, invite, &keys, now_ms)?;

    // Validate target compatibility before touching the destination filesystem.
    let mat_target = match &env.target_kind {
        PickupTargetKind::Dir => match dest_target {
            ContentTarget::Dir(d) => MaterializeTarget::Dir(d.clone()),
            ContentTarget::File(_) => {
                return Err(PickupClientError::Io(
                    "cannot unpack directory pickup into single-file target".to_string(),
                ));
            }
        },
        PickupTargetKind::File { name } => {
            if name.contains('/') || !is_safe_pickup_path(name) {
                return Err(PickupClientError::Crypto(PickupError::InvalidPath(
                    name.clone(),
                )));
            }
            match dest_target {
                ContentTarget::Dir(d) => MaterializeTarget::SingleFile(d.join(name)),
                ContentTarget::File(f) => MaterializeTarget::SingleFile(f.clone()),
            }
        }
    };

    // Reject any existing symlink at the destination root, intermediate directory
    // components, or final target path BEFORE downloading blobs or writing any files.
    validate_materialize_paths(&mat_target, dest_target, &env.files, &env.blobs)?;

    // Download & verify ALL blobs into staging BEFORE writing any final files.
    let mut staged_blobs: Vec<(PathBuf, BlobStaging)> = Vec::with_capacity(env.blobs.len());
    if !env.blobs.is_empty() {
        let Some(ref lease) = lease_token else {
            return Err(PickupClientError::Network(
                "server omitted x-riftpipe-blob-lease header for pickup with blobs".to_string(),
            ));
        };
        std::fs::create_dir_all(state_dir)
            .map_err(|e| PickupClientError::Io(format!("create state_dir: {e}")))?;

        for entry in &env.blobs {
            let dest_path = match &mat_target {
                MaterializeTarget::Dir(d) => d.join(&entry.path),
                MaterializeTarget::SingleFile(f) => f.clone(),
            };
            let mut staging = match BlobStaging::open(state_dir, &entry.manifest) {
                Ok(s) => s,
                Err(e) => {
                    discard_all_staged(staged_blobs);
                    return Err(PickupClientError::Io(format!(
                        "open blob staging for {}: {e}",
                        entry.path
                    )));
                }
            };

            let blinded_hex = keys.blinded_blob_id_hex(&entry.manifest.file_hash);
            let chunk_count = entry.manifest.chunk_count() as u32;

            for chunk_index in 0..chunk_count {
                let url = format!(
                    "{base_url}/v1/pickups/{pickup_id_hex}/blobs/{blinded_hex}/{chunk_index}"
                );
                let chunk_resp = match client
                    .get(&url)
                    .header("x-riftpipe-blob-lease", lease.as_str())
                    .timeout(PICKUP_REQ_TIMEOUT)
                    .send()
                    .await
                {
                    Ok(r) => r,
                    Err(e) => {
                        staging.discard();
                        discard_all_staged(staged_blobs);
                        return Err(PickupClientError::Network(format!(
                            "download blob chunk {}[{chunk_index}]: {e}",
                            entry.path
                        )));
                    }
                };
                if !chunk_resp.status().is_success() {
                    let status = chunk_resp.status();
                    staging.discard();
                    discard_all_staged(staged_blobs);
                    return Err(map_http_status(status, "download blob chunk"));
                }
                let max_chunk_ct = (entry.manifest.chunk_size as usize)
                    .saturating_add(PICKUP_NONCE_LEN + PICKUP_AEAD_TAG_LEN);
                let chunk_ct = match read_bounded_body(chunk_resp, max_chunk_ct).await {
                    Ok(b) => b,
                    Err(e) => {
                        staging.discard();
                        discard_all_staged(staged_blobs);
                        return Err(e);
                    }
                };
                let plain = match open_pickup_blob_chunk(
                    &chunk_ct,
                    &entry.manifest,
                    chunk_index,
                    &keys,
                ) {
                    Ok(p) => p,
                    Err(e) => {
                        staging.discard();
                        discard_all_staged(staged_blobs);
                        return Err(PickupClientError::Crypto(e));
                    }
                };
                if let Err(e) = staging.write_verified_chunk(chunk_index, &plain) {
                    staging.discard();
                    discard_all_staged(staged_blobs);
                    return Err(PickupClientError::Crypto(
                        PickupError::BlobManifestMismatch(e.to_string()),
                    ));
                }
            }

            if let Err(e) = staging.verify_full_hash() {
                staging.discard();
                discard_all_staged(staged_blobs);
                return Err(PickupClientError::Crypto(
                    PickupError::BlobManifestMismatch(e.to_string()),
                ));
            }
            staged_blobs.push((dest_path, staging));
        }
    }

    // Re-verify no symlink components immediately before materializing.
    if let Err(e) = validate_materialize_paths(&mat_target, dest_target, &env.files, &env.blobs) {
        discard_all_staged(staged_blobs);
        return Err(e);
    }

    // All blobs verified! Now materialize regular files and commit staged blobs atomically.
    let target_path = match &mat_target {
        MaterializeTarget::Dir(d) => {
            if let Err(e) = std::fs::create_dir_all(d) {
                discard_all_staged(staged_blobs);
                return Err(PickupClientError::Io(format!(
                    "create destination dir {}: {e}",
                    d.display()
                )));
            }
            for (rel, bytes) in &env.files {
                let dest = d.join(rel);
                if let Some(parent) = dest.parent() {
                    if let Err(e) = std::fs::create_dir_all(parent) {
                        discard_all_staged(staged_blobs);
                        return Err(PickupClientError::Io(format!(
                            "create parent dir {}: {e}",
                            parent.display()
                        )));
                    }
                }
                if let Err(e) = atomic_write(&dest, bytes) {
                    discard_all_staged(staged_blobs);
                    return Err(PickupClientError::Io(format!(
                        "write file {}: {e}",
                        dest.display()
                    )));
                }
            }
            d.clone()
        }
        MaterializeTarget::SingleFile(f) => {
            if let Some(parent) = f.parent() {
                if !parent.as_os_str().is_empty() {
                    if let Err(e) = std::fs::create_dir_all(parent) {
                        discard_all_staged(staged_blobs);
                        return Err(PickupClientError::Io(format!(
                            "create parent dir {}: {e}",
                            parent.display()
                        )));
                    }
                }
            }
            if let Some((_, bytes)) = env.files.first() {
                if let Err(e) = atomic_write(f, bytes) {
                    discard_all_staged(staged_blobs);
                    return Err(PickupClientError::Io(format!(
                        "write file {}: {e}",
                        f.display()
                    )));
                }
            }
            f.clone()
        }
    };

    let mut staged_iter = staged_blobs.into_iter();
    while let Some((dest_path, staging)) = staged_iter.next() {
        if let Err(e) = staging.commit_to(&dest_path) {
            for (_, rem) in staged_iter {
                rem.discard();
            }
            return Err(PickupClientError::Io(format!(
                "commit blob {}: {e}",
                dest_path.display()
            )));
        }
    }

    // Best-effort lease completion notification.
    if let Some(lease) = lease_token {
        let complete_url = format!("{base_url}/v1/pickups/{pickup_id_hex}/complete");
        let _ = client
            .post(&complete_url)
            .header("x-riftpipe-blob-lease", lease.as_str())
            .timeout(PICKUP_COMPLETE_TIMEOUT)
            .send()
            .await;
    }

    let total_bytes: u64 = env
        .files
        .iter()
        .map(|(_, b)| b.len() as u64)
        .sum::<u64>()
        .saturating_add(env.blobs.iter().map(|b| b.manifest.total_len).sum::<u64>());

    Ok(ClaimedPickupSummary {
        pickup_id_hex,
        server_url: base_url.to_string(),
        board_id: env.board_id,
        share_mode: env.share_mode,
        target_kind: env.target_kind,
        share_name: env.share_name,
        host_device_id: env.host_device_id,
        target_path,
        file_count: env.files.len() + env.blobs.len(),
        blob_count: env.blobs.len(),
        total_bytes,
        remaining_uses,
        expires_at_ms,
    })
}

/// Revoke an offline pickup on `server_url` using its per-pickup `revoke_secret` and/or
/// server `admin_token`.
pub async fn revoke_offline_pickup(
    server_url: &str,
    pickup_id_hex: &str,
    revoke_secret: Option<&[u8; 32]>,
    admin_token: Option<&str>,
    allow_dev_urls: bool,
) -> Result<(), PickupClientError> {
    if !validate_server_url(server_url, allow_dev_urls) {
        return Err(PickupClientError::InvalidServerUrl(server_url.to_string()));
    }
    if revoke_secret.is_none() && admin_token.is_none_or(|t| t.trim().is_empty()) {
        return Err(PickupClientError::Unauthorized(
            "missing revoke secret and admin token".to_string(),
        ));
    }

    let base_url = server_url.trim_end_matches('/');
    let client = build_safe_http_client(allow_dev_urls);
    let url = format!("{base_url}/v1/pickups/{pickup_id_hex}");

    let mut req = client.delete(&url).timeout(PICKUP_REQ_TIMEOUT);
    if let Some(secret) = revoke_secret {
        let hex = Zeroizing::new(HEXLOWER.encode(secret));
        req = req.header("x-riftpipe-revoke-token", hex.as_str());
    }
    if let Some(token) = admin_token.filter(|t| !t.trim().is_empty()) {
        req = req.header(AUTHORIZATION, format!("Bearer {token}"));
    }

    let resp = req
        .send()
        .await
        .map_err(|e| PickupClientError::Network(format!("revoke pickup: {e}")))?;

    if resp.status().is_success() {
        Ok(())
    } else {
        Err(map_http_status(resp.status(), "revoke pickup"))
    }
}

/// Stream an HTTP response body into memory while enforcing a hard upper bound of
/// `max_bytes`. Fails closed immediately if `Content-Length` or accumulated chunks
/// exceed `max_bytes` (including for `Transfer-Encoding: chunked` responses).
async fn read_bounded_body(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, PickupClientError> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(PickupClientError::Network(format!(
                "response body size {len} exceeds maximum allowed {max_bytes} bytes"
            )));
        }
    }
    let initial_cap = resp
        .content_length()
        .and_then(|l| usize::try_from(l).ok())
        .unwrap_or(0)
        .min(max_bytes)
        .min(256 * 1024);
    let mut buf = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| PickupClientError::Network(format!("read response body: {e}")))?
    {
        let next_len = buf.len().saturating_add(chunk.len());
        if next_len > max_bytes {
            return Err(PickupClientError::Network(format!(
                "response body exceeded maximum allowed {max_bytes} bytes"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Fail closed if `root` itself, any existing intermediate prefix component of `rel`
/// under `root`, or the final target path `root.join(rel)` is a symlink.
fn ensure_no_symlink_components(root: &Path, rel: &str) -> Result<(), PickupClientError> {
    match std::fs::symlink_metadata(root) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(PickupClientError::Io(format!(
                "refusing to materialize into symlinked directory: {}",
                root.display()
            )));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(PickupClientError::Io(format!(
                "inspect destination root {}: {e}",
                root.display()
            )));
        }
    }

    let mut cur = root.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            std::path::Component::Normal(seg) => {
                cur.push(seg);
                match std::fs::symlink_metadata(&cur) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err(PickupClientError::Io(format!(
                            "refusing to materialize through symlink path: {}",
                            cur.display()
                        )));
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                    Err(e) => {
                        return Err(PickupClientError::Io(format!(
                            "inspect destination path {}: {e}",
                            cur.display()
                        )));
                    }
                }
            }
            _ => {
                return Err(PickupClientError::Io(format!(
                    "unsafe path component in pickup entry: {rel}"
                )));
            }
        }
    }
    Ok(())
}

enum MaterializeTarget {
    Dir(PathBuf),
    SingleFile(PathBuf),
}

fn validate_materialize_paths(
    mat_target: &MaterializeTarget,
    dest_target: &ContentTarget,
    files: &[(String, Vec<u8>)],
    blobs: &[PickupBlobEntry],
) -> Result<(), PickupClientError> {
    match mat_target {
        MaterializeTarget::Dir(d) => {
            if let Ok(meta) = std::fs::symlink_metadata(d) {
                if meta.file_type().is_symlink() {
                    return Err(PickupClientError::Io(format!(
                        "refusing to materialize into symlinked directory: {}",
                        d.display()
                    )));
                }
            }
            for (rel, _) in files {
                ensure_no_symlink_components(d, rel)?;
            }
            for entry in blobs {
                ensure_no_symlink_components(d, &entry.path)?;
            }
        }
        MaterializeTarget::SingleFile(f) => {
            if let ContentTarget::Dir(d) = dest_target {
                if let Some(name) = f.file_name().and_then(|s| s.to_str()) {
                    ensure_no_symlink_components(d, name)?;
                }
            } else if let Ok(meta) = std::fs::symlink_metadata(f) {
                if meta.file_type().is_symlink() {
                    return Err(PickupClientError::Io(format!(
                        "refusing to overwrite symlinked file target: {}",
                        f.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn symlinked_subdir_under_dest_is_rejected_with_no_writes_outside() {
        use std::os::unix::fs::symlink;

        let base = std::env::temp_dir().join(format!(
            "riftpipe-pickup-symlink-test-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(base.clone());
        let outside = base.join("outside");
        let dest = base.join("dest");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&dest).unwrap();

        let link = dest.join("sub");
        symlink(&outside, &link).unwrap();

        // Direct helper check rejects nested path through symlinked subdir.
        let err = ensure_no_symlink_components(&dest, "sub/pwn.txt").unwrap_err();
        assert!(
            matches!(err, PickupClientError::Io(ref msg) if msg.contains("symlink")),
            "expected symlink Io error, got: {err:?}"
        );

        // validate_materialize_paths also rejects it before any file writes happen.
        let files = vec![
            ("ok.txt".to_string(), b"safe".to_vec()),
            ("sub/pwn.txt".to_string(), b"evil".to_vec()),
        ];
        let err = validate_materialize_paths(
            &MaterializeTarget::Dir(dest.clone()),
            &ContentTarget::Dir(dest.clone()),
            &files,
            &[],
        )
        .unwrap_err();
        assert!(
            matches!(err, PickupClientError::Io(ref msg) if msg.contains("symlink")),
            "expected symlink Io error, got: {err:?}"
        );

        // Verify zero files were written outside or inside dest.
        assert!(!outside.join("pwn.txt").exists());
        assert!(!dest.join("ok.txt").exists());

        // Also reject a direct symlink at the target file path itself.
        let target_link = dest.join("direct.txt");
        symlink(outside.join("escaped.txt"), &target_link).unwrap();
        let err = ensure_no_symlink_components(&dest, "direct.txt").unwrap_err();
        assert!(
            matches!(err, PickupClientError::Io(ref msg) if msg.contains("symlink")),
            "expected symlink Io error for target file, got: {err:?}"
        );
        assert!(!outside.join("escaped.txt").exists());
    }
}
