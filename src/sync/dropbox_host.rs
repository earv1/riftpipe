//! Blind drop-box host coordinator ([`DropBoxHost`]).
//!
//! Each drop invite runs on its own isolated [`AccessMode::Restricted`] board topic
//! under `<state_dir>/drop_channels/<invite_id_hex>/`, sharing the host's single
//! [`MeshNode`] endpoint.
//!
//! Strict blindness invariant:
//! - Every drop channel runs with [`SyncMode::sink`] (zero outbound data mutations,
//!   never broadcasts `full_state()`).
//! - Every drop channel skips `peer.seed(target_dir)` (`RunOpts::with_skip_seed(true)`)
//!   and attaches NO filesystem watcher or rescan poll on `target_dir`, so pre-existing
//!   host files never enter any drop channel's `Syncer` or epoch key.
//! - Inbound `Role::Drop` writes are validated by `AuthSession::admit_content`,
//!   `Syncer::receive_drop`, and symlink-safe path checks before writing into
//!   `<target_dir>/<drop-prefix>/<rel_path>`.
//! - `BlobAuth` on each drop channel only includes devices where `role.can_read()` is
//!   true (i.e., only the host's own `Role::Admin` device), so droppers can never fetch
//!   blobs from the host while the host can fetch large dropped blobs from the dropper.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use iroh::EndpointAddr;
use riftpipe_core::security::crypto::BoardSecret;
use riftpipe_core::security::epoch::AccessMode;
use riftpipe_core::security::identity::{is_valid_drop_prefix, BoardBinding, DeviceId, Role};
use riftpipe_core::security::invite::{InviteId, InviteLink, InviteRecord};
use riftpipe_core::sync::confirm::SyncConfirmSnapshot;
use riftpipe_core::sync::filter::PathFilter;
use riftpipe_core::sync::mode::SyncMode;
use riftpipe_core::sync::progress::SyncProgressSnapshot;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::net::{anyerr, Result};
use crate::security::invite::{
    create_invite_with_opts, list_live_invites, load_auth_session, revoke_invite_on_disk,
    CreateInviteOpts, InviteHost, InviteHostConfig, InviteSummary, PendingInviteRequest,
};
use crate::sync::control;
use crate::sync::layout::{ContentTarget, StateLayout};
use crate::sync::mesh::{
    self, check_restricted_resume, encode_ticket, found_restricted_host, load_or_create_device,
    load_or_create_host, read_auth_mark, HostFile, RunOpts,
};
use crate::sync::mesh_node::MeshNode;
use crate::sync::status::SyncTracker;
use crate::sync::tree::{atomic_write, TreePeer};

const DROP_CHANNELS_DIR: &str = "drop_channels";
const CHANNELS_MANIFEST_FILE: &str = "channels.json";
const MANIFEST_VERSION: u32 = 1;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn hex_invite_id(id: &InviteId) -> String {
    data_encoding::HEXLOWER.encode(id)
}

fn parse_hex_invite_id(hex: &str) -> Option<InviteId> {
    let bytes = data_encoding::HEXLOWER_PERMISSIVE.decode(hex.as_bytes()).ok()?;
    let id: InviteId = bytes.try_into().ok()?;
    Some(id)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DropChannelsManifest {
    version: u32,
    channels: Vec<String>,
}

impl Default for DropChannelsManifest {
    fn default() -> Self {
        Self {
            version: MANIFEST_VERSION,
            channels: Vec::new(),
        }
    }
}

/// Configuration for starting a [`DropBoxHost`] on a shared [`MeshNode`].
pub struct DropBoxHostConfig {
    /// Destination directory where dropped files are written under `<target_dir>/<drop-prefix>/`.
    pub target_dir: PathBuf,
    /// Explicit machine-local state directory; `None` derives
    /// `<data_home>/riftpipe/shares/<share_id>/`.
    pub state_dir: Option<PathBuf>,
    /// Optional logical share id used when `state_dir` is `None`.
    pub share_id: Option<String>,
    /// Display name included in signed invite answers ("Approved by …").
    pub by_name: String,
    /// Optional `TicketV2` extensions included in sealed invite links.
    pub exts: Vec<(u8, Vec<u8>)>,
    /// Optional symmetric [`PathFilter`] for ignoring/including paths (`None` uses
    /// [`PathFilter::allow_all`]).
    pub path_filter: Option<PathFilter>,
    /// Optional override for the large-file blob threshold (bytes).
    /// `None` uses [`riftpipe_core::sync::blob::DEFAULT_LARGE_FILE_THRESHOLD`].
    pub large_file_threshold: Option<u64>,
    /// Optional reactive watch channel for live sync progress snapshots.
    pub progress_tx: Option<watch::Sender<SyncProgressSnapshot>>,
}

impl DropBoxHostConfig {
    /// Create a default configuration for `target_dir` (`"host"`).
    pub fn new(target_dir: PathBuf) -> Self {
        Self {
            target_dir,
            state_dir: None,
            share_id: None,
            by_name: "host".to_string(),
            exts: Vec::new(),
            path_filter: None,
            large_file_threshold: None,
            progress_tx: None,
        }
    }
}

struct DropChannel {
    invite_id: InviteId,
    channel_dir: PathBuf,
    host: HostFile,
    invite_host: Option<InviteHost>,
    shutdown_tx: watch::Sender<bool>,
    mesh_task: Option<JoinHandle<Result<()>>>,
    req_forward_task: Option<JoinHandle<()>>,
    #[cfg_attr(not(test), allow(dead_code))]
    confirm_rx: watch::Receiver<SyncConfirmSnapshot>,
}

impl Drop for DropChannel {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(t) = self.req_forward_task.take() {
            t.abort();
        }
    }
}

