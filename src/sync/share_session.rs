//! High-level library session drivers for `riftpipe share` ([`ShareHostSession`])
//! and `riftpipe join` ([`ShareJoinSession`]).
//!
//! Combines [`RestrictedHost`], [`MeshNode`], [`InviteJoiner`], [`StateLayout`],
//! [`crate::sync::share_registry`], and [`crate::sync::wait_converged`] behind a
//! clean public API so `cli/` stays razor-thin.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use notify::RecommendedWatcher;
use riftpipe_core::security::epoch::AccessMode;
use riftpipe_core::security::identity::{BoardBinding, DeviceId, Role};
use riftpipe_core::security::invite::{
    board_id_of, ApprovalPolicy, InviteLink, InviteOutcome, InviteRecord,
};
use riftpipe_core::sync::confirm::SyncConfirmSnapshot;
use riftpipe_core::sync::filter::{PathFilter, PathFilterConfig};
use riftpipe_core::sync::mode::SyncMode;
use riftpipe_core::sync::progress::SyncProgressSnapshot;
use riftpipe_core::sync::share_mode::ShareMode;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use url::Url;
use zeroize::Zeroizing;

#[cfg(feature = "server")]
use riftpipe_core::network::wake::{ActiveServer, WakeOutcome, WakeReason};
#[cfg(feature = "server")]
use riftpipe_core::security::identity::{validate_server_url, ServerSpec};
#[cfg(feature = "server")]
use riftpipe_core::security::pickup::{extract_invite_server_url, PickupTargetKind};
#[cfg(feature = "server")]
use riftpipe_core::security::ticket::ServerHint;
#[cfg(feature = "server")]
use crate::sync::pickup_client::{
    self, ClaimedPickupSummary, DepositPickupOpts, PickupClientError,
};
#[cfg(feature = "server")]
use crate::sync::wake_client::{
    build_safe_http_client, enroll_board_admin, fetch_server_info, send_wake,
    EnrollBoardRequest,
};

use crate::net::rendezvous::DiscoveryConfig;
use crate::net::transport::IrohNet;
use crate::net::{anyerr, Result};
use crate::security::invite::{
    CreateInviteOpts, InviteJoinConfig, InviteJoiner, PendingInviteRequest,
};
use crate::sync::dropbox_host::{DropBoxHost, DropBoxHostConfig};
use crate::sync::layout::{ContentTarget, StateLayout};
use crate::sync::mesh::{self, RunOpts};
use crate::sync::mesh_node::{MeshNode, MeshNodeConfig, TopicJoinOpts};
use crate::sync::progress::{wait_converged, ConvergeError, ConvergeOpts};
use crate::sync::restricted_host::{RestrictedHost, RestrictedHostConfig};
use crate::sync::share_format::ShareOutputInfo;
use crate::sync::share_registry::{
    self, ShareMetadata, ShareRole, ShareTargetKind,
};
use crate::sync::tree::{watch_target_filtered, TreePeer};

/// Default invite time-to-live (`72h`).
pub const DEFAULT_INVITE_TTL_MS: u64 = 72 * 60 * 60 * 1000;

/// Default invite use limit (`1` single-use invite).
pub const DEFAULT_INVITE_MAX_USES: Option<u32> = Some(1);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn hex_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn target_path_and_kind(target: &ContentTarget) -> (PathBuf, ShareTargetKind) {
    match target {
        ContentTarget::Dir(d) => (d.clone(), ShareTargetKind::Dir),
        ContentTarget::File(f) => (f.clone(), ShareTargetKind::File),
    }
}

/// Parse a human duration (`30s`, `15m`, `2h`, `7d`, `500ms`, or plain seconds) into milliseconds.
pub fn parse_duration_ms(s: &str) -> std::result::Result<u64, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("empty duration".into());
    }
    let (num_str, mult_ms): (&str, u64) = if let Some(v) = s.strip_suffix("ms") {
        (v, 1)
    } else if let Some(v) = s.strip_suffix('s') {
        (v, 1_000)
    } else if let Some(v) = s.strip_suffix('m') {
        (v, 60_000)
    } else if let Some(v) = s.strip_suffix('h') {
        (v, 3_600_000)
    } else if let Some(v) = s.strip_suffix('d') {
        (v, 86_400_000)
    } else {
        (s, 1_000)
    };
    let n: u64 = num_str
        .parse()
        .map_err(|_| format!("invalid duration {s:?}: expected e.g. 30s, 15m, 2h, 7d"))?;
    n.checked_mul(mult_ms)
        .filter(|&ms| ms > 0)
        .ok_or_else(|| format!("invalid duration {s:?}: must be > 0"))
}

/// Resolve an existing local path to a [`ContentTarget`] (directory or regular file) for hosting.
pub fn resolve_host_target(path: &Path) -> std::result::Result<ContentTarget, String> {
    let meta = std::fs::metadata(path).map_err(|_| {
        format!(
            "path does not exist or is neither a file nor directory: {}",
            path.display()
        )
    })?;
    if meta.is_dir() {
        Ok(ContentTarget::Dir(path.to_path_buf()))
    } else if meta.is_file() {
        Ok(ContentTarget::File(path.to_path_buf()))
    } else {
        Err(format!(
            "path does not exist or is neither a file nor directory: {}",
            path.display()
        ))
    }
}

/// Resolve an optional destination path for `riftpipe join` into a [`ContentTarget`].
///
/// Rules:
/// - `dest == None` -> `ContentTarget::Dir(cwd.join(default_dir_name))`.
/// - `explicit_file == true` -> `ContentTarget::File(resolved)` (rejecting existing dirs).
/// - Existing directory or raw path ending with `'/'` / `MAIN_SEPARATOR` -> `ContentTarget::Dir`.
/// - Existing regular file -> `ContentTarget::File`.
/// - Non-existent path with a file extension -> `ContentTarget::File`; otherwise `ContentTarget::Dir`.
pub fn resolve_join_target(
    dest: Option<&Path>,
    explicit_file: bool,
    default_dir_name: &str,
    cwd: &Path,
) -> std::result::Result<ContentTarget, String> {
    let Some(raw) = dest else {
        if explicit_file {
            return Err("--file requires an explicit destination file path".into());
        }
        if default_dir_name.contains('/') || default_dir_name.contains('\\') {
            return Err(format!("invalid default directory name: {default_dir_name:?}"));
        }
        let mut comps = Path::new(default_dir_name).components();
        let single_normal = matches!(comps.next(), Some(std::path::Component::Normal(_)))
            && comps.next().is_none();
        if !single_normal {
            return Err(format!("invalid default directory name: {default_dir_name:?}"));
        }
        return Ok(ContentTarget::Dir(cwd.join(default_dir_name)));
    };
    let raw_str = raw.to_string_lossy();
    let trailing_sep = raw_str.ends_with('/') || raw_str.ends_with(std::path::MAIN_SEPARATOR);
    let resolved = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        cwd.join(raw)
    };

    if explicit_file {
        if resolved.is_dir() || trailing_sep {
            return Err(format!(
                "cannot use --file with a directory path: {}",
                resolved.display()
            ));
        }
        return Ok(ContentTarget::File(resolved));
    }
    if resolved.is_dir() || trailing_sep {
        return Ok(ContentTarget::Dir(resolved));
    }
    if resolved.is_file() {
        return Ok(ContentTarget::File(resolved));
    }
    if resolved.extension().is_some() {
        Ok(ContentTarget::File(resolved))
    } else {
        Ok(ContentTarget::Dir(resolved))
    }
}

/// Build an optional [`PathFilter`] from CLI include/exclude patterns and default-ignore setting.
///
/// Returns `Ok(None)` when default ignores are disabled and no explicit patterns are provided.
pub fn build_path_filter(
    includes: &[String],
    excludes: &[String],
    no_default_ignore: bool,
) -> std::result::Result<Option<PathFilter>, String> {
    if no_default_ignore && includes.is_empty() && excludes.is_empty() {
        return Ok(None);
    }
    let cfg = PathFilterConfig {
        no_default_ignore,
        ignore_file_rules: Vec::new(),
        exclude_patterns: excludes.to_vec(),
        include_patterns: includes.to_vec(),
    };
    Ok(Some(PathFilter::from_config(&cfg)))
}

