//! High-level [`RestrictedHost`] runtime API combining a shared [`MeshNode`],
//! an external [`StateLayout`] (directory or single-file [`ContentTarget`]),
//! a restricted [`TreePeer`] mesh loop, and an [`InviteHost`] on the same endpoint.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use iroh::EndpointAddr;
use notify::RecommendedWatcher;
use riftpipe_core::security::crypto::BoardSecret;
use riftpipe_core::security::epoch::AccessMode;
use riftpipe_core::security::identity::{
    BoardBinding, DeviceId, DeviceKey, ServerSpec, TrustEntry,
};
use riftpipe_core::security::invite::{
    board_id_of, ApprovalPolicy, BoardId, InviteId, InviteLink, InviteRecord,
};
use riftpipe_core::sync::confirm::SyncConfirmSnapshot;
use riftpipe_core::sync::filter::PathFilter;
use riftpipe_core::sync::mode::SyncMode;
use riftpipe_core::sync::progress::SyncProgressSnapshot;
use riftpipe_core::sync::telemetry::SyncTelemetrySnapshot;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::net::{anyerr, Result};
use crate::security::invite::{
    create_invite_with_opts, list_live_invites, load_auth_session, revoke_invite_on_disk,
    CreateInviteOpts, InviteHost, InviteHostConfig, InviteSummary, PendingInviteRequest,
};
use crate::sync::blob_transport::BlobRouter;
use crate::sync::layout::{ContentTarget, StateLayout};
use crate::sync::mesh::{
    self, check_restricted_resume, encode_ticket, found_restricted_host, load_or_create_device,
    load_or_create_host, read_auth_mark, HostCommand, HostFile, RunOpts,
};
use crate::sync::mesh_node::MeshNode;
use crate::sync::tree::{watch_target_filtered, TreePeer};

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Configuration for starting a [`RestrictedHost`] on a shared [`MeshNode`].
pub struct RestrictedHostConfig {
    /// Local filesystem content to sync (a directory or a single regular file).
    pub target: ContentTarget,
    /// Explicit machine-local state directory; `None` derives
    /// `<data_home>/riftpipe/shares/<share_id>/`.
    pub state_dir: Option<PathBuf>,
    /// Optional logical share id used when `state_dir` is `None`.
    pub share_id: Option<String>,
    /// Initial board access mode (defaults to [`AccessMode::Restricted`]).
    pub access_mode: AccessMode,
    /// Local inbound/outbound replication policy (defaults to [`SyncMode::ReadWrite`]).
    pub sync_mode: SyncMode,
    /// Display name included in signed invite answers ("Approved by …").
    pub by_name: String,
    /// Optional `TicketV2` extensions included in the board ticket and sealed invite links.
    pub exts: Vec<(u8, Vec<u8>)>,
    /// Allow loopback/dev HTTP board-server URLs for wake/head checks.
    pub allow_dev_urls: bool,
    /// Optional reactive watch channel for Layer 1 sync confirmation updates.
    pub confirm_tx: Option<watch::Sender<SyncConfirmSnapshot>>,
    /// Optional reactive watch channel for structured sync telemetry snapshots.
    pub telemetry_tx: Option<watch::Sender<SyncTelemetrySnapshot>>,
    /// Optional reactive watch channel for live sync progress snapshots.
    pub progress_tx: Option<watch::Sender<SyncProgressSnapshot>>,
    /// Optional symmetric [`PathFilter`] for ignoring/including paths (`None` uses
    /// [`PathFilter::allow_all`]).
    pub path_filter: Option<PathFilter>,
    /// Optional override for the large-file blob threshold (bytes).
    /// `None` uses [`riftpipe_core::sync::blob::DEFAULT_LARGE_FILE_THRESHOLD`].
    pub large_file_threshold: Option<u64>,
}

impl RestrictedHostConfig {
    /// Create a default configuration for `target` (`Restricted`, `ReadWrite`, `"host"`).
    pub fn new(target: ContentTarget) -> Self {
        Self {
            target,
            state_dir: None,
            share_id: None,
            access_mode: AccessMode::Restricted,
            sync_mode: SyncMode::ReadWrite,
            by_name: "host".to_string(),
            exts: Vec::new(),
            allow_dev_urls: false,
            confirm_tx: None,
            telemetry_tx: None,
            progress_tx: None,
            path_filter: None,
            large_file_threshold: None,
        }
    }
}