impl DropChannel {
    async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(t) = self.req_forward_task.take() {
            t.abort();
        }
        if let Some(ih) = self.invite_host.take() {
            ih.shutdown().await;
        }
        if let Some(task) = self.mesh_task.take() {
            let _ = task.await;
        }
    }
}

/// Blind drop-box host coordinator running one isolated [`AccessMode::Restricted`]
/// topic per drop invite on a shared [`MeshNode`].
pub struct DropBoxHost {
    node: MeshNode,
    layout: StateLayout,
    by_name: String,
    exts: Vec<(u8, Vec<u8>)>,
    path_filter: Option<PathFilter>,
    large_file_threshold: Option<u64>,
    progress_tx: Option<watch::Sender<SyncProgressSnapshot>>,
    channels: HashMap<InviteId, DropChannel>,
    pending_by_channel: Arc<Mutex<HashMap<InviteId, Vec<PendingInviteRequest>>>>,
    requests_tx: Arc<watch::Sender<Vec<PendingInviteRequest>>>,
    host_shutdown_tx: watch::Sender<bool>,
    control_task: Option<JoinHandle<Result<()>>>,
    sync_tracker: Option<SyncTracker>,
}

impl Drop for DropBoxHost {
    fn drop(&mut self) {
        let _ = self.host_shutdown_tx.send(true);
        if let Some(t) = self.control_task.take() {
            t.abort();
        }
    }
}