/// Options for starting a [`ShareHostSession`].
#[derive(Clone)]
pub struct ShareHostOptions {
    pub target: ContentTarget,
    pub mode: ShareMode,
    pub ttl_ms: u64,
    pub max_uses: Option<u32>,
    pub auto_approve: bool,
    pub state_dir: Option<PathBuf>,
    pub share_id: Option<String>,
    pub name: Option<String>,
    pub discovery: DiscoveryConfig,
    pub iroh_net: Option<IrohNet>,
    pub relay_only: bool,
    pub allowed_relays: Vec<Url>,
    pub path_filter: Option<PathFilter>,
    pub large_file_threshold: Option<u64>,
    /// Create a fresh invite on startup (`true` by default; `false` for `--resume` daemon restarts).
    pub create_initial_invite: bool,
    /// Optional `riftpipe server` base URL for async offline sync or `--offline` pickup.
    pub server_url: Option<String>,
    /// Optional server admin/deposit bearer token (redacted in `Debug`).
    pub server_token: Option<Zeroizing<String>>,
    /// Allow loopback/dev HTTP server URLs (`http://127.0.0.1:...`).
    pub allow_dev_urls: bool,
    /// One-shot zero-knowledge E2EE offline pickup mode (must use [`ShareHostSession::deposit_offline`]).
    pub offline: bool,
}

impl fmt::Debug for ShareHostOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShareHostOptions")
            .field("target", &self.target)
            .field("mode", &self.mode)
            .field("ttl_ms", &self.ttl_ms)
            .field("max_uses", &self.max_uses)
            .field("auto_approve", &self.auto_approve)
            .field("state_dir", &self.state_dir)
            .field("share_id", &self.share_id)
            .field("name", &self.name)
            .field("relay_only", &self.relay_only)
            .field("allowed_relays", &self.allowed_relays)
            .field("large_file_threshold", &self.large_file_threshold)
            .field("create_initial_invite", &self.create_initial_invite)
            .field("server_url", &self.server_url)
            .field(
                "server_token",
                &self.server_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("allow_dev_urls", &self.allow_dev_urls)
            .field("offline", &self.offline)
            .finish()
    }
}

impl ShareHostOptions {
    /// Default host options for `target` (`rw`, `72h` TTL, `1` use, manual approval, initial invite).
    pub fn new(target: ContentTarget) -> Self {
        Self {
            target,
            mode: ShareMode::Rw,
            ttl_ms: DEFAULT_INVITE_TTL_MS,
            max_uses: DEFAULT_INVITE_MAX_USES,
            auto_approve: false,
            state_dir: None,
            share_id: None,
            name: None,
            discovery: DiscoveryConfig::default(),
            iroh_net: None,
            relay_only: false,
            allowed_relays: Vec::new(),
            path_filter: None,
            large_file_threshold: None,
            create_initial_invite: true,
            server_url: None,
            server_token: None,
            allow_dev_urls: false,
            offline: false,
        }
    }
}

enum HostBackend {
    Restricted(Box<RestrictedHost>),
    DropBox(Box<DropBoxHost>),
}

/// A live host share session combining a host backend ([`RestrictedHost`] for `rw`/`ro`,
/// [`DropBoxHost`] for `drop`), persisted [`ShareMetadata`], initial [`ShareOutputInfo`],
/// and live [`SyncProgressSnapshot`] receiver.
pub struct ShareHostSession {
    backend: HostBackend,
    info: ShareOutputInfo,
    meta: ShareMetadata,
    progress_rx: watch::Receiver<SyncProgressSnapshot>,
}

impl ShareHostSession {
    /// Start (or resume) a hosted share according to `opts`.
    ///
    /// Supports `rw` (`Role::Member`), `ro` (`Role::Viewer`), and `drop` (blind per-invite
    /// `DropBoxHost` with `Role::Drop`). Fails closed on invalid mode/option combinations
    /// before creating any state on disk or opening network sockets.
    pub async fn start(opts: ShareHostOptions) -> std::result::Result<Self, String> {
        if opts.offline {
            return Err(
                "offline pickup shares must use ShareHostSession::deposit_offline instead of start"
                    .to_string(),
            );
        }
        opts.mode.ensure_supported().map_err(|e| e.to_string())?;
        if opts.mode == ShareMode::Drop {
            if matches!(opts.target, ContentTarget::File(_)) {
                return Err("--mode drop requires a destination directory target".to_string());
            }
            if opts.max_uses != Some(1) {
                return Err(
                    "--mode drop requires --max-uses 1 (create additional invites for more droppers to preserve blind drop-box isolation)"
                        .to_string(),
                );
            }
            if opts.server_url.is_some() {
                return Err("--server is not yet supported with --mode drop".to_string());
            }
        }
        #[cfg(not(feature = "server"))]
        if opts.server_url.is_some() {
            return Err(
                "online --server sync requires building riftpipe with the `server` feature"
                    .to_string(),
            );
        }

        #[cfg(feature = "server")]
        struct OnlineServerAttach {
            client: reqwest::Client,
            normalized_url: String,
            token: Zeroizing<String>,
            spec: ServerSpec,
            enc_pub: [u8; 32],
            hint_ext: (u8, Vec<u8>),
        }

        #[cfg(feature = "server")]
        let server_attach: Option<OnlineServerAttach> = if let Some(ref raw_url) = opts.server_url
        {
            let normalized_url = raw_url.trim().trim_end_matches('/').to_string();
            if !validate_server_url(&normalized_url, opts.allow_dev_urls) {
                return Err(format!(
                    "invalid or disallowed server URL: {normalized_url:?}"
                ));
            }
            let token = opts
                .server_token
                .clone()
                .filter(|t| !t.trim().is_empty())
                .ok_or_else(|| {
                    "online --server sync requires a server token (--server-token, RIFTPIPE_SERVER_TOKEN, or config.toml)".to_string()
                })?;
            let client = build_safe_http_client(opts.allow_dev_urls);
            let info = fetch_server_info(&client, &normalized_url, opts.allow_dev_urls)
                .await
                .map_err(|e| format!("GET /info failed for {normalized_url}: {e}"))?;
            let endpoint_id = decode_hex32(&info.endpoint_id, "server endpoint_id")?;
            let device_id = decode_hex32(&info.device_id, "server device_id")?;
            let enc_pub = decode_hex32(&info.enc_pubkey, "server enc_pubkey")?;
            let wake_url = if normalized_url.ends_with("/wake") {
                normalized_url.clone()
            } else {
                format!("{normalized_url}/wake")
            };
            let hint = ServerHint {
                wake_url: wake_url.clone(),
                head_base_url: info.head_base_url.clone(),
                endpoint_id,
            };
            let hint_ext = hint
                .encode_ext(opts.allow_dev_urls)
                .map_err(|e| format!("encode ServerHint extension: {e:?}"))?;
            let spec = ServerSpec {
                wake_url,
                head_base_url: info.head_base_url,
                endpoint_id,
                device_id,
            };
            Some(OnlineServerAttach {
                client,
                normalized_url,
                token,
                spec,
                enc_pub,
                hint_ext,
            })
        } else {
            None
        };

        let target = opts
            .target
            .validate_and_prepare()
            .map_err(|e| format!("invalid target: {e}"))?;
        let share_id = opts
            .share_id
            .unwrap_or_else(|| StateLayout::derive_share_id(&target));
        let state_dir = match opts.state_dir {
            Some(sd) => sd,
            None => StateLayout::default_state_dir(&share_id)
                .map_err(|e| format!("resolve state_dir: {e}"))?,
        };
        StateLayout::external(target.clone(), &state_dir)
            .ensure_state_dir()
            .map_err(|e| format!("create state_dir {}: {e}", state_dir.display()))?;

        let host_file = mesh::load_or_create_host(&state_dir, false)
            .map_err(|e| format!("load host identity: {e}"))?;

        let node = MeshNode::bind(MeshNodeConfig {
            secret_key: Some(host_file.secret_key()),
            discovery: opts.discovery,
            iroh_net: opts.iroh_net,
            relay_only: opts.relay_only,
            allowed_relays: opts.allowed_relays,
            online_timeout: Duration::from_secs(10),
        })
        .await
        .map_err(|e| format!("bind mesh node: {e}"))?;

        let (progress_tx, progress_rx) = mesh::progress_channel();
        let by_name = opts
            .name
            .clone()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| "host".to_string());

        let approval = if opts.auto_approve {
            ApprovalPolicy::Auto
        } else {
            ApprovalPolicy::Manual
        };