/// A live restricted board host running both its gossip sync loop and its
/// [`InviteHost`] on a shared [`MeshNode`], with machine-local state separated
/// from synced content via [`StateLayout`].
pub struct RestrictedHost {
    node: MeshNode,
    layout: StateLayout,
    host: HostFile,
    device_key: DeviceKey,
    board_id: BoardId,
    endpoint_addr: EndpointAddr,
    ticket: String,
    invite_host: Option<InviteHost>,
    host_cmd_tx: mpsc::UnboundedSender<HostCommand>,
    shutdown_tx: watch::Sender<bool>,
    mesh_task: Option<JoinHandle<Result<()>>>,
    _watcher: Option<RecommendedWatcher>,
}

impl Drop for RestrictedHost {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
}

impl RestrictedHost {
    /// Start (or resume) a restricted host on `node` according to `cfg`.
    ///
    /// Resuming on an existing `state_dir` preserves the persisted `BoardSecret`,
    /// device identity, `auth.state`, `invite-uses.json`, and live `invites/*.rec`.
    pub async fn start(node: MeshNode, cfg: RestrictedHostConfig) -> Result<Self> {
        let target = cfg.target.validate_and_prepare()?;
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

        let host = load_or_create_host(layout.state_dir(), false)?;
        found_restricted_host(layout.state_dir(), cfg.access_mode)?;
        let device_key = load_or_create_device(layout.state_dir()).map_err(anyerr)?;
        let peer_device_key = load_or_create_device(layout.state_dir()).map_err(anyerr)?;
        let invite_device_key = load_or_create_device(layout.state_dir()).map_err(anyerr)?;

        let mut peer = TreePeer::new();
        peer.set_layout(layout.clone());
        peer.set_sync_mode(cfg.sync_mode.clone());
        if let Some(ref filter) = cfg.path_filter {
            peer.set_path_filter(filter.clone());
        }
        if let Some(threshold) = cfg.large_file_threshold {
            peer.set_large_file_threshold(threshold);
        }
        peer.set_allow_dev_urls(cfg.allow_dev_urls);
        // Open the control-file tailer before locking `.riftpipe-peer.lock` so
        // commands (e.g. `stop`) appended as soon as `peer_running` turns true
        // are never missed before the spawned mesh task enters `run_with`.
        let control = crate::sync::control::Control::open(layout.state_dir());
        peer.lock_mesh_tree(layout.content_root()).map_err(anyerr)?;
        let binding = BoardBinding::from_secret(&host.board);
        peer.set_board(binding);
        peer.lock_recovery_namespace(layout.content_root())
            .map_err(anyerr)?;
        peer.set_identity(peer_device_key, true);
        let restore = peer.restore_auth(layout.content_root());
        let mark = read_auth_mark(layout.state_dir());
        check_restricted_resume(
            layout.state_dir(),
            true,
            &restore,
            peer.founder(),
            peer.device_id(),
            mark,
        )?;
        peer.track_auth_mark();
        peer.recover_auth(layout.content_root()).map_err(anyerr)?;

        let session = node.open_host_topic(layout.state_dir(), host.clone()).await?;
        let ticket = if cfg.exts.is_empty() {
            session.ticket.clone()
        } else {
            encode_ticket(&host.board, &session.addr, &cfg.exts)
        };
        let endpoint_addr = session.addr.clone();
        let board_id = board_id_of(&host.board.topic());

        let effective_filter = cfg.path_filter.clone().unwrap_or_else(PathFilter::allow_all);
        let (watcher, watch_rx) = watch_target_filtered(layout.target(), effective_filter);
        let poll = watcher.is_none();

        let (grant_tx, grant_rx) = mpsc::unbounded_channel();
        let (host_cmd_tx, host_cmd_rx) = mpsc::unbounded_channel();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let invite_cfg = InviteHostConfig {
            dir: layout.state_dir().to_path_buf(),
            board: host.board,
            exts: cfg.exts,
            discovery: node.discovery().clone(),
            iroh_net: None,
            endpoint_key: None,
            device_key: Some(invite_device_key),
            by_name: cfg.by_name,
            grant_notify: Some(grant_tx),
        };
        let invite_host = InviteHost::start_on_node(&node, invite_cfg, Some(ticket.clone()))
            .await
            .map_err(anyerr)?;

        let mut run_opts = RunOpts::new()
            .with_mode(cfg.sync_mode)
            .with_watch(watch_rx)
            .with_poll(poll)
            .with_allow_dev_urls(cfg.allow_dev_urls)
            .with_state_dir(layout.state_dir().to_path_buf())
            .with_shutdown_watch(shutdown_rx)
            .with_grant_rx(grant_rx)
            .with_host_cmd_rx(host_cmd_rx)
            .with_control(control);
        if let Some(tx) = cfg.confirm_tx {
            run_opts = run_opts.with_confirm(tx);
        }
        if let Some(tx) = cfg.telemetry_tx {
            run_opts = run_opts.with_telemetry(tx);
        }
        if let Some(tx) = cfg.progress_tx {
            run_opts = run_opts.with_progress(tx);
        }
        if let Some(filter) = cfg.path_filter {
            run_opts = run_opts.with_path_filter(filter);
        }
        if let Some(threshold) = cfg.large_file_threshold {
            run_opts = run_opts.with_large_file_threshold(threshold);
        }

        let content_root = layout.content_root().to_path_buf();
        let conn = session.conn;
        let mesh_task = tokio::spawn(async move {
            mesh::run_with(conn, &content_root, &mut peer, run_opts).await
        });

        Ok(Self {
            node,
            layout,
            host,
            device_key,
            board_id,
            endpoint_addr,
            ticket,
            invite_host: Some(invite_host),
            host_cmd_tx,
            shutdown_tx,
            mesh_task: Some(mesh_task),
            _watcher: watcher,
        })
    }