impl DropBoxHost {
    /// Start (or resume) a blind drop-box host on `node` according to `cfg`.
    ///
    /// Resuming on an existing `state_dir` reloads and restarts all persisted drop
    /// channels listed in `<state_dir>/drop_channels/channels.json`.
    pub async fn start(node: MeshNode, cfg: DropBoxHostConfig) -> Result<Self> {
        let target = ContentTarget::Dir(cfg.target_dir).validate_and_prepare()?;
        let state_dir = match cfg.state_dir {
            Some(sd) => sd,
            None => {
                let share_id = cfg
                    .share_id
                    .unwrap_or_else(|| StateLayout::derive_share_id(&target));
                StateLayout::default_state_dir(&share_id).map_err(anyerr)?
            }
        };
        let layout = StateLayout::external(target, state_dir);
        layout.ensure_state_dir().map_err(anyerr)?;
        std::fs::create_dir_all(Self::channels_root(layout.state_dir())).map_err(anyerr)?;

        let mut sync_tracker = SyncTracker::start(
            layout.state_dir(),
            control::lock_peer(layout.state_dir()),
            control::unix_now_secs(),
            0,
            None,
        );
        sync_tracker.save();

        let (host_shutdown_tx, mut host_shutdown_rx) = watch::channel(false);
        let mut host_control = control::Control::open(layout.state_dir());
        let control_task = tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_millis(250));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    changed = host_shutdown_rx.changed() => {
                        if changed.is_err() || *host_shutdown_rx.borrow() {
                            return Ok(());
                        }
                    }
                    _ = tick.tick() => {
                        for cmd in host_control.poll() {
                            if matches!(cmd, control::Command::Stop) {
                                return Ok(());
                            }
                        }
                    }
                }
            }
        });

        let (requests_tx, _requests_rx) = watch::channel(Vec::new());
        let mut this = Self {
            node,
            layout,
            by_name: cfg.by_name,
            exts: cfg.exts,
            path_filter: cfg.path_filter,
            large_file_threshold: cfg.large_file_threshold,
            progress_tx: cfg.progress_tx,
            channels: HashMap::new(),
            pending_by_channel: Arc::new(Mutex::new(HashMap::new())),
            requests_tx: Arc::new(requests_tx),
            host_shutdown_tx,
            control_task: Some(control_task),
            sync_tracker: Some(sync_tracker),
        };

        // Reload persisted drop channels on resume.
        let manifest = this.load_manifest()?;
        for hex_id in manifest.channels {
            let Some(invite_id) = parse_hex_invite_id(&hex_id) else {
                continue;
            };
            let channel_dir = Self::channels_root(this.layout.state_dir()).join(&hex_id);
            if !channel_dir.is_dir() {
                continue;
            }
            let ch = this.spawn_channel(invite_id, channel_dir).await?;
            this.channels.insert(invite_id, ch);
        }

        Ok(this)
    }

    fn channels_root(state_dir: &Path) -> PathBuf {
        state_dir.join(DROP_CHANNELS_DIR)
    }

    fn manifest_path(state_dir: &Path) -> PathBuf {
        Self::channels_root(state_dir).join(CHANNELS_MANIFEST_FILE)
    }

    fn load_manifest(&self) -> Result<DropChannelsManifest> {
        let path = Self::manifest_path(self.layout.state_dir());
        if !path.exists() {
            return Ok(DropChannelsManifest::default());
        }
        let bytes = std::fs::read(&path).map_err(anyerr)?;
        let manifest: DropChannelsManifest = serde_json::from_slice(&bytes).map_err(anyerr)?;
        Ok(manifest)
    }

    fn save_manifest(&self) -> Result<()> {
        let mut channel_ids: Vec<String> = self.channels.keys().map(hex_invite_id).collect();
        channel_ids.sort();
        let manifest = DropChannelsManifest {
            version: MANIFEST_VERSION,
            channels: channel_ids,
        };
        let json = serde_json::to_vec_pretty(&manifest).map_err(anyerr)?;
        atomic_write(&Self::manifest_path(self.layout.state_dir()), &json).map_err(anyerr)?;
        Ok(())
    }

    async fn spawn_channel(
        &self,
        invite_id: InviteId,
        channel_dir: PathBuf,
    ) -> Result<DropChannel> {
        std::fs::create_dir_all(&channel_dir).map_err(anyerr)?;
        let host = load_or_create_host(&channel_dir, false)?;
        found_restricted_host(&channel_dir, AccessMode::Restricted)?;
        let peer_device_key = load_or_create_device(&channel_dir).map_err(anyerr)?;
        let invite_device_key = load_or_create_device(&channel_dir).map_err(anyerr)?;

        let channel_layout = StateLayout::external(self.layout.target().clone(), channel_dir.clone());
        channel_layout.ensure_state_dir().map_err(anyerr)?;

        let mut peer = TreePeer::new();
        peer.set_layout(channel_layout.clone());
        // Strict blindness: receive-only sink with zero outbound data mutations.
        peer.set_sync_mode(SyncMode::sink());
        if let Some(ref filter) = self.path_filter {
            peer.set_path_filter(filter.clone());
        }
        if let Some(threshold) = self.large_file_threshold {
            peer.set_large_file_threshold(threshold);
        }
        let control = crate::sync::control::Control::open(channel_layout.state_dir());
        peer.lock_mesh_tree(channel_layout.content_root())
            .map_err(anyerr)?;
        let binding = BoardBinding::from_secret(&host.board);
        peer.set_board(binding);
        peer.lock_recovery_namespace(channel_layout.content_root())
            .map_err(anyerr)?;
        peer.set_identity(peer_device_key, true);
        let restore = peer.restore_auth(channel_layout.content_root());
        let mark = read_auth_mark(channel_layout.state_dir());
        check_restricted_resume(
            channel_layout.state_dir(),
            true,
            &restore,
            peer.founder(),
            peer.device_id(),
            mark,
        )?;
        peer.track_auth_mark();
        peer.recover_auth(channel_layout.content_root())
            .map_err(anyerr)?;

        let session = self
            .node
            .open_host_topic(channel_layout.state_dir(), host.clone())
            .await?;
        let ticket = if self.exts.is_empty() {
            session.ticket.clone()
        } else {
            encode_ticket(&host.board, &session.addr, &self.exts)
        };

        let (grant_tx, grant_rx) = mpsc::unbounded_channel();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let (confirm_tx, confirm_rx) = mesh::confirm_channel();

        let invite_cfg = InviteHostConfig {
            dir: channel_layout.state_dir().to_path_buf(),
            board: host.board,
            exts: self.exts.clone(),
            discovery: self.node.discovery().clone(),
            iroh_net: None,
            endpoint_key: None,
            device_key: Some(invite_device_key),
            by_name: self.by_name.clone(),
            grant_notify: Some(grant_tx),
        };
        let invite_host = InviteHost::start_on_node(&self.node, invite_cfg, Some(ticket))
            .await
            .map_err(anyerr)?;

        let mut ch_req_rx = invite_host.subscribe_requests();
        let pending_map = Arc::clone(&self.pending_by_channel);
        let requests_tx = Arc::clone(&self.requests_tx);
        let req_forward_task = tokio::spawn(async move {
            loop {
                {
                    let cur = ch_req_rx.borrow_and_update().clone();
                    let mut map = pending_map.lock().unwrap_or_else(|e| e.into_inner());
                    if cur.is_empty() {
                        map.remove(&invite_id);
                    } else {
                        map.insert(invite_id, cur);
                    }
                    let mut merged: Vec<PendingInviteRequest> =
                        map.values().flat_map(|v| v.iter().cloned()).collect();
                    merged.sort_by(|a, b| a.device_hex.cmp(&b.device_hex).then_with(|| a.invite.cmp(&b.invite)));
                    let _ = requests_tx.send(merged);
                }
                if ch_req_rx.changed().await.is_err() {
                    break;
                }
            }
            let mut map = pending_map.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&invite_id);
            let mut merged: Vec<PendingInviteRequest> =
                map.values().flat_map(|v| v.iter().cloned()).collect();
            merged.sort_by(|a, b| a.device_hex.cmp(&b.device_hex).then_with(|| a.invite.cmp(&b.invite)));
            let _ = requests_tx.send(merged);
        });

        // Strict blindness: `RunOpts::sink()` + `with_skip_seed(true)` + NO watcher + `poll = false`.
        let mut run_opts = RunOpts::sink()
            .with_poll(false)
            .with_skip_seed(true)
            .with_state_dir(channel_layout.state_dir().to_path_buf())
            .with_shutdown_watch(shutdown_rx)
            .with_grant_rx(grant_rx)
            .with_confirm(confirm_tx)
            .with_control(control);
        if let Some(ref tx) = self.progress_tx {
            run_opts = run_opts.with_progress(tx.clone());
        }
        if let Some(ref filter) = self.path_filter {
            run_opts = run_opts.with_path_filter(filter.clone());
        }
        if let Some(threshold) = self.large_file_threshold {
            run_opts = run_opts.with_large_file_threshold(threshold);
        }

        let content_root = channel_layout.content_root().to_path_buf();
        let conn = session.conn;
        let mesh_task = tokio::spawn(async move {
            mesh::run_with(conn, &content_root, &mut peer, run_opts).await
        });

        Ok(DropChannel {
            invite_id,
            channel_dir,
            host,
            invite_host: Some(invite_host),
            shutdown_tx,
            mesh_task: Some(mesh_task),
            req_forward_task: Some(req_forward_task),
            confirm_rx,
        })
    }

    /// Create a new isolated blind drop-box channel and single-use `Role::Drop` invite.
    ///
    /// Fails closed unless `opts.grant_role == Role::Drop` and `opts.max_uses == Some(1)`.
    pub async fn create_drop_invite(
        &mut self,
        opts: CreateInviteOpts<'_>,
    ) -> Result<(InviteLink, InviteRecord)> {
        if opts.grant_role != Role::Drop {
            return Err(anyerr(format!(
                "blind drop-box invites must grant Role::Drop, got {:?}",
                opts.grant_role
            )));
        }
        if opts.max_uses != Some(1) {
            return Err(anyerr(
                "blind drop-box requires max_uses = 1; create a separate invite for each dropper so each dropper is isolated on its own topic",
            ));
        }
        if let Some(ref prefix) = opts.drop_prefix {
            if !is_valid_drop_prefix(prefix) {
                return Err(anyerr(format!("invalid drop prefix {prefix:?}")));
            }
        }

        let root = Self::channels_root(self.layout.state_dir());
        std::fs::create_dir_all(&root).map_err(anyerr)?;
        let staging_dir = root.join(format!(".staging-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&staging_dir).map_err(anyerr)?;

        let init_result = (|| -> Result<(InviteLink, InviteRecord)> {
            let host = load_or_create_host(&staging_dir, false)?;
            found_restricted_host(&staging_dir, AccessMode::Restricted)?;
            let device_key = load_or_create_device(&staging_dir).map_err(anyerr)?;
            let auth = load_auth_session(&staging_dir, &host.board, &device_key)
                .map_err(anyerr)?;
            create_invite_with_opts(
                &staging_dir,
                &host.board,
                &auth,
                &device_key,
                opts,
                now_ms(),
            )
            .map_err(anyerr)
        })();

        let (link, rec) = match init_result {
            Ok(pair) => pair,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&staging_dir);
                return Err(e);
            }
        };

        let invite_id = rec.link.id();
        let channel_dir = root.join(hex_invite_id(&invite_id));
        if let Err(e) = std::fs::rename(&staging_dir, &channel_dir) {
            let _ = std::fs::remove_dir_all(&staging_dir);
            return Err(anyerr(e));
        }

        let ch = match self.spawn_channel(invite_id, channel_dir.clone()).await {
            Ok(ch) => ch,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&channel_dir);
                return Err(e);
            }
        };

        self.channels.insert(invite_id, ch);
        self.save_manifest()?;
        Ok((link, rec))
    }

    /// Revoke a live drop invite by id on disk and wake its channel's [`InviteHost`].
    pub fn revoke_invite(&mut self, id: &InviteId) -> std::result::Result<bool, String> {
        let Some(ch) = self.channels.get(id) else {
            return Ok(false);
        };
        let device_key =
            load_or_create_device(&ch.channel_dir).map_err(|e| format!("load device key: {e}"))?;
        let auth = load_auth_session(&ch.channel_dir, &ch.host.board, &device_key)?;
        let revoked = revoke_invite_on_disk(
            &ch.channel_dir,
            &ch.host.board,
            &auth,
            &device_key,
            id,
            now_ms(),
        )?;
        if revoked {
            if let Some(ih) = ch.invite_host.as_ref() {
                ih.wake();
            }
        }
        Ok(revoked)
    }

    /// List all currently live drop invites across all active drop channels.
    pub fn list_invites(&self) -> std::result::Result<Vec<InviteSummary>, String> {
        let mut out = Vec::new();
        for ch in self.channels.values() {
            let device_key = load_or_create_device(&ch.channel_dir)
                .map_err(|e| format!("load device key: {e}"))?;
            let auth = load_auth_session(&ch.channel_dir, &ch.host.board, &device_key)?;
            out.extend(list_live_invites(
                &ch.channel_dir,
                &ch.host.board,
                &auth,
                &device_key,
                now_ms(),
            ));
        }
        out.sort_by_key(|s| s.created_ms);
        Ok(out)
    }

    /// Snapshot of currently pending manual invite join requests across all active drop channels.
    pub fn pending_requests(&self) -> Vec<PendingInviteRequest> {
        let mut out = Vec::new();
        for ch in self.channels.values() {
            if let Some(ih) = ch.invite_host.as_ref() {
                out.extend(ih.pending_requests());
            }
        }
        out.sort_by(|a, b| a.device_hex.cmp(&b.device_hex).then_with(|| a.invite.cmp(&b.invite)));
        out
    }

    /// Subscribe to live updates of pending manual invite join requests across all drop channels.
    pub fn subscribe_requests(&self) -> watch::Receiver<Vec<PendingInviteRequest>> {
        self.requests_tx.subscribe()
    }

    /// Approve a pending manual invite request for `device` on whichever drop channel holds it.
    pub async fn approve(
        &self,
        device: DeviceId,
        by_name: Option<&str>,
    ) -> std::result::Result<bool, String> {
        for ch in self.channels.values() {
            if let Some(ih) = ch.invite_host.as_ref() {
                if ih.approve(device, by_name).await? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Deny a pending manual invite request for `device` on whichever drop channel holds it.
    pub async fn deny(
        &self,
        device: DeviceId,
        by_name: Option<&str>,
    ) -> std::result::Result<bool, String> {
        for ch in self.channels.values() {
            if let Some(ih) = ch.invite_host.as_ref() {
                if ih.deny(device, by_name).await? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    pub fn node(&self) -> &MeshNode {
        &self.node
    }

    pub fn layout(&self) -> &StateLayout {
        &self.layout
    }

    pub fn endpoint_addr(&self) -> EndpointAddr {
        self.node.endpoint().addr()
    }

    /// Number of active isolated drop channels managed by this host.
    pub fn channel_count(&self) -> usize {
        self.channels.len()
    }

    /// Active `(InviteId, BoardSecret)` pairs for diagnostics and tests.
    pub fn channel_board_secrets(&self) -> Vec<(InviteId, BoardSecret)> {
        let mut pairs: Vec<_> = self
            .channels
            .values()
            .map(|ch| (ch.invite_id, ch.host.board))
            .collect();
        pairs.sort_by_key(|(id, _)| *id);
        pairs
    }

    /// Wait until this host exits on its own (for example, after
    /// [`crate::sync::control::Command::Stop`] is written to `.riftpipe-control`).
    /// Cancellation-safe across `tokio::select!`.
    pub async fn wait_exit(&mut self) -> Result<()> {
        let Some(task) = self.control_task.as_mut() else {
            return Ok(());
        };
        let out = task.await;
        self.control_task = None;
        match out {
            Ok(res) => res,
            Err(e) => Err(anyerr(format!("dropbox control task panicked: {e}"))),
        }
    }

    /// Cooperatively shut down all drop channel [`InviteHost`]s and mesh sync loops
    /// while leaving the shared [`MeshNode`] alive.
    pub async fn shutdown(mut self) {
        let _ = self.host_shutdown_tx.send(true);
        if let Some(task) = self.control_task.take() {
            let _ = task.await;
        }
        let drained: Vec<DropChannel> = self.channels.drain().map(|(_, ch)| ch).collect();
        for ch in drained {
            ch.shutdown().await;
        }
        drop(self.sync_tracker.take());
    }
}

#[cfg(all(test, feature = "http-server"))]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use std::time::Duration;

    use iroh::RelayUrl;
    use iroh_relay::server::{RelayConfig, Server, ServerConfig};
    use riftpipe_core::security::invite::ApprovalPolicy;

    use crate::net::pkarr_relay::LocalPkarrRelay;
    use crate::net::rendezvous::DiscoveryConfig;
    use crate::net::transport::IrohNet;
    use crate::sync::mesh_node::MeshNodeConfig;

    async fn local_relay() -> (Server, RelayUrl) {
        let mut config = ServerConfig::default();
        config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
        let server = Server::spawn(config).await.expect("spawn local iroh relay");
        let url = format!("http://{}", server.http_addr().expect("http addr"))
            .parse()
            .expect("relay url");
        (server, url)
    }

    fn temp_dir(label: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "riftpipe-dropbox-host-{label}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn hermetic_net(relay_url: &RelayUrl, pkarr_url: &str) -> (DiscoveryConfig, IrohNet) {
        let discovery = DiscoveryConfig {
            pkarr_relays: Some(vec![pkarr_url.to_string()]),
            ..Default::default()
        };
        let iroh_net = IrohNet {
            relay: Some(relay_url.clone()),
            pkarr: Some(pkarr_url.parse().expect("pkarr url")),
        };
        (discovery, iroh_net)
    }

    #[tokio::test]
    async fn dropbox_host_isolates_topics_and_hides_preexisting_host_files() {
        let root = temp_dir("isolation");
        let target = root.join("inbox");
        let state = root.join("state");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("secret.txt"), b"top-secret host file").unwrap();

        tokio::time::timeout(Duration::from_secs(45), async {
            let (relay_server, relay_url) = local_relay().await;
            let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn local pkarr relay");
            let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());
            let node = MeshNode::bind(MeshNodeConfig {
                secret_key: None,
                discovery,
                iroh_net: Some(iroh_net),
                relay_only: false,
                allowed_relays: Vec::new(),
                online_timeout: Duration::from_secs(5),
            })
            .await
            .expect("bind MeshNode");

            let mut cfg = DropBoxHostConfig::new(target.clone());
            cfg.state_dir = Some(state.clone());
            let mut host = DropBoxHost::start(node.clone(), cfg)
                .await
                .expect("start DropBoxHost");

            let mut opts1 = CreateInviteOpts::single_use(600_000, ApprovalPolicy::Auto);
            opts1.grant_role = Role::Drop;
            let (link1, rec1) = host
                .create_drop_invite(opts1)
                .await
                .expect("create first drop invite");

            let mut opts2 = CreateInviteOpts::single_use(600_000, ApprovalPolicy::Manual);
            opts2.grant_role = Role::Drop;
            let (link2, rec2) = host
                .create_drop_invite(opts2)
                .await
                .expect("create second drop invite");

            assert_eq!(host.channel_count(), 2);
            assert_ne!(rec1.link.id(), rec2.link.id(), "distinct invite ids");
            assert_ne!(
                link1.board, link2.board,
                "each drop invite must get its own isolated BoardSecret topic"
            );

            // Strict blindness: wait briefly for both channel mesh tasks to initialize and verify
            // neither channel's Syncer ever ingested `secret.txt`.
            tokio::time::sleep(Duration::from_millis(250)).await;
            for ch in host.channels.values() {
                let snap = ch.confirm_rx.borrow().clone();
                assert_eq!(
                    snap.local_generation, 0,
                    "pre-existing host files must NEVER enter a drop channel's Syncer"
                );
                assert!(
                    !ch.channel_dir.join(".riftpipe-sync").join("secret.txt").exists(),
                    "secret.txt must not have a durable record in drop channel state"
                );
            }

            host.shutdown().await;
            node.shutdown().await;
            relay_server.shutdown().await.ok();
            drop(pkarr);
        })
        .await
        .expect("isolation test timed out");

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn dropbox_host_rejects_non_single_use_and_non_drop_role() {
        let root = temp_dir("reject-opts");
        let target = root.join("inbox");
        let state = root.join("state");
        std::fs::create_dir_all(&target).unwrap();

        tokio::time::timeout(Duration::from_secs(30), async {
            let (relay_server, relay_url) = local_relay().await;
            let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn local pkarr relay");
            let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());
            let node = MeshNode::bind(MeshNodeConfig {
                secret_key: None,
                discovery,
                iroh_net: Some(iroh_net),
                relay_only: false,
                allowed_relays: Vec::new(),
                online_timeout: Duration::from_secs(5),
            })
            .await
            .expect("bind MeshNode");

            let mut cfg = DropBoxHostConfig::new(target.clone());
            cfg.state_dir = Some(state.clone());
            let mut host = DropBoxHost::start(node.clone(), cfg)
                .await
                .expect("start DropBoxHost");

            // max_uses = Some(2) rejected
            let mut multi = CreateInviteOpts::single_use(600_000, ApprovalPolicy::Auto);
            multi.grant_role = Role::Drop;
            multi.max_uses = Some(2);
            let err = host
                .create_drop_invite(multi)
                .await
                .expect_err("max_uses = 2 must fail closed");
            assert!(
                err.to_string().contains("max_uses = 1"),
                "unexpected error: {err}"
            );

            // max_uses = None rejected
            let mut unlimited = CreateInviteOpts::single_use(600_000, ApprovalPolicy::Auto);
            unlimited.grant_role = Role::Drop;
            unlimited.max_uses = None;
            assert!(
                host.create_drop_invite(unlimited).await.is_err(),
                "unlimited max_uses must fail closed"
            );

            // Non-Drop role rejected
            let mut member = CreateInviteOpts::single_use(600_000, ApprovalPolicy::Auto);
            member.grant_role = Role::Member;
            assert!(
                host.create_drop_invite(member).await.is_err(),
                "Role::Member must fail closed on DropBoxHost"
            );
            let mut viewer = CreateInviteOpts::single_use(600_000, ApprovalPolicy::Auto);
            viewer.grant_role = Role::Viewer;
            assert!(
                host.create_drop_invite(viewer).await.is_err(),
                "Role::Viewer must fail closed on DropBoxHost"
            );

            assert_eq!(host.channel_count(), 0);
            host.shutdown().await;
            node.shutdown().await;
            relay_server.shutdown().await.ok();
            drop(pkarr);
        })
        .await
        .expect("reject-opts test timed out");

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn dropbox_host_resumes_persisted_channels_from_manifest() {
        let root = temp_dir("resume");
        let target = root.join("inbox");
        let state = root.join("state");
        std::fs::create_dir_all(&target).unwrap();

        tokio::time::timeout(Duration::from_secs(45), async {
            let (relay_server, relay_url) = local_relay().await;
            let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn local pkarr relay");
            let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());
            let node = MeshNode::bind(MeshNodeConfig {
                secret_key: None,
                discovery,
                iroh_net: Some(iroh_net),
                relay_only: false,
                allowed_relays: Vec::new(),
                online_timeout: Duration::from_secs(5),
            })
            .await
            .expect("bind MeshNode");

            let mut cfg = DropBoxHostConfig::new(target.clone());
            cfg.state_dir = Some(state.clone());
            let mut host = DropBoxHost::start(node.clone(), cfg)
                .await
                .expect("start DropBoxHost");

            let mut opts1 = CreateInviteOpts::single_use(600_000, ApprovalPolicy::Auto);
            opts1.grant_role = Role::Drop;
            let (_, rec1) = host
                .create_drop_invite(opts1)
                .await
                .expect("create invite 1");
            let mut opts2 = CreateInviteOpts::single_use(600_000, ApprovalPolicy::Manual);
            opts2.grant_role = Role::Drop;
            let (_, rec2) = host
                .create_drop_invite(opts2)
                .await
                .expect("create invite 2");

            let before = host.channel_board_secrets();
            assert_eq!(before.len(), 2);
            host.shutdown().await;

            // Resume on the same state_dir.
            let mut cfg2 = DropBoxHostConfig::new(target.clone());
            cfg2.state_dir = Some(state.clone());
            let resumed = DropBoxHost::start(node.clone(), cfg2)
                .await
                .expect("resume DropBoxHost");
            assert_eq!(resumed.channel_count(), 2);
            assert_eq!(resumed.channel_board_secrets(), before);

            let live = resumed.list_invites().expect("list resumed invites");
            assert_eq!(live.len(), 2);
            let ids: Vec<String> = live.iter().map(|s| s.id.clone()).collect();
            assert!(ids.contains(&hex_invite_id(&rec1.link.id())));
            assert!(ids.contains(&hex_invite_id(&rec2.link.id())));

            resumed.shutdown().await;
            node.shutdown().await;
            relay_server.shutdown().await.ok();
            drop(pkarr);
        })
        .await
        .expect("resume test timed out");

        std::fs::remove_dir_all(&root).ok();
    }

    #[tokio::test]
    async fn dropbox_host_wait_exit_and_control_stop_are_cancellation_safe() {
        let root = temp_dir("control-stop");
        let target = root.join("inbox");
        let state = root.join("state");
        std::fs::create_dir_all(&target).unwrap();

        tokio::time::timeout(Duration::from_secs(30), async {
            let (relay_server, relay_url) = local_relay().await;
            let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn local pkarr relay");
            let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());
            let node = MeshNode::bind(MeshNodeConfig {
                secret_key: None,
                discovery,
                iroh_net: Some(iroh_net),
                relay_only: false,
                allowed_relays: Vec::new(),
                online_timeout: Duration::from_secs(5),
            })
            .await
            .expect("bind MeshNode");

            let mut cfg = DropBoxHostConfig::new(target.clone());
            cfg.state_dir = Some(state.clone());
            let mut host = DropBoxHost::start(node.clone(), cfg)
                .await
                .expect("start DropBoxHost");

            assert!(
                control::peer_running(&state),
                "DropBoxHost must hold the top-level peer lock while running"
            );

            // Cancel a first wait_exit() future via tokio::select!.
            tokio::select! {
                res = host.wait_exit() => {
                    panic!("wait_exit should not resolve before stop: {res:?}");
                }
                _ = tokio::time::sleep(Duration::from_millis(40)) => {}
            }

            // Subsequent wait_exit() must still wait rather than resolving early.
            assert!(
                tokio::time::timeout(Duration::from_millis(80), host.wait_exit())
                    .await
                    .is_err(),
                "cancelled wait_exit must not resolve early"
            );

            // Request stop via .riftpipe-control and verify wait_exit completes cleanly.
            control::request_stop(&state).expect("request_stop");
            tokio::time::timeout(Duration::from_secs(5), host.wait_exit())
                .await
                .expect("wait_exit should complete after Command::Stop")
                .expect("wait_exit should return Ok(())");

            host.shutdown().await;
            assert!(
                !control::peer_running(&state),
                "DropBoxHost::shutdown must release the top-level peer lock"
            );

            node.shutdown().await;
            relay_server.shutdown().await.ok();
            drop(pkarr);
        })
        .await
        .expect("control-stop test timed out");

        std::fs::remove_dir_all(&root).ok();
    }
}