        let (backend, invite_link, invite_id, expires_at_ms, board_id, attached_server_url) =
            if opts.mode == ShareMode::Drop {
                let ContentTarget::Dir(target_dir) = target else {
                    node.shutdown().await;
                    return Err("--mode drop requires a destination directory target".to_string());
                };
                let mut dcfg = DropBoxHostConfig::new(target_dir);
                dcfg.state_dir = Some(state_dir.clone());
                dcfg.share_id = Some(share_id.clone());
                dcfg.by_name = by_name.clone();
                dcfg.progress_tx = Some(progress_tx);
                dcfg.path_filter = opts.path_filter;
                dcfg.large_file_threshold = opts.large_file_threshold;

                let mut dropbox = match DropBoxHost::start(node.clone(), dcfg).await {
                    Ok(h) => h,
                    Err(e) => {
                        node.shutdown().await;
                        return Err(format!("start drop-box host: {e}"));
                    }
                };

                let (invite_link, invite_id, expires_at_ms, board_id) =
                    if opts.create_initial_invite {
                        match dropbox
                            .create_drop_invite(CreateInviteOpts {
                                ttl_ms: opts.ttl_ms,
                                target: None,
                                title: opts.name.as_deref(),
                                by_name: Some(&by_name),
                                max_uses: Some(1),
                                approval,
                                grant_role: Role::Drop,
                                drop_prefix: None,
                            })
                            .await
                        {
                            Ok((link, _rec)) => (
                                link.encode(),
                                hex_bytes(&link.id()),
                                link.expires_ms,
                                hex_bytes(&link.board),
                            ),
                            Err(e) => {
                                dropbox.shutdown().await;
                                node.shutdown().await;
                                return Err(format!("create initial drop invite: {e}"));
                            }
                        }
                    } else {
                        let first_board = dropbox
                            .channel_board_secrets()
                            .first()
                            .map(|(_, secret)| hex_bytes(&board_id_of(&secret.topic())))
                            .unwrap_or_default();
                        (String::new(), String::new(), 0, first_board)
                    };

                (
                    HostBackend::DropBox(Box::new(dropbox)),
                    invite_link,
                    invite_id,
                    expires_at_ms,
                    board_id,
                    None,
                )
            } else {
                let mut cfg = RestrictedHostConfig::new(target);
                cfg.state_dir = Some(state_dir.clone());
                cfg.share_id = Some(share_id.clone());
                cfg.access_mode = AccessMode::Restricted;
                cfg.sync_mode = SyncMode::ReadWrite;
                cfg.by_name = by_name.clone();
                cfg.allow_dev_urls = opts.allow_dev_urls;
                #[cfg(feature = "server")]
                if let Some(ref attach) = server_attach {
                    cfg.exts.push(attach.hint_ext.clone());
                }
                cfg.progress_tx = Some(progress_tx);
                cfg.path_filter = opts.path_filter;
                cfg.large_file_threshold = opts.large_file_threshold;

                let host = match RestrictedHost::start(node.clone(), cfg).await {
                    Ok(h) => h,
                    Err(e) => {
                        node.shutdown().await;
                        return Err(format!("start restricted host: {e}"));
                    }
                };

                #[cfg(feature = "server")]
                let attached_server_url: Option<String> = if let Some(attach) = server_attach {
                    let trust_entries =
                        match host.attach_server(attach.spec.clone(), attach.enc_pub).await {
                            Ok(entries) => entries,
                            Err(e) => {
                                host.shutdown().await;
                                node.shutdown().await;
                                return Err(format!("attach server to TrustLog: {e}"));
                            }
                        };

                    let req = EnrollBoardRequest {
                        ticket: host.ticket().to_string(),
                        claimed: true,
                        trust_entries: Some(trust_entries),
                        seed_device_id: Some(hex_bytes(&host.device_id())),
                    };
                    if let Err(e) = enroll_board_admin(
                        &attach.client,
                        &attach.normalized_url,
                        attach.token.as_str(),
                        &req,
                        opts.allow_dev_urls,
                    )
                    .await
                    {
                        let _ = host.remove_server().await;
                        host.shutdown().await;
                        node.shutdown().await;
                        return Err(format!("POST /admin/boards failed: {e}"));
                    }

                    let active = ActiveServer {
                        wake_url: attach.spec.wake_url.clone(),
                        head_base_url: attach.spec.head_base_url.clone(),
                        endpoint_id: attach.spec.endpoint_id,
                        device_id: Some(attach.spec.device_id),
                        trusted: true,
                    };
                    match send_wake(
                        &attach.client,
                        &active,
                        &host.board_secret(),
                        Some(host.device_key()),
                        host.endpoint_addr(),
                        WakeReason::Edit,
                        opts.allow_dev_urls,
                    )
                    .await
                    {
                        Ok(WakeOutcome::Settled { .. }) => {}
                        Ok(other) => {
                            let _ = host.remove_server().await;
                            host.shutdown().await;
                            node.shutdown().await;
                            return Err(format!(
                                "initial server seed wake did not settle: {other:?}"
                            ));
                        }
                        Err(e) => {
                            let _ = host.remove_server().await;
                            host.shutdown().await;
                            node.shutdown().await;
                            return Err(format!("initial server seed wake failed: {e}"));
                        }
                    }

                    Some(attach.normalized_url)
                } else {
                    None
                };
                #[cfg(not(feature = "server"))]
                let attached_server_url: Option<String> = None;

                let grant_role = match opts.mode {
                    ShareMode::Ro => Role::Viewer,
                    ShareMode::Rw => Role::Member,
                    ShareMode::Drop => unreachable!("handled above"),
                };

                let (invite_link, invite_id, expires_at_ms) = if opts.create_initial_invite {
                    match host.create_invite(CreateInviteOpts {
                        ttl_ms: opts.ttl_ms,
                        target: None,
                        title: opts.name.as_deref(),
                        by_name: Some(&by_name),
                        max_uses: opts.max_uses,
                        approval,
                        grant_role,
                        drop_prefix: None,
                    }) {
                        Ok((link, _rec)) => (link.encode(), hex_bytes(&link.id()), link.expires_ms),
                        Err(e) => {
                            host.shutdown().await;
                            node.shutdown().await;
                            return Err(format!("create initial invite: {e}"));
                        }
                    }
                } else {
                    (String::new(), String::new(), 0)
                };

                let board_id = hex_bytes(&host.board_id());
                (
                    HostBackend::Restricted(Box::new(host)),
                    invite_link,
                    invite_id,
                    expires_at_ms,
                    board_id,
                    attached_server_url,
                )
            };

        let layout = match &backend {
            HostBackend::Restricted(h) => h.layout(),
            HostBackend::DropBox(d) => d.layout(),
        };
        let (target_path, target_kind) = target_path_and_kind(layout.target());
        let existing_meta = ShareMetadata::load(layout.state_dir()).ok().flatten();
        let board_id = if board_id.is_empty() {
            existing_meta
                .as_ref()
                .map(|m| m.board_id.clone())
                .unwrap_or_default()
        } else {
            board_id
        };
        let name = opts
            .name
            .or_else(|| existing_meta.as_ref().and_then(|m| m.name.clone()));
        let created_at_ms = existing_meta
            .as_ref()
            .map_or_else(now_ms, |m| m.created_at_ms);
        let service_installed = existing_meta
            .as_ref()
            .is_some_and(|m| m.service_installed);
        let server_url = attached_server_url.or_else(|| {
            existing_meta
                .as_ref()
                .and_then(|m| m.server_url.clone())
        });
        let service_label = existing_meta.and_then(|m| m.service_label);

        let meta = ShareMetadata {
            version: 1,
            id: share_id.clone(),
            name: name.clone(),
            role: ShareRole::Host,
            target_path: target_path.clone(),
            target_kind,
            mode: opts.mode.as_str().to_string(),
            board_id: board_id.clone(),
            created_at_ms,
            sealed_ticket: None,
            service_installed,
            service_label: service_label.clone(),
            server_url: server_url.clone(),
            offline_pickup_id: None,
            sealed_revoke_secret: None,
        };

        let state_dir_for_info = layout.state_dir().to_path_buf();
        if let Err(e) = share_registry::register_share(&meta, &state_dir_for_info) {
            match backend {
                HostBackend::Restricted(h) => h.shutdown().await,
                HostBackend::DropBox(d) => d.shutdown().await,
            }
            node.shutdown().await;
            return Err(format!("register share: {e}"));
        }

        let info = ShareOutputInfo {
            share_id,
            name,
            target_path,
            target_kind,
            mode: opts.mode,
            state_dir: state_dir_for_info,
            board_id,
            invite_link,
            invite_id,
            expires_at_ms,
            ttl_ms: opts.ttl_ms,
            max_uses: opts.max_uses,
            auto_approve: opts.auto_approve,
            service_label,
            server_url,
            offline: false,
            pickup_id: None,
        };