    pub fn node(&self) -> &MeshNode {
        &self.node
    }

    pub fn blob_router(&self) -> &BlobRouter {
        self.node.blob_router()
    }

    pub fn layout(&self) -> &StateLayout {
        &self.layout
    }

    pub fn board_id(&self) -> BoardId {
        self.board_id
    }

    pub fn board_secret(&self) -> BoardSecret {
        self.host.board
    }

    pub fn device_id(&self) -> DeviceId {
        self.device_key.id()
    }

    pub fn device_key(&self) -> &DeviceKey {
        &self.device_key
    }

    /// Attach an on-demand board server to the live `TreePeer`'s `TrustLog`, wrap the
    /// current epoch key for `enc_pub`, persist `auth.state`, broadcast the updates,
    /// and return the updated verified `TrustEntry` list for server enrollment.
    pub async fn attach_server(
        &self,
        spec: ServerSpec,
        enc_pub: [u8; 32],
    ) -> Result<Vec<TrustEntry>> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.host_cmd_tx
            .send(HostCommand::AttachServer {
                spec,
                enc_pub,
                reply: reply_tx,
            })
            .map_err(|_| anyerr("restricted host mesh loop is not running"))?;
        reply_rx
            .await
            .map_err(|_| anyerr("restricted host mesh loop dropped attach_server reply"))?
            .map_err(anyerr)
    }
    /// Remove the active board server from the live `TreePeer`'s `TrustLog`
    /// (revoking its `device_id`, clearing `TrustEntry::Server`, and rotating the epoch),
    /// persist `auth.state`, and broadcast the updates.
    pub async fn remove_server(&self) -> Result<()> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.host_cmd_tx
            .send(HostCommand::RemoveServer { reply: reply_tx })
            .map_err(|_| anyerr("restricted host mesh loop is not running"))?;
        reply_rx
            .await
            .map_err(|_| anyerr("restricted host mesh loop dropped remove_server reply"))?
            .map_err(anyerr)
    }

    pub fn endpoint_addr(&self) -> &EndpointAddr {
        &self.endpoint_addr
    }

    pub fn ticket(&self) -> &str {
        &self.ticket
    }

    pub fn invite_host(&self) -> &InviteHost {
        self.invite_host
            .as_ref()
            .expect("invite_host present while RestrictedHost is alive")
    }

    /// Create and persist an invite link on disk with the given policy options,
    /// then wake the live [`InviteHost`] so it immediately starts listening on the invite channel.
    pub fn create_invite(
        &self,
        opts: CreateInviteOpts<'_>,
    ) -> std::result::Result<(InviteLink, InviteRecord), String> {
        let auth = load_auth_session(self.layout.state_dir(), &self.host.board, &self.device_key)?;
        let res = create_invite_with_opts(
            self.layout.state_dir(),
            &self.host.board,
            &auth,
            &self.device_key,
            opts,
            now_ms(),
        )?;
        self.invite_host().wake();
        Ok(res)
    }

    /// Alias for [`Self::create_invite`] taking explicit [`CreateInviteOpts`].
    pub fn create_invite_with_opts(
        &self,
        opts: CreateInviteOpts<'_>,
    ) -> std::result::Result<(InviteLink, InviteRecord), String> {
        self.create_invite(opts)
    }

    /// Ergonomic helper creating a single-use invite (`max_uses = Some(1)`).
    pub fn create_single_use_invite(
        &self,
        ttl_ms: u64,
        approval: ApprovalPolicy,
    ) -> std::result::Result<(InviteLink, InviteRecord), String> {
        self.create_invite(CreateInviteOpts::single_use(ttl_ms, approval))
    }

    /// Revoke a live invite by id on disk and wake the live [`InviteHost`].
    pub fn revoke_invite(&self, id: &InviteId) -> std::result::Result<bool, String> {
        let auth = load_auth_session(self.layout.state_dir(), &self.host.board, &self.device_key)?;
        let revoked = revoke_invite_on_disk(
            self.layout.state_dir(),
            &self.host.board,
            &auth,
            &self.device_key,
            id,
            now_ms(),
        )?;
        if revoked {
            self.invite_host().wake();
        }
        Ok(revoked)
    }

    /// List all currently live invites persisted in `state_dir`.
    pub fn list_invites(&self) -> std::result::Result<Vec<InviteSummary>, String> {
        let auth = load_auth_session(self.layout.state_dir(), &self.host.board, &self.device_key)?;
        Ok(list_live_invites(
            self.layout.state_dir(),
            &self.host.board,
            &auth,
            &self.device_key,
            now_ms(),
        ))
    }

    /// Snapshot of currently pending manual invite join requests.
    pub fn pending_requests(&self) -> Vec<PendingInviteRequest> {
        self.invite_host().pending_requests()
    }

    /// Subscribe to live updates of pending manual invite join requests.
    pub fn subscribe_requests(&self) -> watch::Receiver<Vec<PendingInviteRequest>> {
        self.invite_host().subscribe_requests()
    }

    /// Approve a pending manual invite request for `device`.
    pub async fn approve(
        &self,
        device: DeviceId,
        by_name: Option<&str>,
    ) -> std::result::Result<bool, String> {
        self.invite_host().approve(device, by_name).await
    }

    /// Deny a pending manual invite request for `device`.
    pub async fn deny(
        &self,
        device: DeviceId,
        by_name: Option<&str>,
    ) -> std::result::Result<bool, String> {
        self.invite_host().deny(device, by_name).await
    }

    /// Cooperatively shut down this share's [`InviteHost`] and mesh sync loop
    /// while leaving the shared [`MeshNode`] alive for other shares.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(ih) = self.invite_host.take() {
            ih.shutdown().await;
        }
        if let Some(task) = self.mesh_task.take() {
            let _ = task.await;
        }
    }

    /// Wait until the background mesh sync task exits on its own (for example,
    /// after [`crate::sync::control::Command::Stop`] is written to `.riftpipe-control`
    /// or a fatal sync error). Returns `Ok(())` if already exited or cleanly stopped.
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
}

#[cfg(all(test, feature = "http-server"))]
mod tests {
    use super::*;

    use std::net::Ipv4Addr;
    use std::time::Duration;

    use iroh::RelayUrl;
    use iroh_relay::server::{RelayConfig, Server, ServerConfig};
    use riftpipe_core::security::identity::Role;
    use riftpipe_core::security::invite::InviteOutcome;

    use crate::net::pkarr_relay::LocalPkarrRelay;
    use crate::net::rendezvous::DiscoveryConfig;
    use crate::net::transport::IrohNet;
    use crate::security::invite::{InviteJoinConfig, InviteJoiner};
    use crate::sync::mesh::decode_ticket;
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
            "riftpipe-restricted-host-{label}-{}-{}",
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
    async fn restricted_host_start_resume_and_shutdown_preserves_shared_node() {
        let root = temp_dir("resume");
        let content1 = root.join("content1");
        let state1 = root.join("state1");
        let content2 = root.join("content2");
        let state2 = root.join("state2");
        let joiner_state = root.join("joiner_state");
        std::fs::create_dir_all(&content1).unwrap();
        std::fs::create_dir_all(&content2).unwrap();
        std::fs::create_dir_all(&joiner_state).unwrap();

        tokio::time::timeout(Duration::from_secs(45), async {
            let (relay_server, relay_url) = local_relay().await;
            let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn local pkarr relay");
            let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());
            let node = MeshNode::bind(MeshNodeConfig {
                secret_key: None,
                discovery: discovery.clone(),
                iroh_net: Some(iroh_net.clone()),
                relay_only: false,
                allowed_relays: Vec::new(),
                online_timeout: Duration::from_secs(5),
            })
            .await
            .expect("bind shared MeshNode");
            let shared_id = node.endpoint_id();

            let mut cfg1 = RestrictedHostConfig::new(ContentTarget::Dir(content1.clone()));
            cfg1.state_dir = Some(state1.clone());
            cfg1.by_name = "host1".to_string();
            let host1 = RestrictedHost::start(node.clone(), cfg1)
                .await
                .expect("start host1");

            let mut cfg2 = RestrictedHostConfig::new(ContentTarget::Dir(content2.clone()));
            cfg2.state_dir = Some(state2.clone());
            cfg2.by_name = "host2".to_string();
            let host2 = RestrictedHost::start(node.clone(), cfg2)
                .await
                .expect("start host2");

            assert_eq!(host1.endpoint_addr().id, shared_id);
            assert_eq!(host2.endpoint_addr().id, shared_id);
            assert_ne!(host1.board_id(), host2.board_id());

            let orig_board_id = host1.board_id();
            let orig_device_id = host1.device_id();

            // Create an auto-approve single-use invite on host1 and join with a member.
            let (link1, _rec1) = host1
                .create_single_use_invite(60_000, ApprovalPolicy::Auto)
                .expect("create invite on host1");

            let joiner_key = load_or_create_device(&joiner_state).expect("joiner device key");
            let joiner_id = joiner_key.id();
            let joiner = InviteJoiner::start(InviteJoinConfig {
                link: link1.encode(),
                device_key: joiner_key,
                name: "alice".to_string(),
                discovery: discovery.clone(),
                iroh_net: Some(iroh_net.clone()),
            })
            .await
            .expect("start InviteJoiner");

            match joiner.wait().await {
                InviteOutcome::Approved { link, .. } => {
                    let decoded = decode_ticket(&link).expect("decode approved ticket");
                    assert_eq!(decoded.addr.id, shared_id);
                }
                other => panic!("expected Approved, got {other:?}"),
            }

            // Shut down host1 and verify host2 + shared node remain healthy.
            host1.shutdown().await;

            // Restart host1 on the same state_dir and shared MeshNode.
            let mut cfg1_resume = RestrictedHostConfig::new(ContentTarget::Dir(content1.clone()));
            cfg1_resume.state_dir = Some(state1.clone());
            let host1_resumed = RestrictedHost::start(node.clone(), cfg1_resume)
                .await
                .expect("resume host1");
            assert_eq!(host1_resumed.board_id(), orig_board_id);
            assert_eq!(host1_resumed.device_id(), orig_device_id);
            assert_eq!(host1_resumed.endpoint_addr().id, shared_id);

            // Verify existing member persisted across restart.
            let host1_key = load_or_create_device(&state1).expect("reload host1 key");
            let reloaded_auth =
                load_auth_session(&state1, &host1_resumed.board_secret(), &host1_key)
                    .expect("reload auth.state");
            assert_eq!(reloaded_auth.trust().role(&joiner_id), Some(Role::Member));

            // Verify host2 is still alive and able to issue and approve an invite.
            let (link2, _rec2) = host2
                .create_single_use_invite(60_000, ApprovalPolicy::Auto)
                .expect("create invite on host2");
            let joiner2_key = DeviceKey::generate();
            let joiner2 = InviteJoiner::start(InviteJoinConfig {
                link: link2.encode(),
                device_key: joiner2_key,
                name: "bob".to_string(),
                discovery: discovery.clone(),
                iroh_net: Some(iroh_net.clone()),
            })
            .await
            .expect("start joiner2");
            match joiner2.wait().await {
                InviteOutcome::Approved { link, .. } => {
                    let decoded = decode_ticket(&link).expect("decode host2 ticket");
                    assert_eq!(decoded.addr.id, shared_id);
                }
                other => panic!("expected Approved from host2, got {other:?}"),
            }

            // Content dirs must remain completely free of riftpipe dotfiles.
            assert!(
                std::fs::read_dir(&content1).unwrap().next().is_none(),
                "content1 must have zero riftpipe dotfiles"
            );
            assert!(
                std::fs::read_dir(&content2).unwrap().next().is_none(),
                "content2 must have zero riftpipe dotfiles"
            );

            host1_resumed.shutdown().await;
            host2.shutdown().await;
            node.shutdown().await;
            drop(pkarr);
            let _ = relay_server.shutdown().await;
        })
        .await
        .expect("restricted_host_start_resume_and_shutdown_preserves_shared_node within 45s");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn restricted_host_stops_cleanly_on_control_stop() {
        let root = temp_dir("control-stop");
        let content = root.join("content");
        let state = root.join("state");
        std::fs::create_dir_all(&content).unwrap();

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

            let mut cfg = RestrictedHostConfig::new(ContentTarget::Dir(content.clone()));
            cfg.state_dir = Some(state.clone());
            cfg.by_name = "stop-host".to_string();
            let mut host = RestrictedHost::start(node.clone(), cfg)
                .await
                .expect("start RestrictedHost");

            // Wait briefly for the spawned mesh task to acquire `.riftpipe-peer.lock`.
            let lock_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while !crate::sync::control::peer_running(host.layout().state_dir()) {
                assert!(
                    tokio::time::Instant::now() < lock_deadline,
                    "peer_running never became true"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }

            crate::sync::control::request_stop(host.layout().state_dir())
                .expect("write stop command");

            tokio::time::timeout(Duration::from_secs(5), host.wait_exit())
                .await
                .expect("wait_exit should complete within 5s")
                .expect("mesh task should exit cleanly");

            assert!(
                !crate::sync::control::peer_running(&state),
                "peer_running should be false after Command::Stop"
            );

            host.shutdown().await;
            node.shutdown().await;
            drop(pkarr);
            let _ = relay_server.shutdown().await;
        })
        .await
        .expect("restricted_host_stops_cleanly_on_control_stop within 30s");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn restricted_host_wait_exit_is_cancellation_safe() {
        let root = temp_dir("wait-exit-cancel");
        let content = root.join("content");
        let state = root.join("state");
        std::fs::create_dir_all(&content).unwrap();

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

            let mut cfg = RestrictedHostConfig::new(ContentTarget::Dir(content.clone()));
            cfg.state_dir = Some(state.clone());
            cfg.by_name = "cancel-host".to_string();
            let mut host = RestrictedHost::start(node.clone(), cfg)
                .await
                .expect("start RestrictedHost");

            // Cancel a first wait_exit() future via tokio::select! (simulating a progress/stdin wakeup).
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(30)) => {}
                res = host.wait_exit() => {
                    panic!("wait_exit should not resolve before stop: {res:?}");
                }
            }

            // A subsequent wait_exit() must still wait on the running task rather than returning Ok(()).
            assert!(
                tokio::time::timeout(Duration::from_millis(80), host.wait_exit())
                    .await
                    .is_err(),
                "cancelled wait_exit must not detach mesh_task or return Ok(()) immediately"
            );

            crate::sync::control::request_stop(host.layout().state_dir())
                .expect("write stop command");
            tokio::time::timeout(Duration::from_secs(5), host.wait_exit())
                .await
                .expect("wait_exit should complete after Command::Stop")
                .expect("mesh task should exit cleanly");

            host.shutdown().await;
            node.shutdown().await;
            drop(pkarr);
            let _ = relay_server.shutdown().await;
        })
        .await
        .expect("restricted_host_wait_exit_is_cancellation_safe within 30s");

        let _ = std::fs::remove_dir_all(&root);
    }
}