        Ok(Self {
            backend,
            info,
            meta,
            progress_rx,
        })
    }

    /// Snapshot `opts.target`, upload an end-to-end encrypted offline pickup to `opts.server_url`,
    /// record the locally sealed `revoke_secret` in `share.toml` + `shares.toml`, and return
    /// [`ShareOutputInfo`] immediately without keeping a live P2P session running.
    #[cfg(feature = "server")]
    pub async fn deposit_offline(
        opts: ShareHostOptions,
    ) -> std::result::Result<ShareOutputInfo, String> {
        let server_url = opts
            .server_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "--offline requires a server URL (--server, RIFTPIPE_SERVER, or config.toml)"
                    .to_string()
            })?;
        let deposit_token = opts
            .server_token
            .as_ref()
            .map(|s| s.as_str().trim())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "--offline requires a server token (--server-token, RIFTPIPE_SERVER_TOKEN, or config.toml)"
                    .to_string()
            })?;
        if opts.mode == ShareMode::Drop {
            return Err("offline pickup is not supported for --mode drop".to_string());
        }

        let target = opts
            .target
            .validate_and_prepare()
            .map_err(|e| format!("invalid target: {e}"))?;
        let share_id = opts
            .share_id
            .unwrap_or_else(|| StateLayout::derive_share_id(&target));
        let state_dir = match opts.state_dir {
            Some(sd) => sd,
            None => StateLayout::default_state_dir(&share_id)
                .map_err(|e| format!("resolve state_dir: {e}"))?,
        };
        StateLayout::external(target.clone(), &state_dir)
            .ensure_state_dir()
            .map_err(|e| format!("create state_dir {}: {e}", state_dir.display()))?;

        let host_file = mesh::load_or_create_host(&state_dir, false)
            .map_err(|e| format!("load host identity: {e}"))?;
        let device_key = mesh::load_or_create_device(&state_dir)
            .map_err(|e| format!("load device key: {e}"))?;
        let board_id_bytes = board_id_of(&host_file.board.topic());
        let now = now_ms();
        let invite = InviteLink::generate(board_id_bytes, now, opts.ttl_ms);
        let invite_id = hex_bytes(&invite.id());
        let large_file_threshold = opts
            .large_file_threshold
            .unwrap_or(riftpipe_core::sync::blob::DEFAULT_LARGE_FILE_THRESHOLD);

        let deposited = pickup_client::deposit_offline_pickup(DepositPickupOpts {
            server_url,
            deposit_token,
            allow_dev_urls: opts.allow_dev_urls,
            invite,
            host_key: &device_key,
            share_mode: opts.mode,
            share_name: opts.name.clone(),
            target: &target,
            path_filter: opts.path_filter.as_ref(),
            large_file_threshold,
            max_uses: opts.max_uses,
            now_ms: now,
        })
        .await
        .map_err(|e| format!("deposit offline pickup failed: {e}"))?;

        let sealed_revoke = crate::security::secrets::seal(deposited.revoke_secret.as_slice())
            .map_err(|e| format!("seal offline pickup revoke secret: {e}"))?;
        let (target_path, target_kind) = target_path_and_kind(&target);
        let board_id = hex_bytes(&board_id_bytes);

        let meta = ShareMetadata {
            version: 1,
            id: share_id.clone(),
            name: opts.name.clone(),
            role: ShareRole::Host,
            target_path: target_path.clone(),
            target_kind,
            mode: opts.mode.as_str().to_string(),
            board_id: board_id.clone(),
            created_at_ms: now,
            sealed_ticket: None,
            service_installed: false,
            service_label: None,
            server_url: Some(deposited.server_url.clone()),
            offline_pickup_id: Some(deposited.pickup_id_hex.clone()),
            sealed_revoke_secret: Some(sealed_revoke),
        };
        share_registry::register_share(&meta, &state_dir)
            .map_err(|e| format!("register offline pickup share: {e}"))?;

        Ok(ShareOutputInfo {
            share_id,
            name: opts.name,
            target_path,
            target_kind,
            mode: opts.mode,
            state_dir,
            board_id,
            invite_link: deposited.invite_url,
            invite_id,
            expires_at_ms: deposited.expires_at_ms,
            ttl_ms: opts.ttl_ms,
            max_uses: deposited.max_uses,
            auto_approve: true,
            service_label: None,
            server_url: Some(deposited.server_url),
            offline: true,
            pickup_id: Some(deposited.pickup_id_hex),
        })
    }

    #[cfg(not(feature = "server"))]
    pub async fn deposit_offline(
        _opts: ShareHostOptions,
    ) -> std::result::Result<ShareOutputInfo, String> {
        Err("offline pickup requires building riftpipe with the `server` feature".to_string())
    }

    /// Initialize host keys, auth state, initial invite, and registry entries, then shut down
    /// the temporary host so an OS background service can take the peer lock without conflict.
    pub async fn prepare_for_service(
        opts: ShareHostOptions,
    ) -> std::result::Result<(ShareOutputInfo, ShareMetadata, PathBuf), String> {
        let session = Self::start(opts).await?;
        let info = session.info.clone();
        let meta = session.meta.clone();
        let state_dir = session.layout().state_dir().to_path_buf();
        session.shutdown().await;
        Ok((info, meta, state_dir))
    }

    pub fn info(&self) -> &ShareOutputInfo {
        &self.info
    }

    pub fn meta(&self) -> &ShareMetadata {
        &self.meta
    }

    pub fn layout(&self) -> &StateLayout {
        match &self.backend {
            HostBackend::Restricted(h) => h.layout(),
            HostBackend::DropBox(d) => d.layout(),
        }
    }

    pub fn restricted_host(&self) -> Option<&RestrictedHost> {
        match &self.backend {
            HostBackend::Restricted(h) => Some(h),
            HostBackend::DropBox(_) => None,
        }
    }

    pub fn restricted_host_mut(&mut self) -> Option<&mut RestrictedHost> {
        match &mut self.backend {
            HostBackend::Restricted(h) => Some(h),
            HostBackend::DropBox(_) => None,
        }
    }

    pub fn dropbox_host(&self) -> Option<&DropBoxHost> {
        match &self.backend {
            HostBackend::DropBox(d) => Some(d),
            HostBackend::Restricted(_) => None,
        }
    }

    pub fn dropbox_host_mut(&mut self) -> Option<&mut DropBoxHost> {
        match &mut self.backend {
            HostBackend::DropBox(d) => Some(d),
            HostBackend::Restricted(_) => None,
        }
    }

    pub fn subscribe_requests(&self) -> watch::Receiver<Vec<PendingInviteRequest>> {
        match &self.backend {
            HostBackend::Restricted(h) => h.subscribe_requests(),
            HostBackend::DropBox(d) => d.subscribe_requests(),
        }
    }

    pub fn pending_requests(&self) -> Vec<PendingInviteRequest> {
        match &self.backend {
            HostBackend::Restricted(h) => h.pending_requests(),
            HostBackend::DropBox(d) => d.pending_requests(),
        }
    }

    pub async fn approve(
        &self,
        device: DeviceId,
        by_name: Option<&str>,
    ) -> std::result::Result<bool, String> {
        match &self.backend {
            HostBackend::Restricted(h) => h.approve(device, by_name).await,
            HostBackend::DropBox(d) => d.approve(device, by_name).await,
        }
    }

    pub async fn deny(
        &self,
        device: DeviceId,
        by_name: Option<&str>,
    ) -> std::result::Result<bool, String> {
        match &self.backend {
            HostBackend::Restricted(h) => h.deny(device, by_name).await,
            HostBackend::DropBox(d) => d.deny(device, by_name).await,
        }
    }

    pub async fn create_invite(
        &mut self,
        opts: CreateInviteOpts<'_>,
    ) -> std::result::Result<(InviteLink, InviteRecord), String> {
        match &mut self.backend {
            HostBackend::Restricted(h) => h.create_invite(opts),
            HostBackend::DropBox(d) => d.create_drop_invite(opts).await.map_err(|e| e.to_string()),
        }
    }

    pub fn progress_rx(&self) -> watch::Receiver<SyncProgressSnapshot> {
        self.progress_rx.clone()
    }

    pub async fn wait_exit(&mut self) -> Result<()> {
        match &mut self.backend {
            HostBackend::Restricted(h) => h.wait_exit().await,
            HostBackend::DropBox(_) => std::future::pending().await,
        }
    }

    /// Shut down the hosted share and its underlying [`MeshNode`].
    pub async fn shutdown(self) {
        match self.backend {
            HostBackend::Restricted(h) => {
                let node = h.node().clone();
                h.shutdown().await;
                node.shutdown().await;
            }
            HostBackend::DropBox(d) => {
                let node = d.node().clone();
                d.shutdown().await;
                node.shutdown().await;
            }
        }
    }
}

/// Revoke an offline pickup associated with `meta` on its server, if present.
///
/// Uses the locally sealed `revoke_secret` stored in `meta.sealed_revoke_secret` (and/or an
/// optional `admin_token`). Returns `Ok(true)` if a pickup was revoked on the server, or
/// `Ok(false)` if `meta` does not represent an offline pickup.
pub async fn revoke_offline_share(
    meta: &ShareMetadata,
    admin_token: Option<&str>,
    allow_dev_urls: bool,
) -> std::result::Result<bool, String> {
    if meta.role != ShareRole::Host {
        return Ok(false);
    }
    let (Some(pickup_id), Some(server_url)) = (
        meta.offline_pickup_id.as_deref(),
        meta.server_url.as_deref(),
    ) else {
        return Ok(false);
    };

    #[cfg(not(feature = "server"))]
    {
        let _ = (pickup_id, server_url, admin_token, allow_dev_urls);
        return Err(
            "revoking offline pickups requires building riftpipe with the `server` feature"
                .to_string(),
        );
    }

    #[cfg(feature = "server")]
    {
        let revoke_secret: Option<Zeroizing<[u8; 32]>> = match meta.sealed_revoke_secret.as_deref()
        {
            Some(sealed) => {
                let raw = crate::security::secrets::unseal(sealed)
                    .map_err(|e| format!("unseal offline pickup revoke secret: {e}"))?;
                let arr: [u8; 32] = raw.as_slice().try_into().map_err(|_| {
                    format!(
                        "invalid unsealed revoke secret length {} (expected 32)",
                        raw.len()
                    )
                })?;
                Some(Zeroizing::new(arr))
            }
            None => None,
        };
        pickup_client::revoke_offline_pickup(
            server_url,
            pickup_id,
            revoke_secret.as_deref(),
            admin_token,
            allow_dev_urls,
        )
        .await
        .map_err(|e| format!("revoke offline pickup failed: {e}"))?;
        Ok(true)
    }
}

/// Outcome of stopping an offline pickup share via [`stop_offline_share`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfflineStopOutcome {
    /// Host revoked the pickup on the server and removed the local share record.
    RevokedOnServer { pickup_id: String },
    /// Removed only the local share record without deleting the pickup on the server.
    RemovedLocalOnly {
        pickup_id: String,
        reason: &'static str,
    },
}

/// Stop and clean up a registered offline pickup share.
///
/// Returns `Ok(None)` if `meta` is not an offline pickup share.
/// - For [`ShareRole::Host`], revokes the pickup on the server via [`revoke_offline_share`],
///   distinguishing `Ok(true)` (`RevokedOnServer`) from `Ok(false)` (`RemovedLocalOnly`, e.g.
///   when `server_url` is absent from metadata).
/// - For [`ShareRole::Joiner`], never contacts the server or revokes the host's pickup; only
///   clears local metadata and removes the entry from `shares.toml` under [`share_registry::ShareRegistryLock`].
pub async fn stop_offline_share(
    entry: &share_registry::ShareRegistryEntry,
    meta: &mut ShareMetadata,
    server_token: Option<&str>,
    allow_dev_urls: bool,
) -> std::result::Result<Option<OfflineStopOutcome>, String> {
    let Some(pickup_id) = meta.offline_pickup_id.clone() else {
        return Ok(None);
    };

    let outcome = if meta.role == ShareRole::Host {
        if revoke_offline_share(meta, server_token, allow_dev_urls).await? {
            OfflineStopOutcome::RevokedOnServer { pickup_id }
        } else {
            OfflineStopOutcome::RemovedLocalOnly {
                pickup_id,
                reason: "server URL missing from metadata",
            }
        }
    } else {
        OfflineStopOutcome::RemovedLocalOnly {
            pickup_id,
            reason: "joiner share (server pickup left intact)",
        }
    };

    meta.offline_pickup_id = None;
    meta.sealed_revoke_secret = None;
    let _ = meta.save(&entry.state_dir);

    let reg_path = share_registry::registry_path();
    if let Ok(_lock) = share_registry::ShareRegistryLock::acquire(&reg_path) {
        if let Ok(mut reg) = share_registry::ShareRegistry::load(&reg_path) {
            if reg.remove(&entry.id).is_some() {
                let _ = reg.save(&reg_path);
            }
        }
    }

    Ok(Some(outcome))
}

#[cfg(feature = "server")]
fn decode_hex32(hex: &str, label: &str) -> std::result::Result<[u8; 32], String> {
    let bytes = data_encoding::HEXLOWER_PERMISSIVE
        .decode(hex.trim().as_bytes())
        .map_err(|e| format!("invalid hex in {label}: {e}"))?;
    bytes
        .try_into()
        .map_err(|_| format!("invalid {label} length (expected 32 bytes)"))
}

/// Errors returned by [`ShareJoinSession`] operations.
#[derive(Debug)]
pub enum ShareJoinError {
    InvalidInvite(String),
    Denied(String),
    Expired,
    Cancelled,
    Converge(ConvergeError),
    Transport(String),
    Storage(String),
    #[cfg(feature = "server")]
    Pickup(PickupClientError),
}

impl fmt::Display for ShareJoinError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInvite(msg) => write!(f, "invalid invite link: {msg}"),
            Self::Denied(msg) => write!(f, "invite denied: {msg}"),
            Self::Expired => write!(f, "invite expired"),
            Self::Cancelled => write!(f, "join cancelled"),
            Self::Converge(e) => write!(f, "{e}"),
            Self::Transport(msg) => write!(f, "transport error: {msg}"),
            Self::Storage(msg) => write!(f, "storage error: {msg}"),
            #[cfg(feature = "server")]
            Self::Pickup(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ShareJoinError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Converge(e) => Some(e),
            #[cfg(feature = "server")]
            Self::Pickup(e) => Some(e),
            _ => None,
        }
    }
}

/// Result of [`ShareJoinSession::join_auto`]: either a live P2P/server-backed sync session
/// or a completed one-shot offline E2EE pickup.
pub enum ShareJoinOutcome {
    Live(ShareJoinSession),
    #[cfg(feature = "server")]
    OfflinePickedUp(ClaimedPickupSummary),
}

/// Options for joining or resuming a share via [`ShareJoinSession`].
#[derive(Clone, Debug)]
pub struct ShareJoinOptions {
    /// `Some("inv1....")` for a fresh join; `None` for `--resume` from persisted sealed ticket.
    pub invite_link: Option<String>,
    pub target: ContentTarget,
    /// Display name sent in the invite request and stored as the share label.
    pub name: Option<String>,
    pub state_dir: Option<PathBuf>,
    pub discovery: DiscoveryConfig,
    pub iroh_net: Option<IrohNet>,
    pub relay_only: bool,
    pub allowed_relays: Vec<Url>,
    pub path_filter: Option<PathFilter>,
    pub large_file_threshold: Option<u64>,
    pub once: bool,
    pub converge: ConvergeOpts,
    /// Optional explicit/configured server URL to check for an offline pickup.
    pub server_url: Option<String>,
    /// Allow loopback/dev HTTP server URLs (`http://127.0.0.1:...`).
    pub allow_dev_urls: bool,
}

impl ShareJoinOptions {
    /// Default join options for `invite_link` and `target`.
    pub fn new(invite_link: Option<String>, target: ContentTarget) -> Self {
        Self {
            invite_link,
            target,
            name: None,
            state_dir: None,
            discovery: DiscoveryConfig::default(),
            iroh_net: None,
            relay_only: false,
            allowed_relays: Vec::new(),
            path_filter: None,
            large_file_threshold: None,
            once: false,
            converge: ConvergeOpts::default(),
            server_url: None,
            allow_dev_urls: false,
        }
    }
}

/// A live joiner share session running gossip sync on an external [`StateLayout`].
pub struct ShareJoinSession {
    node: MeshNode,
    layout: StateLayout,
    meta: ShareMetadata,
    confirm_rx: watch::Receiver<SyncConfirmSnapshot>,
    progress_rx: watch::Receiver<SyncProgressSnapshot>,
    shutdown_tx: watch::Sender<bool>,
    mesh_task: Option<JoinHandle<Result<()>>>,
    _watcher: Option<RecommendedWatcher>,
}

impl Drop for ShareJoinSession {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl ShareJoinSession {
    /// Redeem an `inv1.` invite link, persist the sealed reconnect ticket in `share.toml`,
    /// and register the share in `shares.toml`.
    pub async fn redeem_invite(
        opts: &ShareJoinOptions,
        on_safety_code: impl FnOnce(&str),
    ) -> std::result::Result<(String, ShareMetadata, PathBuf), ShareJoinError> {
        let link_str = opts
            .invite_link
            .as_deref()
            .ok_or_else(|| ShareJoinError::InvalidInvite("missing invite link".into()))?;
        InviteLink::parse(link_str).ok_or_else(|| {
            ShareJoinError::InvalidInvite("expected an inv1.<key>.<board>.<expires> link".into())
        })?;
        if opts.relay_only || !opts.allowed_relays.is_empty() {
            return Err(ShareJoinError::Transport(
                "relay_only and allowed_relays are not supported during inv1. invite redemption; redeem without relay_only/allowed_relays or resume with a sealed ticket"
                    .into(),
            ));
        }

        let target = opts
            .target
            .validate_and_prepare()
            .map_err(|e| ShareJoinError::Storage(format!("invalid target: {e}")))?;
        let share_id = StateLayout::derive_share_id(&target);
        let state_dir = match &opts.state_dir {
            Some(sd) => sd.clone(),
            None => StateLayout::default_state_dir(&share_id)
                .map_err(|e| ShareJoinError::Storage(format!("resolve state_dir: {e}")))?,
        };
        StateLayout::external(target.clone(), &state_dir)
            .ensure_state_dir()
            .map_err(|e| {
                ShareJoinError::Storage(format!("create state_dir {}: {e}", state_dir.display()))
            })?;

        let device_key = mesh::load_or_create_device(&state_dir)
            .map_err(|e| ShareJoinError::Storage(format!("load device key: {e}")))?;
        let display_name = opts
            .name
            .clone()
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| "peer".to_string());

        let joiner = InviteJoiner::start(InviteJoinConfig {
            link: link_str.to_string(),
            name: display_name,
            device_key,
            discovery: opts.discovery.clone(),
            iroh_net: opts.iroh_net.clone(),
        })
        .await
        .map_err(ShareJoinError::Transport)?;

        on_safety_code(joiner.safety_code());

        let ticket = match joiner.wait().await {
            InviteOutcome::Approved { link, .. } => link,
            InviteOutcome::Denied { by_name } => {
                let reason = if by_name.is_empty() {
                    "invite denied or exhausted".to_string()
                } else {
                    format!("invite denied by {by_name}")
                };
                return Err(ShareJoinError::Denied(reason));
            }
            InviteOutcome::Revoked => {
                return Err(ShareJoinError::Denied("invite was revoked".into()));
            }
            InviteOutcome::Expired => return Err(ShareJoinError::Expired),
        };

        let decoded = mesh::decode_ticket(&ticket)
            .ok_or_else(|| ShareJoinError::Transport("approved board ticket is invalid".into()))?;
        let board_id = hex_bytes(&board_id_of(&decoded.board.topic()));
        let (target_path, target_kind) = target_path_and_kind(&target);

        let existing_meta = ShareMetadata::load(&state_dir).ok().flatten();
        let created_at_ms = existing_meta
            .as_ref()
            .map_or_else(now_ms, |m| m.created_at_ms);
        let service_installed = existing_meta
            .as_ref()
            .is_some_and(|m| m.service_installed);
        let service_label = existing_meta.and_then(|m| m.service_label);

        let mut meta = ShareMetadata {
            version: 1,
            id: share_id,
            name: opts.name.clone(),
            role: ShareRole::Joiner,
            target_path,
            target_kind,
            mode: ShareMode::Rw.as_str().to_string(),
            board_id,
            created_at_ms,
            sealed_ticket: None,
            service_installed,
            service_label,
            server_url: opts.server_url.clone(),
            offline_pickup_id: None,
            sealed_revoke_secret: None,
        };
        meta.set_ticket(&ticket)
            .map_err(|e| ShareJoinError::Storage(format!("seal reconnect ticket: {e}")))?;
        share_registry::register_share(&meta, &state_dir)
            .map_err(|e| ShareJoinError::Storage(format!("register joined share: {e}")))?;

        Ok((ticket, meta, state_dir))
    }

    /// Start the joiner's live gossip sync loop for an already-redeemed `ticket` and `meta`.
    pub async fn start_sync(
        opts: ShareJoinOptions,
        ticket: String,
        meta: ShareMetadata,
        state_dir: PathBuf,
    ) -> std::result::Result<Self, ShareJoinError> {
        let target = opts
            .target
            .validate_and_prepare()
            .map_err(|e| ShareJoinError::Storage(format!("invalid target: {e}")))?;
        let layout = StateLayout::external(target, state_dir);
        layout
            .ensure_state_dir()
            .map_err(|e| ShareJoinError::Storage(format!("ensure state_dir: {e}")))?;

        let decoded = mesh::decode_ticket(&ticket)
            .ok_or_else(|| ShareJoinError::Transport("invalid board ticket".into()))?;
        let device_key = mesh::load_or_create_device(layout.state_dir())
            .map_err(|e| ShareJoinError::Storage(format!("load device key: {e}")))?;
        let endpoint_key = mesh::load_or_create_endpoint_key(layout.state_dir())
            .map_err(|e| ShareJoinError::Storage(format!("load endpoint key: {e}")))?;

        let mut peer = TreePeer::new();
        peer.set_layout(layout.clone());
        peer.set_sync_mode(SyncMode::ReadWrite);
        if let Some(ref filter) = opts.path_filter {
            peer.set_path_filter(filter.clone());
        }
        if let Some(threshold) = opts.large_file_threshold {
            peer.set_large_file_threshold(threshold);
        }
        peer.set_allow_dev_urls(opts.allow_dev_urls);

        // Open the control tailer BEFORE taking `.riftpipe-peer.lock` so any command
        // (e.g. `stop`) appended as soon as `peer_running` turns true is never missed.
        let control = crate::sync::control::Control::open(layout.state_dir());
        peer.lock_mesh_tree(layout.content_root())
            .map_err(|e| ShareJoinError::Storage(format!("lock mesh tree: {e}")))?;
        peer.set_board(BoardBinding::from_secret(&decoded.board));
        peer.lock_recovery_namespace(layout.content_root())
            .map_err(|e| ShareJoinError::Storage(format!("lock recovery namespace: {e}")))?;
        peer.set_identity(device_key, true);
        let restore = peer.restore_auth(layout.content_root());
        let mark = mesh::read_auth_mark(layout.state_dir());
        mesh::check_restricted_resume(
            layout.state_dir(),
            false,
            &restore,
            peer.founder(),
            peer.device_id(),
            mark,
        )
        .map_err(|e| ShareJoinError::Storage(format!("auth resume check failed: {e}")))?;
        peer.track_auth_mark();
        peer.recover_auth(layout.content_root())
            .map_err(|e| ShareJoinError::Storage(format!("recover auth: {e}")))?;
        mesh::apply_role_sync_mode(&mut peer);

        let node = MeshNode::bind(MeshNodeConfig {
            secret_key: Some(endpoint_key),
            discovery: opts.discovery,
            iroh_net: opts.iroh_net,
            relay_only: opts.relay_only,
            allowed_relays: opts.allowed_relays,
            online_timeout: Duration::from_secs(10),
        })
        .await
        .map_err(|e| ShareJoinError::Transport(format!("bind joiner node: {e}")))?;

        let server_hint = decoded.server_hint(opts.allow_dev_urls);
        let peers = mesh::load_peer_book(layout.state_dir(), decoded.board.topic());
        let conn = match node
            .join_topic(TopicJoinOpts {
                board: decoded.board,
                bootstrap: Some(decoded.addr),
                peers,
                discovery: None,
            })
            .await
        {
            Ok(c) => c,
            Err(e) => {
                node.shutdown().await;
                return Err(ShareJoinError::Transport(format!("join topic: {e}")));
            }
        };

        let effective_filter = opts
            .path_filter
            .clone()
            .unwrap_or_else(PathFilter::allow_all);
        let (watcher, watch_rx) = watch_target_filtered(layout.target(), effective_filter);
        let poll = watcher.is_none();

        let (confirm_tx, confirm_rx) = mesh::confirm_channel();
        let (progress_tx, progress_rx) = mesh::progress_channel();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let mut run_opts = RunOpts::new()
            .with_mode(peer.sync_mode().clone())
            .with_watch(watch_rx)
            .with_poll(poll)
            .with_allow_dev_urls(opts.allow_dev_urls)
            .with_state_dir(layout.state_dir().to_path_buf())
            .with_shutdown_watch(shutdown_rx)
            .with_control(control)
            .with_confirm(confirm_tx)
            .with_progress(progress_tx);
        if let Some(hint) = server_hint {
            run_opts = run_opts
                .with_server_hint(hint)
                .with_fresh_invite(opts.invite_link.is_some());
        }
        if let Some(filter) = opts.path_filter {
            run_opts = run_opts.with_path_filter(filter);
        }
        if let Some(threshold) = opts.large_file_threshold {
            run_opts = run_opts.with_large_file_threshold(threshold);
        }

        let content_root = layout.content_root().to_path_buf();
        let mesh_task = tokio::spawn(async move {
            mesh::run_with(conn, &content_root, &mut peer, run_opts).await
        });

        Ok(Self {
            node,
            layout,
            meta,
            confirm_rx,
            progress_rx,
            shutdown_tx,
            mesh_task: Some(mesh_task),
            _watcher: watcher,
        })
    }

    /// Automatically join either an offline E2EE pickup (if an embedded or configured server URL
    /// hosts a pickup for `opts.invite_link`) or fall through to live P2P/server-backed sync via
    /// [`ShareJoinSession::join_and_sync`].
    ///
    /// Security invariants:
    /// - Malformed or disallowed embedded server URLs fail closed immediately.
    /// - `404 NotFound` falls through to live P2P `inv1.` join **only** when the server URL was
    ///   not embedded in the invite link (e.g. a user has a default server in `config.toml` and
    ///   joins a live host via a bare `inv1.` link). Embedded URLs fail closed on `404`.
    /// - `Gone`, `Crypto`, `InvalidServerUrl`, `Unauthorized`, and `Io` errors always fail closed.
    pub async fn join_auto(
        opts: ShareJoinOptions,
        on_safety_code: impl FnOnce(&str),
    ) -> std::result::Result<ShareJoinOutcome, ShareJoinError> {
        #[cfg(feature = "server")]
        if let Some(ref raw_link) = opts.invite_link {
            let embedded_url = extract_invite_server_url(raw_link, opts.allow_dev_urls)
                .map_err(|e| ShareJoinError::Pickup(PickupClientError::from(e)))?;
            let url_was_embedded = embedded_url.is_some();
            let candidate_server_url = opts
                .server_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or(embedded_url);

            if let Some(server_url) = candidate_server_url {
                if let Some(invite) = InviteLink::parse(raw_link) {
                    let target = opts
                        .target
                        .validate_and_prepare()
                        .map_err(|e| ShareJoinError::Storage(format!("invalid target: {e}")))?;
                    let share_id = StateLayout::derive_share_id(&target);
                    let state_dir = match &opts.state_dir {
                        Some(sd) => sd.clone(),
                        None => StateLayout::default_state_dir(&share_id)
                            .map_err(|e| ShareJoinError::Storage(format!("resolve state_dir: {e}")))?,
                    };
                    StateLayout::external(target.clone(), &state_dir)
                        .ensure_state_dir()
                        .map_err(|e| {
                            ShareJoinError::Storage(format!(
                                "create state_dir {}: {e}",
                                state_dir.display()
                            ))
                        })?;

                    let now = now_ms();
                    match pickup_client::claim_offline_pickup(
                        &server_url,
                        &invite,
                        &target,
                        &state_dir,
                        opts.allow_dev_urls,
                        now,
                    )
                    .await
                    {
                        Ok(summary) => {
                            let target_kind = match summary.target_kind {
                                PickupTargetKind::Dir => ShareTargetKind::Dir,
                                PickupTargetKind::File { .. } => ShareTargetKind::File,
                            };
                            let meta = ShareMetadata {
                                version: 1,
                                id: share_id,
                                name: opts.name.clone().or_else(|| summary.share_name.clone()),
                                role: ShareRole::Joiner,
                                target_path: summary.target_path.clone(),
                                target_kind,
                                mode: summary.share_mode.as_str().to_string(),
                                board_id: hex_bytes(&summary.board_id),
                                created_at_ms: now,
                                sealed_ticket: None,
                                service_installed: false,
                                service_label: None,
                                server_url: Some(summary.server_url.clone()),
                                offline_pickup_id: Some(summary.pickup_id_hex.clone()),
                                sealed_revoke_secret: None,
                            };
                            share_registry::register_share(&meta, &state_dir).map_err(|e| {
                                ShareJoinError::Storage(format!(
                                    "register offline pickup share: {e}"
                                ))
                            })?;
                            return Ok(ShareJoinOutcome::OfflinePickedUp(summary));
                        }
                        Err(PickupClientError::NotFound) if !url_was_embedded => {
                            // Bare `inv1.` with a configured default server that does not have
                            // an offline pickup for this invite: fall through to live P2P join.
                        }
                        Err(PickupClientError::NotFound) => {
                            return Err(ShareJoinError::InvalidInvite(
                                "offline pickup not found on server (expired, revoked, or already claimed)"
                                    .to_string(),
                            ));
                        }
                        Err(err) => {
                            return Err(ShareJoinError::Pickup(err));
                        }
                    }
                }
            }
        }

        Self::join_and_sync(opts, on_safety_code)
            .await
            .map(ShareJoinOutcome::Live)
    }

    /// Join a share (redeeming `opts.invite_link`) or resume an existing joined share
    /// (`opts.invite_link == None`, unsealing `sealed_ticket` from `<state_dir>/share.toml`)
    /// and start live sync.
    pub async fn join_and_sync(
        opts: ShareJoinOptions,
        on_safety_code: impl FnOnce(&str),
    ) -> std::result::Result<Self, ShareJoinError> {
        if opts.invite_link.is_some() {
            let (ticket, meta, state_dir) = Self::redeem_invite(&opts, on_safety_code).await?;
            Self::start_sync(opts, ticket, meta, state_dir).await
        } else {
            let state_dir = match &opts.state_dir {
                Some(sd) => sd.clone(),
                None => {
                    let target = opts
                        .target
                        .validate_and_prepare()
                        .map_err(|e| ShareJoinError::Storage(format!("invalid target: {e}")))?;
                    let share_id = StateLayout::derive_share_id(&target);
                    StateLayout::default_state_dir(&share_id)
                        .map_err(|e| ShareJoinError::Storage(format!("resolve state_dir: {e}")))?
                }
            };
            let meta = ShareMetadata::load(&state_dir)
                .map_err(|e| ShareJoinError::Storage(format!("load share.toml: {e}")))?
                .ok_or_else(|| {
                    ShareJoinError::Storage(format!(
                        "no share metadata found in {}",
                        state_dir.display()
                    ))
                })?;
            let ticket = meta
                .unseal_ticket()
                .map_err(|e| ShareJoinError::Storage(format!("unseal reconnect ticket: {e}")))?
                .ok_or_else(|| {
                    ShareJoinError::Storage(format!(
                        "no saved reconnect ticket in {}",
                        state_dir.display()
                    ))
                })?;
            Self::start_sync(opts, ticket, meta, state_dir).await
        }
    }

    /// Wait until initial sync converges according to `converge` without shutting down.
    /// Call [`ShareJoinSession::shutdown`] afterwards to release resources cleanly.
    pub async fn wait_converged(
        &mut self,
        converge: &ConvergeOpts,
    ) -> std::result::Result<SyncProgressSnapshot, ShareJoinError> {
        wait_converged(
            &mut self.confirm_rx,
            &mut self.progress_rx,
            converge.clone(),
        )
        .await
        .map_err(ShareJoinError::Converge)
    }

    /// Wait until initial sync converges according to `converge`, then shut down cleanly
    /// (even if convergence fails or times out).
    pub async fn wait_once(
        mut self,
        converge: &ConvergeOpts,
    ) -> std::result::Result<SyncProgressSnapshot, ShareJoinError> {
        let res = self.wait_converged(converge).await;
        self.shutdown().await;
        res
    }

    pub fn progress_rx(&self) -> watch::Receiver<SyncProgressSnapshot> {
        self.progress_rx.clone()
    }

    pub fn meta(&self) -> &ShareMetadata {
        &self.meta
    }

    pub fn layout(&self) -> &StateLayout {
        &self.layout
    }

    /// Wait until the background mesh sync task exits on its own.
    pub async fn wait_exit(&mut self) -> Result<()> {
        let Some(task) = self.mesh_task.as_mut() else {
            return Ok(());
        };
        let out = task.await;
        self.mesh_task = None;
        match out {
            Ok(res) => res,
            Err(e) => Err(anyerr(format!("mesh task panicked: {e}"))),
        }
    }

    /// Cooperatively shut down the sync loop and underlying [`MeshNode`].
    pub async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(task) = self.mesh_task.take() {
            let _ = task.await;
        }
        self.node.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_duration_ms_handles_units_and_rejects_invalid() {
        assert_eq!(parse_duration_ms("500ms").unwrap(), 500);
        assert_eq!(parse_duration_ms("30s").unwrap(), 30_000);
        assert_eq!(parse_duration_ms("15m").unwrap(), 900_000);
        assert_eq!(parse_duration_ms("72h").unwrap(), DEFAULT_INVITE_TTL_MS);
        assert_eq!(parse_duration_ms("2d").unwrap(), 2 * 86_400_000);
        assert_eq!(parse_duration_ms("45").unwrap(), 45_000);
        assert!(parse_duration_ms("").is_err());
        assert!(parse_duration_ms("0s").is_err());
        assert!(parse_duration_ms("abc").is_err());
    }

    #[test]
    fn resolve_join_target_distinguishes_dirs_and_files() {
        let root = std::env::temp_dir().join(format!(
            "riftpipe-resolve-join-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let existing_dir = root.join("existing_dir");
        let existing_file = root.join("existing.txt");
        std::fs::create_dir_all(&existing_dir).unwrap();
        std::fs::write(&existing_file, b"hi").unwrap();

        assert_eq!(
            resolve_join_target(None, false, "shared", &root).unwrap(),
            ContentTarget::Dir(root.join("shared"))
        );
        assert_eq!(
            resolve_join_target(Some(Path::new("existing_dir")), false, "shared", &root).unwrap(),
            ContentTarget::Dir(existing_dir.clone())
        );
        assert_eq!(
            resolve_join_target(Some(Path::new("existing.txt")), false, "shared", &root).unwrap(),
            ContentTarget::File(existing_file.clone())
        );
        assert_eq!(
            resolve_join_target(Some(Path::new("newfile.md")), false, "shared", &root).unwrap(),
            ContentTarget::File(root.join("newfile.md"))
        );
        assert_eq!(
            resolve_join_target(Some(Path::new("newdir")), false, "shared", &root).unwrap(),
            ContentTarget::Dir(root.join("newdir"))
        );
        assert_eq!(
            resolve_join_target(Some(Path::new("out/")), false, "shared", &root).unwrap(),
            ContentTarget::Dir(root.join("out/"))
        );
        assert_eq!(
            resolve_join_target(Some(Path::new("noext")), true, "shared", &root).unwrap(),
            ContentTarget::File(root.join("noext"))
        );
        assert!(resolve_join_target(Some(&existing_dir), true, "shared", &root).is_err());
        assert!(resolve_join_target(Some(Path::new("out/")), true, "shared", &root).is_err());
        assert!(resolve_join_target(None, true, "shared", &root).is_err());
        for bad in ["", ".", "..", "../x", "a/b", "a\\b", "/abs"] {
            assert!(
                resolve_join_target(None, false, bad, &root).is_err(),
                "default_dir_name {bad:?} must be rejected"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn ensure_state_dir_sets_0700_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "riftpipe-state-dir-perm-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let content_dir = root.join("content");
        let state_dir = root.join("state");
        std::fs::create_dir_all(&content_dir).unwrap();

        let layout = StateLayout::external(ContentTarget::Dir(content_dir), &state_dir);
        layout.ensure_state_dir().expect("ensure_state_dir");
        let mode = std::fs::metadata(&state_dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "state_dir mode should be 0o700, got {:o}", mode & 0o777);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn share_join_session_wait_exit_is_cancellation_safe() {
        let root = std::env::temp_dir().join(format!(
            "riftpipe-join-wait-exit-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let content = root.join("content");
        let state = root.join("state");
        std::fs::create_dir_all(&content).unwrap();
        std::fs::create_dir_all(&state).unwrap();

        let node = MeshNode::bind(MeshNodeConfig {
            secret_key: None,
            discovery: DiscoveryConfig {
                pkarr_relays: Some(Vec::new()),
                ..Default::default()
            },
            iroh_net: None,
            relay_only: false,
            allowed_relays: Vec::new(),
            online_timeout: Duration::from_millis(50),
        })
        .await
        .expect("bind MeshNode");

        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<Result<()>>();
        let mesh_task = tokio::spawn(async move { done_rx.await.unwrap_or(Ok(())) });
        let (_confirm_tx, confirm_rx) = watch::channel(SyncConfirmSnapshot::default());
        let (_progress_tx, progress_rx) = watch::channel(SyncProgressSnapshot::default());
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);

        let mut session = ShareJoinSession {
            node,
            layout: StateLayout::external(ContentTarget::Dir(content), &state),
            meta: ShareMetadata {
                version: 1,
                id: "test-join".to_string(),
                name: None,
                role: ShareRole::Joiner,
                target_path: root.join("content"),
                target_kind: ShareTargetKind::Dir,
                mode: ShareMode::Rw.as_str().to_string(),
                board_id: "00".to_string(),
                created_at_ms: 0,
                sealed_ticket: None,
                service_installed: false,
                service_label: None,
                server_url: None,
                offline_pickup_id: None,
                sealed_revoke_secret: None,
            },
            confirm_rx,
            progress_rx,
            shutdown_tx,
            mesh_task: Some(mesh_task),
            _watcher: None,
        };

        // Cancel a first wait_exit() future via tokio::select!.
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            res = session.wait_exit() => {
                panic!("wait_exit should not resolve before task completes: {res:?}");
            }
        }

        // A second poll must still wait rather than returning Ok(()) immediately.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), session.wait_exit())
                .await
                .is_err(),
            "cancelled wait_exit must not detach mesh_task"
        );

        // Once the task completes with an error, wait_exit must observe that exact result.
        done_tx.send(Err(anyerr("boom"))).unwrap();
        let err = session.wait_exit().await.expect_err("expected task error");
        assert!(err.to_string().contains("boom"), "unexpected error: {err}");

        // Subsequent wait_exit after completion returns Ok(()).
        session.wait_exit().await.expect("second wait_exit after completion");
        session.shutdown().await;
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn drop_mode_rejects_file_multi_use_and_server() {
        let root = std::env::temp_dir().join(format!(
            "riftpipe-share-session-drop-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("dir");
        let file = root.join("file.txt");
        let state_dir = root.join("state");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&file, b"hello").unwrap();

        let mut opts_file = ShareHostOptions::new(ContentTarget::File(file));
        opts_file.mode = ShareMode::Drop;
        opts_file.state_dir = Some(state_dir.clone());
        let err = ShareHostSession::start(opts_file)
            .await
            .err()
            .expect("drop mode must reject file target");
        assert!(err.contains("directory"), "unexpected err: {err}");
        assert!(!state_dir.exists(), "must fail before touching state_dir");

        for bad_uses in [Some(2), None] {
            let mut opts_uses = ShareHostOptions::new(ContentTarget::Dir(dir.clone()));
            opts_uses.mode = ShareMode::Drop;
            opts_uses.max_uses = bad_uses;
            opts_uses.state_dir = Some(state_dir.clone());
            let err = ShareHostSession::start(opts_uses)
                .await
                .err()
                .expect("drop mode must reject max_uses != Some(1)");
            assert!(err.contains("max-uses 1"), "unexpected err: {err}");
            assert!(!state_dir.exists(), "must fail before touching state_dir");
        }

        let mut opts_srv = ShareHostOptions::new(ContentTarget::Dir(dir));
        opts_srv.mode = ShareMode::Drop;
        opts_srv.server_url = Some("https://relay.example.com".to_string());
        opts_srv.state_dir = Some(state_dir.clone());
        let err = ShareHostSession::start(opts_srv)
            .await
            .err()
            .expect("drop mode must reject --server");
        assert!(err.contains("--server"), "unexpected err: {err}");
        assert!(!state_dir.exists(), "must fail before touching state_dir");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_role_sync_mode_enforces_viewer_sink_and_drop_source() {
        use riftpipe_core::security::identity::{BoardBinding, DeviceKey, Role};

        let founder = DeviceKey::from_seed(&[42u8; 32]);
        let member = DeviceKey::generate();
        let viewer = DeviceKey::generate();
        let dropper = DeviceKey::generate();

        let make_peer = |key: DeviceKey, role: Role, drop_prefix: Option<&str>| -> TreePeer {
            let key_id = key.id();
            let grant = match (role, drop_prefix) {
                (Role::Drop, Some(pfx)) => founder.grant_drop(key_id, pfx.to_string(), [1; 16]),
                _ => founder.grant(key_id, role, [1; 16]),
            };

            let mut p = TreePeer::new();
            p.set_board(BoardBinding::legacy([9u8; 32]));
            p.set_identity(key, true);
            assert!(p.add_trust(founder.genesis()));
            assert!(p.add_trust(grant));
            p
        };

        // Viewer -> SyncMode::sink()
        let mut p_viewer = make_peer(viewer, Role::Viewer, None);
        assert_eq!(p_viewer.my_role(), Some(Role::Viewer));
        assert!(mesh::apply_role_sync_mode(&mut p_viewer));
        assert!(p_viewer.sync_mode().is_sink());
        assert!(!mesh::apply_role_sync_mode(&mut p_viewer), "idempotent once set");

        // Drop -> SyncMode::source()
        let mut p_drop = make_peer(dropper, Role::Drop, Some("drop-12345678/"));
        assert_eq!(p_drop.my_role(), Some(Role::Drop));
        assert!(mesh::apply_role_sync_mode(&mut p_drop));
        assert!(p_drop.sync_mode().is_source());
        assert!(!mesh::apply_role_sync_mode(&mut p_drop), "idempotent once set");

        // Member -> stays SyncMode::ReadWrite
        let mut p_member = make_peer(member, Role::Member, None);
        assert_eq!(p_member.my_role(), Some(Role::Member));
        assert!(!mesh::apply_role_sync_mode(&mut p_member));
        assert!(matches!(p_member.sync_mode(), SyncMode::ReadWrite));
    }
}
