//! Multi-board streaming wake coordinator and graceful SIGTERM flush.
//!
//! Shares one relay-only [`ServerNode`] (`Endpoint` + `Gossip` + `Router` +
//! `MeshAddressLookup`) using the server's persistent [`ServerIdentityV1`] across
//! all concurrently active board wake sessions (`MAX_CONCURRENT_SESSIONS = 4`),
//! shutting the endpoint down cleanly whenever active sessions drop to zero so
//! scale-to-zero pods hold zero idle relay sockets.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::body::Body;
use bytes::Bytes;
use futures_util::StreamExt;
use iroh::endpoint::PortmapperConfig;
use iroh::protocol::Router;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayConfig, RelayMap, RelayMode, RelayUrl, SecretKey};
use iroh_gossip::{Event, Gossip, GossipReceiver, GossipSender, TopicId};
use serde::Serialize;
use tokio::sync::{broadcast, mpsc, watch, Mutex as AsyncMutex};
use tokio::time::{interval, interval_at, MissedTickBehavior};
use url::Url;

use riftpipe_core::sync::antientropy::{AntiEntropy, AE_TICK_MS};
use riftpipe_core::sync::status::SyncHealthState;
use riftpipe_core::sync::telemetry::{
    confirm_lag_stats, ConnKind, MeshTelemetryStats, NetTelemetryStats, SyncStateSnapshot,
    SyncTelemetryCounters, SyncTelemetrySnapshot, TelemetryClient, TelemetryKind,
    TELEMETRY_SCHEMA_VERSION,
};
use riftpipe_core::security::crypto::BoardSecret;
use riftpipe_core::security::epoch::{board_mode, AccessMode};
use riftpipe_core::sync::blob::{BlobHash, BlobManifest, BLOB_ALPN};
use riftpipe_core::sync::head::head_id_hex;
use riftpipe_core::security::identity::{BoardBinding, DeviceId, DeviceKey, Role};
use riftpipe_core::sync::outqueue::Scope;
use riftpipe_core::network::reconnect::{rejoin_targets, PeerBook, Rejoin};
use riftpipe_core::sync::{
    AuthCompleteAnswers, MeshAssembler, MeshMsg, PROTOCOL_VERSION,
};

use crate::net::Counters;
use crate::net::mesh_address_lookup::MeshAddressLookup;
use crate::server::blob_store::ServerBoardBlobStore;
use crate::server::bundle::{
    BoardBundleV1, BoardMetaV1, BundleError, EnrolledBoard, FORMAT_V1,
};
use crate::server::http::{
    current_time_ms, AdmittedWake, ServerState, WakeDispatchError,
    WakeSessionManager, MAX_CALLERS_PER_BOARD, MAX_CONCURRENT_SESSIONS,
};
use crate::server::storage::StorageError;
use crate::sync::blob_store::blob_hash_hex;
use crate::sync::blob_transport::{
    BlobFetchAuth, BlobRouter, BoardAuthSnapshot, BoardBlobContext,
};
use crate::sync::mesh::{
    auth_catchup, auth_complete_answer, is_catchup_hello, neighbor_up_catchup, note_addr,
    peer_max_age_s, sanitize_peer_addr, spawn_drain_with_counters, Out, SHUTDOWN_FLUSH,
};
#[cfg(test)]
use crate::sync::mesh::spawn_drain;
use crate::sync::tree::TreePeer;

const KEEPALIVE_INTERVAL_SECS: u64 = 5;
const SETTLE_POLL_MS: u64 = 250;
const STATUS_CHANNEL_CAP: usize = 64;
const SHUTDOWN_DRAIN_TIMEOUT_SECS: u64 = 15;

static SCRATCH_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Shared relay-only iroh endpoint + gossip router bound to the server's persistent
/// `EndpointId`. Multiplexes multiple board topics concurrently without kicking
/// sibling boards off the relay.
pub(crate) struct ServerNode {
    pub(crate) endpoint: Endpoint,
    router: Router,
    pub(crate) gossip: Gossip,
    pub(crate) blob_router: BlobRouter,
    pub(crate) lookup: MeshAddressLookup,
    pub(crate) my_id: EndpointId,
}

impl ServerNode {
    pub(crate) async fn bind(
        secret_key: SecretKey,
        allowed_relays: &[Url],
    ) -> Result<Self, String> {
        let lookup = MeshAddressLookup::default();

        // Security: the server's endpoint must never fall back to `presets::N0` or a
        // `PkarrResolver` (n0 DNS / pkarr address lookup). Either would let a caller's
        // `EndpointId` resolve to an attacker-controlled `relay_url`, bypassing
        // `sanitize_peer_addr`'s `ALLOWED_RELAYS` check (SSRF). Always bind with
        // `presets::Minimal`, a `RelayMode::Custom` built only from `allowed_relays`,
        // and the caller-supplied `MeshAddressLookup` as the sole address lookup.
        let map: RelayMap = allowed_relays
            .iter()
            .cloned()
            .map(|u| RelayConfig::new(RelayUrl::from(u), None))
            .collect();
        let builder = Endpoint::builder(iroh::endpoint::presets::Minimal)
            .relay_mode(RelayMode::Custom(map))
            .transport_config(crate::net::transport::mesh_quic_config());

        let builder = builder
            .address_lookup(lookup.clone())
            .portmapper_config(PortmapperConfig::Disabled)
            .clear_ip_transports()
            .secret_key(secret_key);

        let endpoint = builder
            .bind()
            .await
            .map_err(|e| format!("failed to bind server iroh endpoint: {e}"))?;
        let my_id = endpoint.id();
        let gossip = Gossip::builder().spawn(endpoint.clone());
        let blob_router = BlobRouter::new(my_id);
        let router = Router::builder(endpoint.clone())
            .accept(iroh_gossip::ALPN, gossip.clone())
            .accept(BLOB_ALPN, blob_router.clone())
            .spawn();
        Ok(Self {
            endpoint,
            router,
            gossip,
            blob_router,
            lookup,
            my_id,
        })
    }

    pub(crate) async fn subscribe_topic(
        &self,
        board: &BoardSecret,
    ) -> Result<(GossipSender, GossipReceiver), String> {
        let topic = self
            .gossip
            .subscribe(TopicId::from_bytes(board.topic()), Vec::new())
            .await
            .map_err(|e| format!("failed to subscribe gossip topic: {e}"))?;
        Ok(topic.split())
    }

    pub(crate) async fn dial_sanitized(
        &self,
        sender: &GossipSender,
        raw: &EndpointAddr,
        allowed_relays: &[Url],
    ) -> Result<EndpointAddr, String> {
        let clean = sanitize_peer_addr(raw, allowed_relays);
        if clean.id != self.my_id {
            self.lookup.add_endpoint_addr(clean.clone());
            sender
                .join_peers(vec![clean.id])
                .await
                .map_err(|e| format!("failed to join peer: {e}"))?;
        }
        Ok(clean)
    }

    pub(crate) async fn close(&self) {
        let _ = tokio::time::timeout(Duration::from_secs(3), self.router.shutdown()).await;
        let _ = tokio::time::timeout(Duration::from_secs(3), self.endpoint.close()).await;
    }
}

struct SharedNodeSlot {
    node: Option<Arc<ServerNode>>,
    leases: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CancelKind {
    None,
    Shutdown,
    BoardRemoved,
}

struct AttachCaller {
    peer_addr: EndpointAddr,
    caller_is_member: bool,
    caller_device_id: Option<DeviceId>,
    now_ms: u64,
}

struct ActiveSession {
    callers: Arc<AtomicUsize>,
    status_tx: broadcast::Sender<String>,
    attach_tx: mpsc::UnboundedSender<AttachCaller>,
    cancel_tx: watch::Sender<CancelKind>,
    done: watch::Receiver<bool>,
    /// Set once `drive_wake_topic` has picked its `ExitReason` and stopped
    /// reading `attach_tx`, before it flushes/commits. Guards the TOCTOU
    /// between `is_active`/`load_or_cached_meta` and `attach_or_start`: a
    /// caller that lands here while the old session is closing must not
    /// attach to a channel nobody drains, nor race its `commit_state` with a
    /// freshly started session over the old, now-stale `meta`/`meta_etag`.
    closing: Arc<AtomicBool>,
}

struct AlwaysOnBoardHandle {
    callers: Arc<AtomicUsize>,
    attach_tx: mpsc::UnboundedSender<AttachCaller>,
    settle_tx: broadcast::Sender<String>,
    cancel_tx: watch::Sender<CancelKind>,
    done: watch::Receiver<bool>,
}

struct CallerGuard(Arc<AtomicUsize>);

impl Drop for CallerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn create(topic: &[u8; 32]) -> Result<Self, String> {
        let n = SCRATCH_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let fp = topic_fingerprint(topic);
        let dir = std::env::temp_dir().join(format!("riftpipe-srv-{pid}-{fp}-{n}"));
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("failed to create session scratch dir: {e}"))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Multi-board wake session coordinator implementing [`WakeSessionManager`].
pub struct WakeCoordinator {
    state: Arc<ServerState>,
    sessions: AsyncMutex<HashMap<[u8; 32], ActiveSession>>,
    always_on_sessions: AsyncMutex<HashMap<[u8; 32], AlwaysOnBoardHandle>>,
    always_on_supervisor: AsyncMutex<Option<tokio::task::JoinHandle<()>>>,
    node_slot: AsyncMutex<SharedNodeSlot>,
    shutdown_tx: watch::Sender<bool>,
    telemetry_tx: watch::Sender<Option<SyncTelemetrySnapshot>>,
}

impl WakeCoordinator {
    pub fn new(state: Arc<ServerState>) -> Arc<Self> {
        let (shutdown_tx, _) = watch::channel(false);
        let (telemetry_tx, _) = watch::channel(None);
        Arc::new(Self {
            state,
            sessions: AsyncMutex::new(HashMap::new()),
            always_on_sessions: AsyncMutex::new(HashMap::new()),
            always_on_supervisor: AsyncMutex::new(None),
            node_slot: AsyncMutex::new(SharedNodeSlot {
                node: None,
                leases: 0,
            }),
            shutdown_tx,
            telemetry_tx,
        })
    }

    /// Subscribe to structured sync telemetry snapshots emitted by wake and always-on sessions.
    pub fn subscribe_telemetry(&self) -> watch::Receiver<Option<SyncTelemetrySnapshot>> {
        self.telemetry_tx.subscribe()
    }

    /// Return the most recently published telemetry snapshot, if any.
    pub fn latest_telemetry(&self) -> Option<SyncTelemetrySnapshot> {
        self.telemetry_tx.borrow().clone()
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_telemetry(
        &self,
        kind: TelemetryKind,
        topic: &[u8; 32],
        my_id_bytes: &[u8; 32],
        neighbors: &[[u8; 32]],
        _ae: &AntiEntropy,
        peer: &TreePeer,
        out: &Out,
        counters: &SyncTelemetryCounters,
        net_counters: &Counters,
    ) {
        if self.telemetry_tx.receiver_count() == 0 {
            return;
        }
        let now_ms = current_time_ms();
        let out_queue = out.stats();
        let syncer = peer.syncer();
        let mut merged = *counters;
        merged.outbound_shed_total = out_queue.shed_total;
        merged.outbound_coalesced_total = out_queue.coalesced_total;
        merged.hello_diff_files_total = syncer.hello_diff_files_total();
        merged.hello_diff_bytes_total = syncer.hello_diff_bytes_total();

        let write_block = peer.write_block().map(str::to_string);
        let (health, link_state) = if write_block.is_some() {
            (
                SyncHealthState::Held,
                if neighbors.is_empty() { "waiting" } else { "connected" }.to_string(),
            )
        } else if neighbors.is_empty() {
            (SyncHealthState::Offline, "waiting".to_string())
        } else {
            (SyncHealthState::Synced, "connected".to_string())
        };
        let confirm = confirm_lag_stats(&peer.confirm_snapshot(), now_ms);
        let snap = SyncTelemetrySnapshot {
            v: TELEMETRY_SCHEMA_VERSION,
            kind,
            ts_ms: now_ms,
            board_fp: topic_fingerprint(topic),
            device_id: data_encoding::HEXLOWER.encode(my_id_bytes),
            client: TelemetryClient::Server,
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            protocol_version: PROTOCOL_VERSION,
            sync: SyncStateSnapshot {
                health,
                link_state,
                write_block,
                peers: neighbors.len(),
                conn_kind: ConnKind::Relay,
            },
            out_queue,
            mesh: MeshTelemetryStats::from(merged),
            net: NetTelemetryStats {
                bytes_sent_total: net_counters.sent.load(Ordering::Relaxed),
                bytes_recv_total: net_counters.recv.load(Ordering::Relaxed),
            },
            confirm,
            wal: None,
        };
        let _ = self.telemetry_tx.send(Some(snap));
    }
    pub async fn active_session_count(&self) -> usize {
        self.sessions.lock().await.len()
    }

    pub(crate) async fn acquire_node(&self) -> Result<Arc<ServerNode>, String> {
        let mut slot = self.node_slot.lock().await;
        if let Some(node) = slot.node.clone() {
            slot.leases += 1;
            return Ok(node);
        }
        let sk = self.state.identity().endpoint_secret_key();
        let node = Arc::new(ServerNode::bind(sk, &self.state.config().allowed_relays).await?);
        slot.node = Some(node.clone());
        slot.leases = 1;
        Ok(node)
    }

    pub(crate) async fn release_node(&self) {
        let mut slot = self.node_slot.lock().await;
        if slot.leases > 0 {
            slot.leases -= 1;
        }
        if slot.leases == 0 {
            if let Some(node) = slot.node.take() {
                node.close().await;
            }
        }
    }

    /// Trigger graceful SIGTERM shutdown: signal every active wake session to flush
    /// state to storage, await completion (bounded), and close the shared endpoint.
    pub async fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(handle) = self.always_on_supervisor.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        }
        let mut waiters: Vec<watch::Receiver<bool>> = {
            let guard = self.sessions.lock().await;
            for session in guard.values() {
                let _ = session.cancel_tx.send(CancelKind::Shutdown);
            }
            guard.values().map(|s| s.done.clone()).collect()
        };
        {
            let guard = self.always_on_sessions.lock().await;
            for session in guard.values() {
                let _ = session.cancel_tx.send(CancelKind::Shutdown);
            }
            waiters.extend(guard.values().map(|s| s.done.clone()));
        }

        let drain = async {
            for mut done in waiters {
                let _ = done.wait_for(|&finished| finished).await;
            }
            // Wait briefly for the maps to empty if a session finished just before notified().
            while !self.sessions.lock().await.is_empty()
                || !self.always_on_sessions.lock().await.is_empty()
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let _ = tokio::time::timeout(Duration::from_secs(SHUTDOWN_DRAIN_TIMEOUT_SECS), drain).await;

        let mut slot = self.node_slot.lock().await;
        if let Some(node) = slot.node.take() {
            slot.leases = 0;
            node.close().await;
        }
    }

    fn ndjson_stream(rx: broadcast::Receiver<String>, guard: CallerGuard) -> Body {
        let first = futures_util::stream::once(async {
            Ok::<Bytes, std::io::Error>(Bytes::from_static(b"{\"status\":\"waking\"}\n"))
        });
        let rest = futures_util::stream::unfold((rx, guard), |(mut rx, guard)| async move {
            loop {
                match rx.recv().await {
                    Ok(line) => {
                        return Some((
                            Ok::<Bytes, std::io::Error>(Bytes::from(line)),
                            (rx, guard),
                        ));
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            }
        });
        Body::from_stream(first.chain(rest))
    }

    /// Attach or start a wake session on an `Arc<WakeCoordinator>`.
    async fn attach_or_start_arc(
        self: &Arc<Self>,
        wake: AdmittedWake,
    ) -> Result<Body, WakeDispatchError> {
        if *self.shutdown_tx.borrow() {
            return Err(WakeDispatchError::Internal("server shutting down".to_string()));
        }

        // If `--always-on` already holds this board open, attach the caller directly to it.
        if let Some(ao) = self.always_on_sessions.lock().await.get(&wake.topic) {
            if ao.callers.load(Ordering::Acquire) >= MAX_CALLERS_PER_BOARD {
                return Err(WakeDispatchError::TooManyCallers);
            }
            ao.callers.fetch_add(1, Ordering::AcqRel);
            let caller_guard = CallerGuard(ao.callers.clone());
            let mut settle_rx = ao.settle_tx.subscribe();
            let _ = ao.attach_tx.send(AttachCaller {
                peer_addr: wake.peer_addr,
                caller_is_member: wake.caller_is_member,
                caller_device_id: wake.caller_device_id,
                now_ms: wake.now_ms,
            });
            let cap = Duration::from_secs(self.state.config().wake_cap_secs);
            let head_hex = head_id_hex(&wake.enrolled.board);
            let (tx, rx) = broadcast::channel(STATUS_CHANNEL_CAP);
            tokio::spawn(async move {
                let deadline = tokio::time::Instant::now() + cap;
                let mut keepalive = interval_at(
                    tokio::time::Instant::now() + Duration::from_secs(KEEPALIVE_INTERVAL_SECS),
                    Duration::from_secs(KEEPALIVE_INTERVAL_SECS),
                );
                keepalive.set_missed_tick_behavior(MissedTickBehavior::Skip);
                loop {
                    tokio::select! {
                        _ = tokio::time::sleep_until(deadline) => {
                            let _ = tx.send(format_terminal_line("timeout", &head_hex, false));
                            break;
                        }
                        _ = keepalive.tick() => {
                            let _ = tx.send("{\"status\":\"syncing\"}\n".to_string());
                        }
                        msg = settle_rx.recv() => {
                            match msg {
                                Ok(line) => {
                                    let _ = tx.send(line);
                                    break;
                                }
                                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(broadcast::error::RecvError::Closed) => {
                                    let _ = tx.send(format_terminal_line("timeout", &head_hex, false));
                                    break;
                                }
                            }
                        }
                    }
                }
            });
            return Ok(Self::ndjson_stream(rx, caller_guard));
        }

        let mut guard = self.sessions.lock().await;
        if let Some(existing) = guard.get(&wake.topic) {
            // The session has picked its `ExitReason` and stopped reading `attach_tx`
            // (about to flush/commit). Reject rather than attach to a channel nobody
            // drains or let a freshly started session race its commit over stale
            // `meta`/`meta_etag`; the caller retries once this one is gone from `guard`.
            if existing.closing.load(Ordering::Acquire) {
                return Err(WakeDispatchError::SessionClosing);
            }
            if existing.callers.load(Ordering::Acquire) >= MAX_CALLERS_PER_BOARD {
                return Err(WakeDispatchError::TooManyCallers);
            }
            existing.callers.fetch_add(1, Ordering::AcqRel);
            let caller_guard = CallerGuard(existing.callers.clone());
            let rx = existing.status_tx.subscribe();
            let _ = existing.attach_tx.send(AttachCaller {
                peer_addr: wake.peer_addr,
                caller_is_member: wake.caller_is_member,
                caller_device_id: wake.caller_device_id,
                now_ms: wake.now_ms,
            });
            return Ok(Self::ndjson_stream(rx, caller_guard));
        }

        if guard.len() >= MAX_CONCURRENT_SESSIONS {
            return Err(WakeDispatchError::TooManySessions);
        }

        let (status_tx, status_rx) = broadcast::channel(STATUS_CHANNEL_CAP);
        let (attach_tx, attach_rx) = mpsc::unbounded_channel();
        let (cancel_tx, cancel_rx) = watch::channel(CancelKind::None);
        let callers = Arc::new(AtomicUsize::new(1));
        let caller_guard = CallerGuard(callers.clone());
        let (done_tx, done_rx) = watch::channel(false);
        let closing = Arc::new(AtomicBool::new(false));

        let topic = wake.topic;
        guard.insert(
            topic,
            ActiveSession {
                callers,
                status_tx: status_tx.clone(),
                attach_tx,
                cancel_tx,
                done: done_rx,
                closing: closing.clone(),
            },
        );
        drop(guard);

        let coord = Arc::clone(self);
        let shutdown_rx = self.shutdown_tx.subscribe();
        tokio::spawn(async move {
            coord
                .clone()
                .run_wake_session(wake, status_tx, attach_rx, cancel_rx, shutdown_rx, closing)
                .await;
            {
                let mut map = coord.sessions.lock().await;
                map.remove(&topic);
            }
            let _ = done_tx.send(true);
        });

        Ok(Self::ndjson_stream(status_rx, caller_guard))
    }

    async fn run_wake_session(
        self: Arc<Self>,
        wake: AdmittedWake,
        status_tx: broadcast::Sender<String>,
        mut attach_rx: mpsc::UnboundedReceiver<AttachCaller>,
        mut cancel_rx: watch::Receiver<CancelKind>,
        mut shutdown_rx: watch::Receiver<bool>,
        closing: Arc<AtomicBool>,
    ) {
        let topic = wake.topic;
        let fp_hex = topic_fingerprint(&topic);
        let board = wake.enrolled.board;
        let head_hex_default = head_id_hex(&board);

        let scratch = match ScratchDir::create(&topic) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[server] board {fp_hex}: {e}");
                let _ = status_tx.send(format_terminal_line("timeout", &head_hex_default, false));
                return;
            }
        };
        let blob_cache = match BlobCacheDir::create(&topic) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("[server] board {fp_hex}: {e}");
                let _ = status_tx.send(format_terminal_line("timeout", &head_hex_default, false));
                return;
            }
        };

        // 1. Load bundle (enforcing bundle_gen >= meta.min_bundle_gen) or initialize on first wake.
        let loaded = match load_board_bundle(
            &self.state,
            &board,
            &wake.meta,
            &self.state.identity().enc_key(),
        )
        .await
        {
            Ok(b) => b,
            Err(e) => {
                eprintln!("[server] board {fp_hex}: bundle load failed: {e}");
                let _ = status_tx.send(format_terminal_line("timeout", &head_hex_default, false));
                return;
            }
        };
        let (mut bundle, bundle_etag) = loaded;

        // 1b. Hydrate any persisted large-file blobs into the session blob cache dir.
        let mut hydrated_blobs = match self
            .state
            .board_blob_store()
            .hydrate_board_blobs(&topic, blob_cache.path())
            .await
        {
            Ok(blobs) => blobs,
            Err(e) => {
                eprintln!("[server] board {fp_hex}: hydrate board blobs failed: {e}");
                HashMap::new()
            }
        };

        // 2. Restore TreePeer + PeerBook from bundle, hydrated blobs & meta.
        let mut peer = build_server_peer_with_blobs(
            &board,
            &wake.meta,
            &bundle,
            self.state.identity().device_key(),
            self.state.config().allow_dev_urls,
            &hydrated_blobs,
        );
        if let Err(e) = peer.materialize_bundle_dir(scratch.path()) {
            eprintln!("[server] board {fp_hex}: materialize bundle dir failed: {e}");
            let _ = status_tx.send(format_terminal_line("timeout", &head_hex_default, false));
            return;
        }
        let mut book = PeerBook::decode(topic, &bundle.peers);
        let initial_fp = StateFingerprint::of(&peer);
        let mut last_fp = initial_fp.clone();

        // 3. Acquire shared relay-only ServerNode & subscribe to topic.
        let node = match self.acquire_node().await {
            Ok(n) => n,
            Err(e) => {
                eprintln!("[server] board {fp_hex}: {e}");
                let _ = status_tx.send(format_terminal_line("timeout", &head_hex_default, false));
                return;
            }
        };

        let result = self
            .drive_wake_topic(
                &node,
                &wake,
                &board,
                &mut peer,
                &mut book,
                &mut bundle,
                bundle_etag,
                &initial_fp,
                &mut last_fp,
                scratch.path(),
                blob_cache.path(),
                &mut hydrated_blobs,
                &status_tx,
                &mut attach_rx,
                &mut cancel_rx,
                &mut shutdown_rx,
                &closing,
            )
            .await;

        self.release_node().await;

        let line = match result {
            Ok(line) => line,
            Err(e) => {
                eprintln!("[server] board {fp_hex}: wake session error: {e}");
                format_terminal_line("timeout", &head_hex_default, false)
            }
        };
        let _ = status_tx.send(line);
    }

    #[allow(clippy::too_many_arguments)]
    async fn drive_wake_topic(
        &self,
        node: &Arc<ServerNode>,
        wake: &AdmittedWake,
        board: &BoardSecret,
        peer: &mut TreePeer,
        book: &mut PeerBook,
        bundle: &mut BoardBundleV1,
        bundle_etag: Option<String>,
        initial_fp: &StateFingerprint,
        last_fp: &mut StateFingerprint,
        scratch_dir: &Path,
        blob_cache_dir: &Path,
        hydrated_blobs: &mut HashMap<BlobHash, (PathBuf, BlobManifest)>,
        status_tx: &broadcast::Sender<String>,
        attach_rx: &mut mpsc::UnboundedReceiver<AttachCaller>,
        cancel_rx: &mut watch::Receiver<CancelKind>,
        shutdown_rx: &mut watch::Receiver<bool>,
        closing: &Arc<AtomicBool>,
    ) -> Result<String, String> {
        let topic = wake.topic;
        let head_hex_default = head_id_hex(board);
        let allowed_relays = &self.state.config().allowed_relays;
        let my_id = node.my_id;
        let my_id_bytes = *my_id.as_bytes();
        let cipher = Arc::new(board.mesh_cipher());

        let (sender, mut receiver) = node.subscribe_topic(board).await?;
        let out = Out::new();
        let net_counters = Arc::new(Counters::default());
        let _drain = spawn_drain_with_counters(
            sender.clone(),
            cipher.clone(),
            out.clone(),
            Some(net_counters.clone()),
        );
        let mut telemetry_counters = SyncTelemetryCounters::default();
        // Seed remembered peers (relay-only, allowlist-filtered) + initial caller's sanitized addr.
        seed_sanitized_book(&node.lookup, book, my_id_bytes, allowed_relays);
        let mut dial_targets: Vec<EndpointId> = Vec::new();
        let clean_initial = node
            .dial_sanitized(&sender, &wake.peer_addr, allowed_relays)
            .await?;
        if clean_initial.id != my_id {
            dial_targets.push(clean_initial.id);
        }
        // Also dial remembered peers from the persisted PeerBook.
        let mut book_peers = Vec::new();
        for id in book.ids() {
            if let Ok(pid) = EndpointId::from_bytes(id) {
                if pid != my_id && !dial_targets.contains(&pid) {
                    book_peers.push(pid);
                }
            }
        }
        if !book_peers.is_empty() {
            let _ = sender.join_peers(book_peers).await;
        }

        // Caller tracking across initial + attached callers.
        let mut saw_member_caller = wake.caller_is_member;
        let mut saw_link_caller = !wake.caller_is_member;
        let mut latest_wake_ms = wake.now_ms;
        let mut authorized_caller_devices: HashMap<[u8; 32], DeviceId> = HashMap::new();
        let mut unapproved_restricted_candidates: HashSet<[u8; 32]> = HashSet::new();
        if let Some(dev_id) = wake.caller_device_id {
            authorized_caller_devices.insert(*clean_initial.id.as_bytes(), dev_id);
        } else if peer.mode().seals_content() {
            unapproved_restricted_candidates.insert(*clean_initial.id.as_bytes());
        }

        let mut auth_complete_sent_to: HashSet<[u8; 32]> = HashSet::new();
        let mut replayed_inbox_to: HashSet<[u8; 32]> = HashSet::new();
        // Content-confirmed evidence of the Admin (a verified author, `AuthComplete`
        // from a peer we recognize as Admin, or a pre-seed LinkEditor proof) — never set
        // from a bare `NeighborUp`, so `should_mark_auth_caught_up` can't flip on the
        // first unrelated gossip frame after the Admin merely dials in.
        let mut admin_auth_confirmed = false;

        let mut wake_deposits: HashMap<[u8; 32], usize> = HashMap::new();
        let mut total_deposits: usize = 0;

        let board_blob_ctx = Arc::new(BoardBlobContext::new(build_server_board_auth_snapshot(
            *board,
            peer,
            hydrated_blobs,
        )));
        let _blob_reg =
            BoardBlobRegistration::register(&node.blob_router, topic, Arc::clone(&board_blob_ctx));
        let (blob_done_tx, mut blob_done_rx) = mpsc::unbounded_channel::<ServerBlobFetchResult>();
        let mut in_flight_blobs: HashSet<BlobHash> = HashSet::new();

        let mut assembler = MeshAssembler::new();
        let ae_t0 = Instant::now();
        let ae_now = move || ae_t0.elapsed().as_millis() as u64;
        let mut ae = AntiEntropy::new(ae_now(), rand::random::<u64>());
        let (mut seen_evictions, mut seen_shed) = (0u64, 0u64);
        let mut auth_complete_answers = AuthCompleteAnswers::default();
        let mut rejoin = Rejoin::new();
        rejoin.on_neighbors(0, current_time_ms());
        let peer_max_age = peer_max_age_s();

        let session_start = Instant::now();
        let grace = Duration::from_secs(self.state.config().wake_grace_secs);
        let no_peer_deadline =
            tokio::time::Instant::from_std(session_start + Duration::from_secs(self.state.config().wake_no_peer_secs));
        let cap_deadline =
            tokio::time::Instant::from_std(session_start + Duration::from_secs(self.state.config().wake_cap_secs));

        let mut keepalive_tick = interval_at(
            tokio::time::Instant::from_std(session_start + Duration::from_secs(KEEPALIVE_INTERVAL_SECS)),
            Duration::from_secs(KEEPALIVE_INTERVAL_SECS),
        );
        keepalive_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let mut ae_tick = interval(Duration::from_millis(AE_TICK_MS));
        ae_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let mut settle_tick = interval(Duration::from_millis(SETTLE_POLL_MS));
        settle_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let mut rejoin_tick = interval(Duration::from_secs(1));
        rejoin_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let mut ever_connected = false;
        let mut last_quiet_reset = session_start;
        let mut last_request_msg_at: Option<Instant> = None;

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum ExitReason {
            Settled,
            NoPeer,
            Timeout,
            Shutdown,
            BoardRemoved,
        }

        let exit_reason: ExitReason = loop {
            if *cancel_rx.borrow() == CancelKind::BoardRemoved {
                break ExitReason::BoardRemoved;
            }
            if *cancel_rx.borrow() == CancelKind::Shutdown || *shutdown_rx.borrow() {
                break ExitReason::Shutdown;
            }

            tokio::select! {
                _ = cancel_rx.changed() => {
                    match *cancel_rx.borrow() {
                        CancelKind::BoardRemoved => break ExitReason::BoardRemoved,
                        CancelKind::Shutdown => break ExitReason::Shutdown,
                        CancelKind::None => {}
                    }
                }
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break ExitReason::Shutdown;
                    }
                }
                _ = tokio::time::sleep_until(cap_deadline) => {
                    break ExitReason::Timeout;
                }
                _ = tokio::time::sleep_until(no_peer_deadline), if !ever_connected => {
                    break ExitReason::NoPeer;
                }
                Some(attached) = attach_rx.recv() => {
                    saw_member_caller |= attached.caller_is_member;
                    saw_link_caller |= !attached.caller_is_member;
                    latest_wake_ms = latest_wake_ms.max(attached.now_ms);
                    if let Ok(clean) = node
                        .dial_sanitized(&sender, &attached.peer_addr, allowed_relays)
                        .await
                    {
                        let ep_bytes = *clean.id.as_bytes();
                        if clean.id != my_id && !dial_targets.contains(&clean.id) {
                            dial_targets.push(clean.id);
                        }
                        if let Some(dev_id) = attached.caller_device_id {
                            authorized_caller_devices.insert(ep_bytes, dev_id);
                        } else if peer.mode().seals_content() {
                            unapproved_restricted_candidates.insert(ep_bytes);
                        }
                    }
                }
                _ = keepalive_tick.tick() => {
                    let _ = status_tx.send("{\"status\":\"syncing\"}\n".to_string());
                }
                _ = rejoin_tick.tick() => {
                    let now = current_time_ms();
                    if rejoin.due(now) {
                        if let Some(age) = peer_max_age {
                            book.prune(unix_now_secs(), age);
                        }
                        seed_sanitized_book(&node.lookup, book, my_id_bytes, allowed_relays);
                        let mut targets: Vec<EndpointId> = dial_targets.clone();
                        for b in rejoin_targets(None, book, my_id_bytes) {
                            if let Ok(pid) = EndpointId::from_bytes(&b) {
                                if pid != my_id && !targets.contains(&pid) {
                                    targets.push(pid);
                                }
                            }
                        }
                        if !targets.is_empty() {
                            let _ = sender.join_peers(targets).await;
                        }
                    }
                }
                _ = ae_tick.tick() => {
                    let now = ae_now();
                    let ev = assembler.evictions();
                    let mut anomaly = false;
                    if ev != seen_evictions {
                        seen_evictions = ev;
                        telemetry_counters.assembler_evicted_total = ev;
                        ae.on_loss(now);
                        anomaly = true;
                    }
                    let shed = out.shed();
                    if shed != seen_shed {
                        seen_shed = shed;
                        ae.on_loss(now);
                        anomaly = true;
                    }
                    let neighbors: Vec<[u8; 32]> =
                        receiver.neighbors().map(|n| *n.as_bytes()).collect();
                    if let Some(scope) = ae.poll(now, peer.generation(), &neighbors) {
                        if let Some(mm) = peer.sign_mesh(peer.hello()) {
                            out.push(scope, None, &mm);
                            telemetry_counters.hello_sent_total += 1;
                        }
                    }
                    sync_pending_server_blobs(
                        peer,
                        board,
                        &topic,
                        &node.endpoint,
                        &receiver,
                        &dial_targets,
                        scratch_dir,
                        blob_cache_dir,
                        hydrated_blobs,
                        &board_blob_ctx,
                        &mut in_flight_blobs,
                        &blob_done_tx,
                        self.state.board_blob_store(),
                    );
                    self.publish_telemetry(
                        if anomaly { TelemetryKind::Anomaly } else { TelemetryKind::Periodic },
                        &topic,
                        &my_id_bytes,
                        &neighbors,
                        &ae,
                        peer,
                        &out,
                        &telemetry_counters,
                        &net_counters,
                    );
                }
                Some(done) = blob_done_rx.recv() => {
                    in_flight_blobs.remove(&done.manifest.file_hash);
                    match done.result {
                        Ok(()) => {
                            hydrated_blobs.insert(
                                done.manifest.file_hash,
                                (done.blob_path, done.manifest.clone()),
                            );
                            if peer.complete_blob_materialization(
                                scratch_dir,
                                &done.rel,
                                done.version,
                                done.manifest,
                            ) {
                                board_blob_ctx.update(build_server_board_auth_snapshot(
                                    *board,
                                    peer,
                                    hydrated_blobs,
                                ));
                                let fp = StateFingerprint::of(peer);
                                if fp != *last_fp {
                                    *last_fp = fp;
                                    last_quiet_reset = Instant::now();
                                }
                            }
                        }
                        Err(e) => {
                            eprintln!(
                                "[server] board {}: blob fetch/persist failed for {}: {e}",
                                topic_fingerprint(&topic),
                                done.rel
                            );
                        }
                    }
                }
                _ = settle_tick.tick(), if ever_connected => {
                    let neighbors: Vec<[u8; 32]> =
                        receiver.neighbors().map(|n| *n.as_bytes()).collect();
                    let blobs_settled =
                        in_flight_blobs.is_empty() && peer.pending_blobs().is_empty();
                    let quiet = last_quiet_reset.elapsed() >= grace
                        && last_request_msg_at.is_none_or(|t| t.elapsed() >= grace);
                    if quiet && blobs_settled && out.drained() {
                        let neighbors_ok = if neighbors.is_empty() {
                            true
                        } else {
                            neighbors.iter().all(|n| {
                                ae.is_confirmed(n)
                                    || (peer.mode().seals_content()
                                        && auth_complete_sent_to.contains(n)
                                        && unapproved_restricted_candidates.contains(n)
                                        && last_request_msg_at.is_none_or(|t| t.elapsed() >= grace))
                            })
                        };
                        if neighbors_ok {
                            break ExitReason::Settled;
                        }
                    }
                }
                ev = receiver.next() => {
                    let ev = match ev {
                        Some(Ok(ev)) => ev,
                        None | Some(Err(_)) => break ExitReason::Timeout,
                    };
                    match ev {
                        Event::NeighborUp(id) => {
                            let id_bytes = *id.as_bytes();
                            ever_connected = true;
                            last_quiet_reset = Instant::now();
                            for (scope, key, m) in neighbor_up_catchup(peer, my_id_bytes, true) {
                                if is_catchup_hello(&m) {
                                    telemetry_counters.hello_sent_total += 1;
                                }
                                out.push(scope, key, &m);
                            }
                            if peer.is_auth_caught_up() && !peer.auth_recovery_blocked() {
                                auth_complete_sent_to.insert(id_bytes);
                            }
                            ae.on_neighbor_up(ae_now(), id_bytes);
                            let list: Vec<[u8; 32]> =
                                receiver.neighbors().map(|n| *n.as_bytes()).collect();
                            out.swarm(&MeshMsg::Presence {
                                id: my_id_bytes,
                                neighbors: list.clone(),
                            });
                            let _ = book.note_at(id_bytes, my_id_bytes, unix_now_secs());
                            let _ = note_addr(&node.endpoint, book, id).await;
                            rejoin.on_neighbors(list.len(), current_time_ms());

                            if authorized_caller_devices
                                .get(&id_bytes)
                                .is_some_and(|d| peer.trust_log().role(d) == Some(Role::Admin))
                            {
                                replay_inbox_to_admin(
                                    peer,
                                    &topic,
                                    id_bytes,
                                    &mut replayed_inbox_to,
                                    &out,
                                );
                            }
                        }
                        Event::NeighborDown(id) => {
                            let id_bytes = *id.as_bytes();
                            let _ = book.touch(id_bytes, unix_now_secs());
                            let _ = note_addr(&node.endpoint, book, id).await;
                            let list: Vec<[u8; 32]> =
                                receiver.neighbors().map(|n| *n.as_bytes()).collect();
                            out.swarm(&MeshMsg::Version {
                                id: my_id_bytes,
                                proto: PROTOCOL_VERSION,
                            });
                            out.swarm(&MeshMsg::Presence {
                                id: my_id_bytes,
                                neighbors: list.clone(),
                            });
                            rejoin.on_neighbors(list.len(), current_time_ms());
                        }
                        Event::Lagged => {
                            ae.on_loss(ae_now());
                            telemetry_counters.lagged_total += 1;
                            let neighbors: Vec<[u8; 32]> =
                                receiver.neighbors().map(|n| *n.as_bytes()).collect();
                            self.publish_telemetry(
                                TelemetryKind::Anomaly,
                                &topic,
                                &my_id_bytes,
                                &neighbors,
                                &ae,
                                peer,
                                &out,
                                &telemetry_counters,
                                &net_counters,
                            );
                        }
                        Event::Received(m) => {
                            net_counters.recv.fetch_add(m.content.len() as u64, Ordering::Relaxed);
                            let from = *m.delivered_from.as_bytes();
                            let is_direct = m.scope.is_direct();
                            let Some(plain) = cipher.open(&m.content) else { continue };
                            let Some(gm) = assembler.feed(&plain) else { continue };
                            match gm {
                                MeshMsg::Presence { id, .. } => {
                                    if id != my_id_bytes {
                                        let _ = book.note_at(id, my_id_bytes, unix_now_secs());
                                    }
                                }
                                MeshMsg::Version { .. } | MeshMsg::ClaimDelegation(_) => {}
                                MeshMsg::AuthComplete { id: _, founder } => {
                                    // Sent only by a peer that already `hosts` the board and
                                    // `is_auth_caught_up()` itself (see `auth_catchup`); it
                                    // carries no signature, so trust it only when `from` is a
                                    // caller we cryptographically verified at `/wake` time and
                                    // our own fresh trust log still lists them as Admin.
                                    if !peer.is_auth_caught_up()
                                        && authorized_caller_devices.get(&from).is_some_and(|d| {
                                            peer.trust_log().role(d) == Some(Role::Admin)
                                        })
                                        && (peer.founder().is_none() || founder == peer.founder())
                                    {
                                        admin_auth_confirmed = true;
                                        peer.set_auth_caught_up(true);
                                        on_auth_caught_up(
                                            peer,
                                            my_id_bytes,
                                            &receiver,
                                            &mut auth_complete_sent_to,
                                            &out,
                                        );
                                    }
                                }
                                MeshMsg::AuthCompleteRequest => {
                                    if is_direct
                                        && auth_complete_answers.due(from, current_time_ms())
                                    {
                                        let msgs = auth_complete_answer(peer, my_id_bytes, true);
                                        if !msgs.is_empty() && peer.is_auth_caught_up() {
                                            auth_complete_sent_to.insert(from);
                                        }
                                        for (scope, key, msg) in msgs {
                                            if is_catchup_hello(&msg) {
                                                telemetry_counters.hello_sent_total += 1;
                                            }
                                            out.push(scope, key, &msg);
                                        }
                                    }
                                }
                                MeshMsg::Request(req) => {
                                    let requester = req.verify().then_some(req.device_id);
                                    if let Some(req_dev) = requester {
                                        if !peer.trust_log().is_authorized(&req_dev)
                                            && Some(req_dev) != peer.device_id()
                                        {
                                            unapproved_restricted_candidates.insert(from);
                                            last_request_msg_at = Some(Instant::now());
                                            last_quiet_reset = Instant::now();
                                        }
                                    }
                                    peer.ingest_request_limited(
                                        req,
                                        from,
                                        scratch_dir,
                                        &mut wake_deposits,
                                        &mut total_deposits,
                                    );
                                    for m in peer.maintenance() {
                                        out.push(Scope::Swarm, None, &m);
                                    }
                                    if let Some(req_dev) = requester {
                                        for m in peer.auth_resend(req_dev) {
                                            out.push(Scope::Swarm, None, &m);
                                        }
                                    }
                                    peer.save_auth(scratch_dir);
                                }
                                other => {
                                    // Pre-seed claimed LinkEditor case: an Admin's verified
                                    // unsealed SignedSync proves the claimed board is LinkEditor
                                    // so lift the LinkEditor holdback before applying it.
                                    if !peer.is_auth_caught_up() {
                                        if let MeshMsg::SignedSync(ref sw) = other {
                                            if sw.verified(peer.trust_log()).is_some()
                                                && peer.trust_log().role(&sw.author)
                                                    == Some(Role::Admin)
                                                && board_mode(peer.trust_log(), true)
                                                    == AccessMode::LinkEditor
                                            {
                                                admin_auth_confirmed = true;
                                                peer.set_auth_caught_up(true);
                                                on_auth_caught_up(
                                                    peer,
                                                    my_id_bytes,
                                                    &receiver,
                                                    &mut auth_complete_sent_to,
                                                    &out,
                                                );
                                            }
                                        }
                                    }

                                    let ob = peer.authorize_and_apply(other, scratch_dir);
                                    let ob_hello = ob.hello;
                                    let ob_author = ob.author;
                                    if let (Some(c), true) = (ob_hello, is_direct) {
                                        ae.on_hello(ae_now(), from, c);
                                    }
                                    for (key, r) in ob.keyed_swarm() {
                                        out.push(Scope::Swarm, key, &r);
                                    }

                                    let author_is_admin = ob_author.is_some_and(|d| {
                                        peer.trust_log().role(&d) == Some(Role::Admin)
                                    });
                                    let caller_is_admin = authorized_caller_devices
                                        .get(&from)
                                        .is_some_and(|d| {
                                            peer.trust_log().role(d) == Some(Role::Admin)
                                        });
                                    if author_is_admin || caller_is_admin {
                                        admin_auth_confirmed = true;
                                        replay_inbox_to_admin(
                                            peer,
                                            &topic,
                                            from,
                                            &mut replayed_inbox_to,
                                            &out,
                                        );
                                    }

                                    // Check pre-seed -> auth_caught_up transition.
                                    if !peer.is_auth_caught_up()
                                        && should_mark_auth_caught_up(
                                            peer,
                                            wake.meta.claimed,
                                            wake.meta.seed_device_id,
                                            admin_auth_confirmed,
                                            ob_author,
                                            ob_hello.is_some(),
                                            from,
                                            &authorized_caller_devices,
                                        )
                                    {
                                        peer.set_auth_caught_up(true);
                                        on_auth_caught_up(
                                            peer,
                                            my_id_bytes,
                                            &receiver,
                                            &mut auth_complete_sent_to,
                                            &out,
                                        );
                                    }
                                }
                            }

                            let fp = StateFingerprint::of(peer);
                            if fp != *last_fp {
                                *last_fp = fp;
                                last_quiet_reset = Instant::now();
                                board_blob_ctx.update(build_server_board_auth_snapshot(
                                    *board,
                                    peer,
                                    hydrated_blobs,
                                ));
                            }
                            sync_pending_server_blobs(
                                peer,
                                board,
                                &topic,
                                &node.endpoint,
                                &receiver,
                                &dial_targets,
                                scratch_dir,
                                blob_cache_dir,
                                hydrated_blobs,
                                &board_blob_ctx,
                                &mut in_flight_blobs,
                                &blob_done_tx,
                                self.state.board_blob_store(),
                            );
                        }
                        _ => {}
                    }
                }
            }
        };

        // Stop accepting attaches/skip-cooldown races the instant the exit path is
        // chosen: `attach_rx` is no longer polled past this point, and `commit_state`
        // below is about to persist `meta`/`bundle`, so a concurrently admitted wake
        // must not attach here or start a second session against the pre-commit meta.
        closing.store(true, Ordering::Release);

        // If administratively removed, abort immediately without persisting back to storage.
        if exit_reason == ExitReason::BoardRemoved {
            drop(receiver);
            drop(sender);
            return Ok(format_terminal_line("timeout", &head_hex_default, false));
        }

        // Flush any pending outbound messages (e.g. AuthComplete, InboxOverflow, sync replies)
        // and refresh neighbor last-seen timestamps before closing the topic.
        let _ = out.flush(SHUTDOWN_FLUSH).await;
        let now_s = unix_now_secs();
        for n in receiver.neighbors() {
            let _ = book.touch(*n.as_bytes(), now_s);
            let _ = note_addr(&node.endpoint, book, n).await;
        }
        drop(receiver);
        drop(sender);

        let exit_ms = current_time_ms().max(latest_wake_ms);
        let mut next_meta = wake.meta.clone();
        if saw_member_caller {
            next_meta.last_member_wake_ms = next_meta.last_member_wake_ms.max(exit_ms);
        }
        if saw_link_caller {
            next_meta.last_link_wake_ms = next_meta.last_link_wake_ms.max(exit_ms);
        }

        if exit_reason == ExitReason::NoPeer {
            match self
                .state
                .store()
                .commit_state(
                    board,
                    &self.state.identity().device_key(),
                    next_meta,
                    Some(wake.meta_etag.clone()),
                    None,
                    false,
                    exit_ms,
                )
                .await
            {
                Ok(res) => {
                    self.state
                        .update_cached_meta(topic, res.meta, res.meta_etag)
                        .await;
                }
                Err(e) => {
                    eprintln!(
                        "[server] board {}: no_peer meta cooldown commit failed: {e}",
                        topic_fingerprint(&topic)
                    );
                }
            }
            return Ok("{\"status\":\"no_peer\",\"saved\":false}\n".to_string());
        }

        // Settled, Timeout, or Shutdown: commit bundle+meta+head if state changed, else meta cooldown.
        let final_fp = StateFingerprint::of(peer);
        let state_changed = final_fp != *initial_fp
            || (bundle_etag.is_none() && ever_connected && peer.is_auth_caught_up());

        next_meta.claimed |= peer.founder().is_some();
        next_meta.auth_caught_up |= peer.is_auth_caught_up();
        next_meta.trust = peer.trust_entries().to_vec();

        let commit_bundle = if state_changed {
            let snap = peer.export_bundle_state();
            bundle.format = FORMAT_V1;
            bundle.topic = topic;
            bundle.board = *board;
            bundle.claimed = next_meta.claimed;
            bundle.auth_caught_up = next_meta.auth_caught_up;
            bundle.inbox_overflow = snap.inbox_overflow;
            bundle.durable_paths = snap.durable_paths;
            bundle.files = snap.files;
            bundle.trust = snap.trust;
            bundle.epochs = snap.epochs;
            bundle.pending_requests = snap.pending_requests;
            bundle.peers = book.encode();
            Some((bundle.clone(), bundle_etag))
        } else {
            None
        };

        let (saved, head_hex) = match self
            .state
            .store()
            .commit_state(
                board,
                &self.state.identity().device_key(),
                next_meta,
                Some(wake.meta_etag.clone()),
                commit_bundle,
                state_changed,
                exit_ms,
            )
            .await
        {
            Ok(res) => {
                self.state
                    .update_cached_meta(topic, res.meta, res.meta_etag)
                    .await;
                (
                    state_changed,
                    res.head_id_hex.unwrap_or(head_hex_default),
                )
            }
            Err(e) => {
                return Err(format!("commit_state failed: {e}"));
            }
        };

        let status = match exit_reason {
            ExitReason::Settled => "settled",
            ExitReason::Timeout | ExitReason::Shutdown => "timeout",
            ExitReason::NoPeer | ExitReason::BoardRemoved => unreachable!(),
        };
        Ok(format_terminal_line(status, &head_hex, saved))
    }

    /// Start the `--always-on` background supervisor, binding the shared relay-only
    /// [`ServerNode`] immediately and keeping gossip sessions open for every enrolled board.
    pub async fn start_always_on(self: &Arc<Self>) -> Result<(), String> {
        let node = self.acquire_node().await?;
        let coord = Arc::clone(self);
        let handle = tokio::spawn(async move {
            coord.always_on_supervisor_loop(node).await;
        });
        *self.always_on_supervisor.lock().await = Some(handle);
        Ok(())
    }

    async fn always_on_supervisor_loop(self: Arc<Self>, _node: Arc<ServerNode>) {
        let mut shutdown_rx = self.shutdown_tx.subscribe();
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            let enrolled = self.state.enrolled_boards().await;
            let enrolled_set: HashSet<[u8; 32]> = enrolled.iter().map(|(t, _)| *t).collect();

            // Cancel always-on tasks for boards that were unenrolled.
            {
                let guard = self.always_on_sessions.lock().await;
                for (topic, handle) in guard.iter() {
                    if !enrolled_set.contains(topic) {
                        let _ = handle.cancel_tx.send(CancelKind::BoardRemoved);
                    }
                }
            }

            // Spawn always-on tasks for newly enrolled boards.
            for (topic, board) in enrolled {
                if self.always_on_sessions.lock().await.contains_key(&topic) {
                    continue;
                }
                let board_node = match self.acquire_node().await {
                    Ok(n) => n,
                    Err(e) => {
                        eprintln!(
                            "[server] always-on board {}: failed to acquire node: {e}",
                            topic_fingerprint(&topic)
                        );
                        continue;
                    }
                };
                let mut guard = self.always_on_sessions.lock().await;
                if guard.contains_key(&topic) {
                    drop(guard);
                    self.release_node().await;
                    continue;
                }
                let (attach_tx, attach_rx) = mpsc::unbounded_channel();
                let (settle_tx, _) = broadcast::channel(STATUS_CHANNEL_CAP);
                let (cancel_tx, cancel_rx) = watch::channel(CancelKind::None);
                let callers = Arc::new(AtomicUsize::new(0));
                let (done_tx, done_rx) = watch::channel(false);
                guard.insert(
                    topic,
                    AlwaysOnBoardHandle {
                        callers,
                        attach_tx,
                        settle_tx: settle_tx.clone(),
                        cancel_tx,
                        done: done_rx,
                    },
                );
                drop(guard);

                let coord = Arc::clone(&self);
                let shutdown_c = self.shutdown_tx.subscribe();
                tokio::spawn(async move {
                    coord
                        .run_always_on_board(
                            board_node,
                            topic,
                            board,
                            settle_tx,
                            attach_rx,
                            cancel_rx,
                            shutdown_c,
                        )
                        .await;
                    coord.always_on_sessions.lock().await.remove(&topic);
                    coord.release_node().await;
                    let _ = done_tx.send(true);
                });
            }

            let notified = self.state.registry_notify().notified();
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = notified => {}
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        }
        self.release_node().await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_always_on_board(
        self: &Arc<Self>,
        node: Arc<ServerNode>,
        topic: [u8; 32],
        enrolled: EnrolledBoard,
        settle_tx: broadcast::Sender<String>,
        mut attach_rx: mpsc::UnboundedReceiver<AttachCaller>,
        mut cancel_rx: watch::Receiver<CancelKind>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) {
        let fp_hex = topic_fingerprint(&topic);
        let board = enrolled.board;
        let (mut meta, mut meta_etag) = match self.state.load_or_cached_meta(&board).await {
            Ok(pair) => pair,
            Err(e) => {
                eprintln!("[server] always-on board {fp_hex}: failed to load meta: {e}");
                return;
            }
        };
        let enc_key = self.state.identity().enc_key();
        let (mut bundle, mut bundle_etag) = match load_board_bundle(&self.state, &board, &meta, &enc_key).await {
            Ok(pair) => pair,
            Err(e) => {
                eprintln!("[server] always-on board {fp_hex}: failed to load bundle: {e}");
                return;
            }
        };
        let scratch = match ScratchDir::create(&topic) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[server] always-on board {fp_hex}: {e}");
                return;
            }
        };
        let blob_cache = match BlobCacheDir::create(&topic) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("[server] always-on board {fp_hex}: {e}");
                return;
            }
        };
        let mut hydrated_blobs = match self
            .state
            .board_blob_store()
            .hydrate_board_blobs(&topic, blob_cache.path())
            .await
        {
            Ok(blobs) => blobs,
            Err(e) => {
                eprintln!("[server] always-on board {fp_hex}: hydrate board blobs failed: {e}");
                HashMap::new()
            }
        };

        let mut peer = build_server_peer_with_blobs(
            &board,
            &meta,
            &bundle,
            self.state.identity().device_key(),
            self.state.config().allow_dev_urls,
            &hydrated_blobs,
        );
        if let Err(e) = peer.materialize_bundle_dir(scratch.path()) {
            eprintln!("[server] always-on board {fp_hex}: materialize bundle dir failed: {e}");
            return;
        }
        let mut book = PeerBook::decode(topic, &bundle.peers);
        let mut committed_fp = StateFingerprint::of(&peer);
        let mut last_fp = committed_fp.clone();

        let allowed_relays = &self.state.config().allowed_relays;
        let my_id = node.my_id;
        let my_id_bytes = *my_id.as_bytes();
        let cipher = Arc::new(board.mesh_cipher());
        let (sender, mut receiver) = match node.subscribe_topic(&board).await {
            Ok(pair) => pair,
            Err(e) => {
                eprintln!("[server] always-on board {fp_hex}: subscribe failed: {e}");
                return;
            }
        };
        let out = Out::new();
        let net_counters = Arc::new(Counters::default());
        let _drain = spawn_drain_with_counters(
            sender.clone(),
            cipher.clone(),
            out.clone(),
            Some(net_counters.clone()),
        );
        let mut telemetry_counters = SyncTelemetryCounters::default();
        // Seed remembered peers + sanitized enrolled host address.
        seed_sanitized_book(&node.lookup, &book, my_id_bytes, allowed_relays);
        let mut dial_targets: Vec<EndpointId> = Vec::new();
        if let Ok(host_addr) = postcard::from_bytes::<EndpointAddr>(&enrolled.host_addr) {
            if let Ok(clean) = node.dial_sanitized(&sender, &host_addr, allowed_relays).await {
                if clean.id != my_id {
                    dial_targets.push(clean.id);
                }
            }
        }
        let mut book_peers = Vec::new();
        for id in book.ids() {
            if let Ok(pid) = EndpointId::from_bytes(id) {
                if pid != my_id && !dial_targets.contains(&pid) {
                    book_peers.push(pid);
                }
            }
        }
        if !book_peers.is_empty() {
            let _ = sender.join_peers(book_peers).await;
        }

        let mut authorized_caller_devices: HashMap<[u8; 32], DeviceId> = HashMap::new();
        let mut unapproved_restricted_candidates: HashSet<[u8; 32]> = HashSet::new();
        let mut auth_complete_sent_to: HashSet<[u8; 32]> = HashSet::new();
        let mut replayed_inbox_to: HashSet<[u8; 32]> = HashSet::new();
        // See the identical flag in `drive_wake_topic`: only set from synced
        // *content*, never from a bare `NeighborUp`, so `should_mark_auth_caught_up`
        // can't flip on the first unrelated gossip frame after the Admin connects.
        let mut admin_auth_confirmed = false;
        let mut wake_deposits: HashMap<[u8; 32], usize> = HashMap::new();
        let mut total_deposits: usize = 0;
        let board_blob_ctx = Arc::new(BoardBlobContext::new(build_server_board_auth_snapshot(
            board,
            &peer,
            &hydrated_blobs,
        )));
        let _blob_reg =
            BoardBlobRegistration::register(&node.blob_router, topic, Arc::clone(&board_blob_ctx));
        let (blob_done_tx, mut blob_done_rx) = mpsc::unbounded_channel::<ServerBlobFetchResult>();
        let mut in_flight_blobs: HashSet<BlobHash> = HashSet::new();
        let mut attached_wake_waiting = false;
        let mut saw_member_caller = false;
        let mut saw_link_caller = false;
        let mut latest_wake_ms: u64 = 0;

        let mut assembler = MeshAssembler::new();
        let ae_t0 = Instant::now();
        let ae_now = move || ae_t0.elapsed().as_millis() as u64;
        let mut ae = AntiEntropy::new(ae_now(), rand::random::<u64>());
        let (mut seen_evictions, mut seen_shed) = (0u64, 0u64);
        let mut auth_complete_answers = AuthCompleteAnswers::default();
        let mut rejoin = Rejoin::new();
        rejoin.on_neighbors(0, current_time_ms());
        let peer_max_age = peer_max_age_s();

        let grace = Duration::from_secs(self.state.config().wake_grace_secs);
        let max_dirty = Duration::from_secs(self.state.config().wake_cap_secs);
        let mut ae_tick = interval(Duration::from_millis(AE_TICK_MS));
        ae_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut flush_tick = interval(Duration::from_millis(SETTLE_POLL_MS));
        flush_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut rejoin_tick = interval(Duration::from_secs(1));
        rejoin_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let mut ever_connected = false;
        let mut last_quiet_reset = Instant::now();
        let mut last_request_msg_at: Option<Instant> = None;
        let mut dirty_since: Option<Instant> = None;
        let mut removed = false;

        loop {
            if *cancel_rx.borrow() == CancelKind::BoardRemoved {
                removed = true;
                break;
            }
            if *cancel_rx.borrow() == CancelKind::Shutdown || *shutdown_rx.borrow() {
                break;
            }

            tokio::select! {
                _ = cancel_rx.changed() => {
                    match *cancel_rx.borrow() {
                        CancelKind::BoardRemoved => {
                            removed = true;
                            break;
                        }
                        CancelKind::Shutdown => break,
                        CancelKind::None => {}
                    }
                }
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                Some(attached) = attach_rx.recv() => {
                    attached_wake_waiting = true;
                    saw_member_caller |= attached.caller_is_member;
                    saw_link_caller |= !attached.caller_is_member;
                    latest_wake_ms = latest_wake_ms.max(attached.now_ms);
                    if let Ok(clean) = node
                        .dial_sanitized(&sender, &attached.peer_addr, allowed_relays)
                        .await
                    {
                        let ep_bytes = *clean.id.as_bytes();
                        if clean.id != my_id && !dial_targets.contains(&clean.id) {
                            dial_targets.push(clean.id);
                        }
                        if let Some(dev_id) = attached.caller_device_id {
                            authorized_caller_devices.insert(ep_bytes, dev_id);
                        } else if peer.mode().seals_content() {
                            unapproved_restricted_candidates.insert(ep_bytes);
                        }
                    }
                }
                _ = rejoin_tick.tick() => {
                    let now = current_time_ms();
                    if rejoin.due(now) {
                        if let Some(age) = peer_max_age {
                            book.prune(unix_now_secs(), age);
                        }
                        seed_sanitized_book(&node.lookup, &book, my_id_bytes, allowed_relays);
                        let mut targets: Vec<EndpointId> = dial_targets.clone();
                        for b in rejoin_targets(None, &book, my_id_bytes) {
                            if let Ok(pid) = EndpointId::from_bytes(&b) {
                                if pid != my_id && !targets.contains(&pid) {
                                    targets.push(pid);
                                }
                            }
                        }
                        if !targets.is_empty() {
                            let _ = sender.join_peers(targets).await;
                        }
                    }
                }
                _ = ae_tick.tick() => {
                    let now = ae_now();
                    let ev = assembler.evictions();
                    let mut anomaly = false;
                    if ev != seen_evictions {
                        seen_evictions = ev;
                        telemetry_counters.assembler_evicted_total = ev;
                        ae.on_loss(now);
                        anomaly = true;
                    }
                    let shed = out.shed();
                    if shed != seen_shed {
                        seen_shed = shed;
                        ae.on_loss(now);
                        anomaly = true;
                    }
                    let neighbors: Vec<[u8; 32]> =
                        receiver.neighbors().map(|n| *n.as_bytes()).collect();
                    if let Some(scope) = ae.poll(now, peer.generation(), &neighbors) {
                        if let Some(mm) = peer.sign_mesh(peer.hello()) {
                            out.push(scope, None, &mm);
                            telemetry_counters.hello_sent_total += 1;
                        }
                    }
                    sync_pending_server_blobs(
                        &mut peer,
                        &board,
                        &topic,
                        &node.endpoint,
                        &receiver,
                        &dial_targets,
                        scratch.path(),
                        blob_cache.path(),
                        &hydrated_blobs,
                        &board_blob_ctx,
                        &mut in_flight_blobs,
                        &blob_done_tx,
                        self.state.board_blob_store(),
                    );
                    self.publish_telemetry(
                        if anomaly { TelemetryKind::Anomaly } else { TelemetryKind::Periodic },
                        &topic,
                        &my_id_bytes,
                        &neighbors,
                        &ae,
                        &peer,
                        &out,
                        &telemetry_counters,
                        &net_counters,
                    );
                }
                Some(done) = blob_done_rx.recv() => {
                    in_flight_blobs.remove(&done.manifest.file_hash);
                    match done.result {
                        Ok(()) => {
                            hydrated_blobs.insert(
                                done.manifest.file_hash,
                                (done.blob_path, done.manifest.clone()),
                            );
                            if peer.complete_blob_materialization(
                                scratch.path(),
                                &done.rel,
                                done.version,
                                done.manifest,
                            ) {
                                board_blob_ctx.update(build_server_board_auth_snapshot(
                                    board,
                                    &peer,
                                    &hydrated_blobs,
                                ));
                                let fp = StateFingerprint::of(&peer);
                                if fp != last_fp {
                                    last_fp = fp;
                                    last_quiet_reset = Instant::now();
                                }
                            }
                        }
                        Err(e) => {
                            eprintln!(
                                "[server] always-on board {fp_hex}: blob fetch/persist failed for {}: {e}",
                                done.rel
                            );
                        }
                    }
                }
                _ = flush_tick.tick(), if ever_connected => {
                    let current_fp = StateFingerprint::of(&peer);
                    let dirty = current_fp != committed_fp
                        || (bundle_etag.is_none() && peer.is_auth_caught_up());
                    if dirty {
                        dirty_since.get_or_insert_with(Instant::now);
                    } else {
                        dirty_since = None;
                    }
                    if !dirty && !attached_wake_waiting {
                        continue;
                    }
                    let blobs_settled =
                        in_flight_blobs.is_empty() && peer.pending_blobs().is_empty();
                    let quiet = last_quiet_reset.elapsed() >= grace
                        && last_request_msg_at.is_none_or(|t| t.elapsed() >= grace);
                    if !quiet || !blobs_settled || !out.drained() {
                        continue;
                    }
                    let neighbors: Vec<[u8; 32]> =
                        receiver.neighbors().map(|n| *n.as_bytes()).collect();
                    let neighbors_ok = if neighbors.is_empty() {
                        true
                    } else {
                        neighbors.iter().all(|n| {
                            ae.is_confirmed(n)
                                || (peer.mode().seals_content()
                                    && auth_complete_sent_to.contains(n)
                                    && unapproved_restricted_candidates.contains(n)
                                    && last_request_msg_at.is_none_or(|t| t.elapsed() >= grace))
                        })
                    };
                    let force_flush = dirty_since.is_some_and(|t| t.elapsed() >= max_dirty);
                    if !neighbors_ok && !force_flush {
                        continue;
                    }
                    if dirty {
                        let now_s = unix_now_secs();
                        for n in receiver.neighbors() {
                            let _ = book.touch(*n.as_bytes(), now_s);
                            let _ = note_addr(&node.endpoint, &mut book, n).await;
                        }
                        let flush_ms = current_time_ms().max(latest_wake_ms);
                        let mut next_meta = meta.clone();
                        if saw_member_caller {
                            next_meta.last_member_wake_ms = next_meta.last_member_wake_ms.max(flush_ms);
                        }
                        if saw_link_caller {
                            next_meta.last_link_wake_ms = next_meta.last_link_wake_ms.max(flush_ms);
                        }
                        snapshot_peer_into_bundle(
                            &board,
                            &peer,
                            &book,
                            &mut next_meta,
                            &mut bundle,
                        );
                        match self
                            .commit_board_snapshot(
                                &board,
                                next_meta,
                                meta_etag.clone(),
                                &bundle,
                                bundle_etag.clone(),
                                flush_ms,
                            )
                            .await
                        {
                            Ok((res, head_hex)) => {
                                meta = res.meta;
                                meta_etag = res.meta_etag;
                                if let Some(b) = res.bundle {
                                    bundle = b;
                                }
                                bundle_etag = res.bundle_etag;
                                committed_fp = current_fp;
                                dirty_since = None;
                                wake_deposits.clear();
                                total_deposits = 0;
                                attached_wake_waiting = false;
                                saw_member_caller = false;
                                saw_link_caller = false;
                                let _ = settle_tx.send(format_terminal_line("settled", &head_hex, true));
                            }
                            Err(e) => {
                                eprintln!("[server] always-on board {fp_hex}: flush commit failed: {e}");
                            }
                        }
                    } else if attached_wake_waiting {
                        attached_wake_waiting = false;
                        let _ = settle_tx.send(format_terminal_line(
                            "settled",
                            &head_id_hex(&board),
                            false,
                        ));
                    }
                }
                ev = receiver.next() => {
                    let Some(Ok(ev)) = ev else { break };
                    match ev {
                        Event::NeighborUp(id) => {
                            let id_bytes = *id.as_bytes();
                            ever_connected = true;
                            last_quiet_reset = Instant::now();
                            for (scope, key, m) in neighbor_up_catchup(&peer, my_id_bytes, true) {
                                if is_catchup_hello(&m) {
                                    telemetry_counters.hello_sent_total += 1;
                                }
                                out.push(scope, key, &m);
                            }
                            if peer.is_auth_caught_up() && !peer.auth_recovery_blocked() {
                                auth_complete_sent_to.insert(id_bytes);
                            }
                            ae.on_neighbor_up(ae_now(), id_bytes);
                            let list: Vec<[u8; 32]> =
                                receiver.neighbors().map(|n| *n.as_bytes()).collect();
                            out.swarm(&MeshMsg::Presence {
                                id: my_id_bytes,
                                neighbors: list.clone(),
                            });
                            let _ = book.note_at(id_bytes, my_id_bytes, unix_now_secs());
                            let _ = note_addr(&node.endpoint, &mut book, id).await;
                            rejoin.on_neighbors(list.len(), current_time_ms());
                            if authorized_caller_devices
                                .get(&id_bytes)
                                .is_some_and(|d| peer.trust_log().role(d) == Some(Role::Admin))
                            {
                                replay_inbox_to_admin(
                                    &peer,
                                    &topic,
                                    id_bytes,
                                    &mut replayed_inbox_to,
                                    &out,
                                );
                            }
                        }
                        Event::NeighborDown(id) => {
                            let id_bytes = *id.as_bytes();
                            let _ = book.touch(id_bytes, unix_now_secs());
                            let _ = note_addr(&node.endpoint, &mut book, id).await;
                            let list: Vec<[u8; 32]> =
                                receiver.neighbors().map(|n| *n.as_bytes()).collect();
                            out.swarm(&MeshMsg::Version {
                                id: my_id_bytes,
                                proto: PROTOCOL_VERSION,
                            });
                            out.swarm(&MeshMsg::Presence {
                                id: my_id_bytes,
                                neighbors: list.clone(),
                            });
                            rejoin.on_neighbors(list.len(), current_time_ms());
                        }
                        Event::Lagged => {
                            ae.on_loss(ae_now());
                            telemetry_counters.lagged_total += 1;
                            let neighbors: Vec<[u8; 32]> =
                                receiver.neighbors().map(|n| *n.as_bytes()).collect();
                            self.publish_telemetry(
                                TelemetryKind::Anomaly,
                                &topic,
                                &my_id_bytes,
                                &neighbors,
                                &ae,
                                &peer,
                                &out,
                                &telemetry_counters,
                                &net_counters,
                            );
                        }
                        Event::Received(m) => {
                            net_counters.recv.fetch_add(m.content.len() as u64, Ordering::Relaxed);
                            let from = *m.delivered_from.as_bytes();
                            let is_direct = m.scope.is_direct();
                            let Some(plain) = cipher.open(&m.content) else { continue };
                            let Some(gm) = assembler.feed(&plain) else { continue };
                            match gm {
                                MeshMsg::Presence { id, .. } => {
                                    if id != my_id_bytes {
                                        let _ = book.note_at(id, my_id_bytes, unix_now_secs());
                                    }
                                }
                                MeshMsg::Version { .. } | MeshMsg::ClaimDelegation(_) => {}
                                MeshMsg::AuthComplete { id: _, founder } => {
                                    // See the identical arm in `drive_wake_topic`: only trust
                                    // this unsigned signal when `from` is a caller we
                                    // cryptographically verified as Admin via our own fresh
                                    // trust log.
                                    if !peer.is_auth_caught_up()
                                        && authorized_caller_devices.get(&from).is_some_and(|d| {
                                            peer.trust_log().role(d) == Some(Role::Admin)
                                        })
                                        && (peer.founder().is_none() || founder == peer.founder())
                                    {
                                        admin_auth_confirmed = true;
                                        peer.set_auth_caught_up(true);
                                        on_auth_caught_up(
                                            &peer,
                                            my_id_bytes,
                                            &receiver,
                                            &mut auth_complete_sent_to,
                                            &out,
                                        );
                                    }
                                }
                                MeshMsg::AuthCompleteRequest => {
                                    if is_direct
                                        && auth_complete_answers.due(from, current_time_ms())
                                    {
                                        let msgs = auth_complete_answer(&peer, my_id_bytes, true);
                                        if !msgs.is_empty() && peer.is_auth_caught_up() {
                                            auth_complete_sent_to.insert(from);
                                        }
                                        for (scope, key, msg) in msgs {
                                            if is_catchup_hello(&msg) {
                                                telemetry_counters.hello_sent_total += 1;
                                            }
                                            out.push(scope, key, &msg);
                                        }
                                    }
                                }
                                MeshMsg::Request(req) => {
                                    let requester = req.verify().then_some(req.device_id);
                                    if let Some(req_dev) = requester {
                                        if !peer.trust_log().is_authorized(&req_dev)
                                            && Some(req_dev) != peer.device_id()
                                        {
                                            unapproved_restricted_candidates.insert(from);
                                            last_request_msg_at = Some(Instant::now());
                                            last_quiet_reset = Instant::now();
                                        }
                                    }
                                    peer.ingest_request_limited(
                                        req,
                                        from,
                                        scratch.path(),
                                        &mut wake_deposits,
                                        &mut total_deposits,
                                    );
                                    for m in peer.maintenance() {
                                        out.push(Scope::Swarm, None, &m);
                                    }
                                    if let Some(req_dev) = requester {
                                        for m in peer.auth_resend(req_dev) {
                                            out.push(Scope::Swarm, None, &m);
                                        }
                                    }
                                    peer.save_auth(scratch.path());
                                }
                                other => {
                                    if !peer.is_auth_caught_up() {
                                        if let MeshMsg::SignedSync(ref sw) = other {
                                            if sw.verified(peer.trust_log()).is_some()
                                                && peer.trust_log().role(&sw.author)
                                                    == Some(Role::Admin)
                                                && board_mode(peer.trust_log(), true)
                                                    == AccessMode::LinkEditor
                                            {
                                                admin_auth_confirmed = true;
                                                peer.set_auth_caught_up(true);
                                                on_auth_caught_up(
                                                    &peer,
                                                    my_id_bytes,
                                                    &receiver,
                                                    &mut auth_complete_sent_to,
                                                    &out,
                                                );
                                            }
                                        }
                                    }
                                    let ob = peer.authorize_and_apply(other, scratch.path());
                                    let ob_hello = ob.hello;
                                    let ob_author = ob.author;
                                    if let (Some(c), true) = (ob_hello, is_direct) {
                                        ae.on_hello(ae_now(), from, c);
                                    }
                                    for (key, r) in ob.keyed_swarm() {
                                        out.push(Scope::Swarm, key, &r);
                                    }
                                    let author_is_admin = ob_author.is_some_and(|d| {
                                        peer.trust_log().role(&d) == Some(Role::Admin)
                                    });
                                    let caller_is_admin = authorized_caller_devices
                                        .get(&from)
                                        .is_some_and(|d| {
                                            peer.trust_log().role(d) == Some(Role::Admin)
                                        });
                                    if author_is_admin || caller_is_admin {
                                        admin_auth_confirmed = true;
                                        replay_inbox_to_admin(
                                            &peer,
                                            &topic,
                                            from,
                                            &mut replayed_inbox_to,
                                            &out,
                                        );
                                    }
                                    if !peer.is_auth_caught_up()
                                        && should_mark_auth_caught_up(
                                            &peer,
                                            meta.claimed,
                                            meta.seed_device_id,
                                            admin_auth_confirmed,
                                            ob_author,
                                            ob_hello.is_some(),
                                            from,
                                            &authorized_caller_devices,
                                        )
                                    {
                                        peer.set_auth_caught_up(true);
                                        on_auth_caught_up(
                                            &peer,
                                            my_id_bytes,
                                            &receiver,
                                            &mut auth_complete_sent_to,
                                            &out,
                                        );
                                    }
                                }
                            }
                            let fp = StateFingerprint::of(&peer);
                            if fp != last_fp {
                                last_fp = fp;
                                last_quiet_reset = Instant::now();
                                board_blob_ctx.update(build_server_board_auth_snapshot(
                                    board,
                                    &peer,
                                    &hydrated_blobs,
                                ));
                            }
                            sync_pending_server_blobs(
                                &mut peer,
                                &board,
                                &topic,
                                &node.endpoint,
                                &receiver,
                                &dial_targets,
                                scratch.path(),
                                blob_cache.path(),
                                &hydrated_blobs,
                                &board_blob_ctx,
                                &mut in_flight_blobs,
                                &blob_done_tx,
                                self.state.board_blob_store(),
                            );
                        }
                        _ => {}
                    }
                }
            }
        }

        if removed {
            drop(receiver);
            drop(sender);
            let _ = settle_tx.send(format_terminal_line("timeout", &head_id_hex(&board), false));
            return;
        }

        let _ = out.flush(SHUTDOWN_FLUSH).await;
        let now_s = unix_now_secs();
        for n in receiver.neighbors() {
            let _ = book.touch(*n.as_bytes(), now_s);
            let _ = note_addr(&node.endpoint, &mut book, n).await;
        }
        drop(receiver);
        drop(sender);

        let final_fp = StateFingerprint::of(&peer);
        let dirty = final_fp != committed_fp
            || (bundle_etag.is_none() && ever_connected && peer.is_auth_caught_up());
        if dirty {
            let exit_ms = current_time_ms().max(latest_wake_ms);
            let mut next_meta = meta;
            if saw_member_caller {
                next_meta.last_member_wake_ms = next_meta.last_member_wake_ms.max(exit_ms);
            }
            if saw_link_caller {
                next_meta.last_link_wake_ms = next_meta.last_link_wake_ms.max(exit_ms);
            }
            snapshot_peer_into_bundle(&board, &peer, &book, &mut next_meta, &mut bundle);
            match self
                .commit_board_snapshot(
                    &board,
                    next_meta,
                    meta_etag,
                    &bundle,
                    bundle_etag,
                    exit_ms,
                )
                .await
            {
                Ok((_, head_hex)) => {
                    let _ = settle_tx.send(format_terminal_line("timeout", &head_hex, true));
                }
                Err(e) => {
                    eprintln!("[server] always-on board {fp_hex}: shutdown flush failed: {e}");
                    let _ = settle_tx.send(format_terminal_line(
                        "timeout",
                        &head_id_hex(&board),
                        false,
                    ));
                }
            }
        } else {
            let _ = settle_tx.send(format_terminal_line("timeout", &head_id_hex(&board), false));
        }
    }

    async fn commit_board_snapshot(
        &self,
        board: &BoardSecret,
        next_meta: BoardMetaV1,
        meta_etag: String,
        bundle: &BoardBundleV1,
        bundle_etag: Option<String>,
        commit_ms: u64,
    ) -> Result<(crate::server::bundle::CommitResult, String), String> {
        let topic = board.topic();
        let head_hex_default = head_id_hex(board);
        let res = self
            .state
            .store()
            .commit_state(
                board,
                &self.state.identity().device_key(),
                next_meta,
                Some(meta_etag),
                Some((bundle.clone(), bundle_etag)),
                true,
                commit_ms,
            )
            .await
            .map_err(|e| format!("commit_state failed: {e}"))?;
        self.state
            .update_cached_meta(topic, res.meta.clone(), res.meta_etag.clone())
            .await;
        let head_hex = res.head_id_hex.clone().unwrap_or(head_hex_default);
        Ok((res, head_hex))
    }
}

fn snapshot_peer_into_bundle(
    board: &BoardSecret,
    peer: &TreePeer,
    book: &PeerBook,
    next_meta: &mut BoardMetaV1,
    bundle: &mut BoardBundleV1,
) {
    let topic = board.topic();
    next_meta.claimed |= peer.founder().is_some();
    next_meta.auth_caught_up |= peer.is_auth_caught_up();
    next_meta.trust = peer.trust_entries().to_vec();

    let snap = peer.export_bundle_state();
    bundle.format = FORMAT_V1;
    bundle.topic = topic;
    bundle.board = *board;
    bundle.claimed = next_meta.claimed;
    bundle.auth_caught_up = next_meta.auth_caught_up;
    bundle.inbox_overflow = snap.inbox_overflow;
    bundle.durable_paths = snap.durable_paths;
    bundle.files = snap.files;
    bundle.trust = snap.trust;
    bundle.epochs = snap.epochs;
    bundle.pending_requests = snap.pending_requests;
    bundle.peers = book.encode();
}

#[async_trait]
impl WakeSessionManager for WakeCoordinator {
    async fn is_active(&self, topic: &[u8; 32]) -> bool {
        self.sessions.lock().await.contains_key(topic)
            || self.always_on_sessions.lock().await.contains_key(topic)
    }

    async fn attach_or_start(&self, _wake: AdmittedWake) -> Result<Body, WakeDispatchError> {
        Err(WakeDispatchError::Internal(
            "WakeCoordinator must be registered via Arc<WakeCoordinator>".to_string(),
        ))
    }

    async fn cancel_board(&self, topic: &[u8; 32]) {
        let mut waiters = Vec::new();
        if let Some(done) = {
            let guard = self.sessions.lock().await;
            guard.get(topic).map(|s| {
                let _ = s.cancel_tx.send(CancelKind::BoardRemoved);
                s.done.clone()
            })
        } {
            waiters.push(done);
        }
        if let Some(done) = {
            let guard = self.always_on_sessions.lock().await;
            guard.get(topic).map(|s| {
                let _ = s.cancel_tx.send(CancelKind::BoardRemoved);
                s.done.clone()
            })
        } {
            waiters.push(done);
        }
        for mut done in waiters {
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                done.wait_for(|&finished| finished),
            )
            .await;
        }
    }
}

/// Wrapper implementing [`WakeSessionManager`] around `Arc<WakeCoordinator>` so
/// spawned wake tasks can hold an `Arc<WakeCoordinator>` back-reference.
pub struct SharedWakeCoordinator(pub Arc<WakeCoordinator>);

impl SharedWakeCoordinator {
    pub fn new(state: Arc<ServerState>) -> Self {
        Self(WakeCoordinator::new(state))
    }

    pub fn inner(&self) -> &Arc<WakeCoordinator> {
        &self.0
    }
}

#[async_trait]
impl WakeSessionManager for SharedWakeCoordinator {
    async fn is_active(&self, topic: &[u8; 32]) -> bool {
        self.0.is_active(topic).await
    }

    async fn attach_or_start(&self, wake: AdmittedWake) -> Result<Body, WakeDispatchError> {
        self.0.attach_or_start_arc(wake).await
    }

    async fn cancel_board(&self, topic: &[u8; 32]) {
        self.0.cancel_board(topic).await
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct StateFingerprint {
    syncer_gen: u64,
    trust_len: usize,
    epoch_len: usize,
    epoch_held: Option<u64>,
    pending_digest: [u8; 32],
    inbox_overflow: bool,
    auth_caught_up: bool,
    claimed: bool,
}

impl StateFingerprint {
    fn of(peer: &TreePeer) -> Self {
        let mut reqs: Vec<([u8; 32], &str, &[u8])> = peer
            .pending_requests()
            .iter()
            .map(|p| (p.request.device_id, p.request.name.as_str(), p.request.sig.as_slice()))
            .collect();
        reqs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
        let mut hasher = blake3::Hasher::new();
        for (dev, name, sig) in reqs {
            hasher.update(&dev);
            hasher.update(&(name.len() as u32).to_le_bytes());
            hasher.update(name.as_bytes());
            hasher.update(&(sig.len() as u32).to_le_bytes());
            hasher.update(sig);
        }
        Self {
            syncer_gen: peer.syncer_generation(),
            trust_len: peer.trust_entries().len(),
            epoch_len: peer.epoch_announces().len(),
            epoch_held: peer.epoch_held(),
            pending_digest: *hasher.finalize().as_bytes(),
            inbox_overflow: peer.inbox_overflow(),
            auth_caught_up: peer.is_auth_caught_up(),
            claimed: peer.founder().is_some(),
        }
    }
}

pub(crate) async fn load_board_bundle(
    state: &ServerState,
    board: &BoardSecret,
    meta: &BoardMetaV1,
    enc_key: &riftpipe_core::security::keywrap::ClientEncKey,
) -> Result<(BoardBundleV1, Option<String>), BundleError> {
    match state.store().load_bundle(board, meta, enc_key).await {
        Ok((bundle, etag)) => Ok((bundle, Some(etag))),
        Err(BundleError::Storage(StorageError::NotFound)) => {
            if meta.min_bundle_gen > 0 {
                return Err(BundleError::Rollback(format!(
                    "bundle missing while meta.min_bundle_gen = {}",
                    meta.min_bundle_gen
                )));
            }
            Ok((
                BoardBundleV1 {
                    format: FORMAT_V1,
                    topic: board.topic(),
                    bundle_gen: 0,
                    board: *board,
                    claimed: meta.claimed,
                    auth_caught_up: meta.auth_caught_up,
                    inbox_overflow: false,
                    durable_paths: Vec::new(),
                    files: Vec::new(),
                    trust: meta.trust.clone(),
                    epochs: Vec::new(),
                    pending_requests: Vec::new(),
                    peers: Vec::new(),
                },
                None,
            ))
        }
        Err(e) => Err(e),
    }
}

pub(crate) fn build_server_peer_with_blobs(
    board: &BoardSecret,
    meta: &BoardMetaV1,
    bundle: &BoardBundleV1,
    device_key: riftpipe_core::security::identity::DeviceKey,
    allow_dev_urls: bool,
    hydrated_blobs: &HashMap<BlobHash, (PathBuf, BlobManifest)>,
) -> TreePeer {
    let claimed = bundle.claimed || meta.claimed;
    let auth_caught_up = bundle.auth_caught_up || meta.auth_caught_up;
    let mut peer = TreePeer::new();
    peer.set_board(BoardBinding::from_secret(board));
    peer.set_allow_dev_urls(allow_dev_urls);
    peer.set_identity(device_key, claimed);
    peer.restore_bundle_state_with_blobs(bundle, hydrated_blobs);
    peer.set_claimed_hint(claimed);
    peer.set_auth_caught_up(auth_caught_up);
    peer
}

struct BlobCacheDir(PathBuf);

impl BlobCacheDir {
    fn create(topic: &[u8; 32]) -> Result<Self, String> {
        let n = SCRATCH_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "riftpipe-server-blobs-{}-{}-{n}",
            std::process::id(),
            topic_fingerprint(topic)
        ));
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("failed to create blob cache dir {}: {e}", dir.display()))?;
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for BlobCacheDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct BoardBlobRegistration {
    router: BlobRouter,
    topic: [u8; 32],
}

impl BoardBlobRegistration {
    fn register(router: &BlobRouter, topic: [u8; 32], ctx: Arc<BoardBlobContext>) -> Self {
        router.register_board(topic, ctx);
        Self {
            router: router.clone(),
            topic,
        }
    }
}

impl Drop for BoardBlobRegistration {
    fn drop(&mut self) {
        self.router.unregister_board(&self.topic);
    }
}

struct ServerBlobFetchResult {
    rel: String,
    version: u64,
    manifest: BlobManifest,
    blob_path: PathBuf,
    result: Result<(), String>,
}

fn build_server_board_auth_snapshot(
    board: BoardSecret,
    peer: &TreePeer,
    hydrated_blobs: &HashMap<BlobHash, (PathBuf, BlobManifest)>,
) -> BoardAuthSnapshot {
    let latest_slot = peer.epochs().and_then(|e| e.latest_known());
    let is_restricted = peer.mode() == AccessMode::Restricted || latest_slot.is_some();
    let readable_devices = peer
        .trust_log()
        .devices()
        .into_iter()
        .filter(|(_, role)| role.can_read())
        .map(|(id, _)| id)
        .collect();
    let active_epoch_gen = latest_slot.map(|(seq, _)| seq);
    let active_epoch_key = latest_slot
        .and_then(|(_, eid)| peer.epochs().and_then(|e| e.epoch_key(eid).copied()));
    let mut active_blobs = HashMap::new();
    for (_ver, manifest) in peer.active_blob_manifests().values() {
        if let Some((path, _)) = hydrated_blobs.get(&manifest.file_hash) {
            active_blobs.insert(manifest.file_hash, (path.clone(), manifest.clone()));
        }
    }
    for (hash, entry) in hydrated_blobs {
        active_blobs.entry(*hash).or_insert_with(|| entry.clone());
    }
    BoardAuthSnapshot {
        board_secret: board,
        board_binding: BoardBinding::from_secret(&board),
        cipher: board.mesh_cipher(),
        is_restricted,
        readable_devices,
        active_epoch_gen,
        active_epoch_key,
        active_blobs,
    }
}

fn build_server_blob_fetch_auth(board: BoardSecret, peer: &TreePeer) -> Option<BlobFetchAuth> {
    let latest_slot = peer.epochs().and_then(|e| e.latest_known());
    let is_restricted = peer.mode() == AccessMode::Restricted || latest_slot.is_some();
    if is_restricted {
        let device_key = peer.device_key().map(|k| DeviceKey::from_seed(&k.seed()))?;
        let (active_epoch_gen, active_epoch_id) = latest_slot?;
        let active_epoch_key = peer
            .epochs()
            .and_then(|e| e.epoch_key(active_epoch_id).copied())?;
        Some(BlobFetchAuth {
            board_secret: board,
            board_binding: BoardBinding::from_secret(&board),
            cipher: board.mesh_cipher(),
            is_restricted: true,
            device_key: Some(device_key),
            active_epoch_gen: Some(active_epoch_gen),
            active_epoch_key: Some(active_epoch_key),
        })
    } else {
        let device_key = peer.device_key().map(|k| DeviceKey::from_seed(&k.seed()));
        Some(BlobFetchAuth {
            board_secret: board,
            board_binding: BoardBinding::from_secret(&board),
            cipher: board.mesh_cipher(),
            is_restricted: false,
            device_key,
            active_epoch_gen: None,
            active_epoch_key: None,
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn sync_pending_server_blobs(
    peer: &mut TreePeer,
    board: &BoardSecret,
    topic: &[u8; 32],
    endpoint: &Endpoint,
    receiver: &GossipReceiver,
    dial_targets: &[EndpointId],
    scratch_dir: &Path,
    blob_cache_dir: &Path,
    hydrated_blobs: &HashMap<BlobHash, (PathBuf, BlobManifest)>,
    board_blob_ctx: &Arc<BoardBlobContext>,
    in_flight_blobs: &mut HashSet<BlobHash>,
    blob_done_tx: &mpsc::UnboundedSender<ServerBlobFetchResult>,
    board_blob_store: &Arc<ServerBoardBlobStore>,
) {
    let pending: Vec<(String, u64, BlobManifest)> = peer
        .pending_blobs()
        .iter()
        .map(|(rel, (ver, m))| (rel.clone(), *ver, m.clone()))
        .collect();
    if pending.is_empty() {
        return;
    }

    let mut candidates: Vec<EndpointId> = receiver.neighbors().collect();
    for target in dial_targets {
        if !candidates.contains(target) {
            candidates.push(*target);
        }
    }

    let mut auth_opt: Option<BlobFetchAuth> = None;
    for (rel, version, manifest) in pending {
        if hydrated_blobs.contains_key(&manifest.file_hash) {
            if peer.complete_blob_materialization(scratch_dir, &rel, version, manifest) {
                board_blob_ctx.update(build_server_board_auth_snapshot(
                    *board,
                    peer,
                    hydrated_blobs,
                ));
            }
            continue;
        }
        if in_flight_blobs.contains(&manifest.file_hash) || candidates.is_empty() {
            continue;
        }
        if auth_opt.is_none() {
            auth_opt = build_server_blob_fetch_auth(*board, peer);
        }
        let Some(ref auth) = auth_opt else {
            break;
        };

        in_flight_blobs.insert(manifest.file_hash);
        let endpoint = endpoint.clone();
        let candidates = candidates.clone();
        let auth = auth.clone_auth();
        let staging_dir = blob_cache_dir.to_path_buf();
        let blob_path = blob_cache_dir.join(format!("{}.blob", blob_hash_hex(&manifest.file_hash)));
        let local_blobs: Vec<(PathBuf, BlobManifest)> = hydrated_blobs
            .values()
            .map(|(p, m)| (p.clone(), m.clone()))
            .collect();
        let store = Arc::clone(board_blob_store);
        let tx = blob_done_tx.clone();
        let topic_copy = *topic;
        tokio::spawn(async move {
            let fetch_res = crate::sync::blob_transport::fetch_blob_staged(
                &endpoint,
                &candidates,
                &auth,
                &staging_dir,
                Some(&blob_path),
                &manifest,
                &local_blobs,
                None,
            )
            .await;
            let result = match fetch_res {
                Ok((staging, _summary)) => match staging.commit_to(&blob_path) {
                    Ok(()) => store
                        .put_blob_from_file(&topic_copy, &manifest, &blob_path)
                        .await,
                    Err(e) => Err(format!("blob commit_to failed: {e}")),
                },
                Err(e) => Err(e.to_string()),
            };
            let _ = tx.send(ServerBlobFetchResult {
                rel,
                version,
                manifest,
                blob_path,
                result,
            });
        });
    }
}

fn seed_sanitized_book(
    lookup: &MeshAddressLookup,
    book: &PeerBook,
    me: [u8; 32],
    allowed_relays: &[Url],
) {
    for id in book.ids().iter().filter(|id| **id != me) {
        if let Some(addr) = book
            .addr(*id)
            .and_then(|a| crate::net::rendezvous::decode_addrs(id, a))
        {
            let clean = sanitize_peer_addr(&addr, allowed_relays);
            if !clean.addrs.is_empty() {
                lookup.add_endpoint_addr(clean);
            }
        }
    }
}

fn replay_inbox_to_admin(
    peer: &TreePeer,
    topic: &[u8; 32],
    admin_ep: [u8; 32],
    replayed_to: &mut HashSet<[u8; 32]>,
    out: &Out,
) {
    if !replayed_to.insert(admin_ep) {
        return;
    }
    for pending in peer.pending_requests() {
        out.push(Scope::Swarm, None, &MeshMsg::Request(pending.request.clone()));
    }
    if peer.inbox_overflow() {
        if let Some(msg) = peer.make_inbox_overflow(topic) {
            out.push(Scope::Swarm, None, &msg);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn should_mark_auth_caught_up(
    peer: &TreePeer,
    meta_claimed: bool,
    seed_device_id: Option<DeviceId>,
    // Content-confirmed evidence of the Admin (a verified author, `AuthComplete`
    // from a recognized Admin, or a pre-seed LinkEditor proof) — never set from a
    // bare `NeighborUp`, so this can't flip on the first unrelated gossip frame
    // after the Admin's connection comes up but before anything has synced.
    admin_auth_confirmed: bool,
    verified_author: Option<DeviceId>,
    saw_hello: bool,
    from_ep: [u8; 32],
    authorized_caller_devices: &HashMap<[u8; 32], DeviceId>,
) -> bool {
    if meta_claimed || peer.founder().is_some() {
        if peer.founder().is_none() || !admin_auth_confirmed {
            return false;
        }
        let effective = board_mode(peer.trust_log(), true);
        if effective.seals_content() {
            if peer.epoch_announces().is_empty() {
                return false;
            }
            if peer.me_authorized() && peer.epoch_held().is_none() {
                return false;
            }
        }
        true
    } else {
        let Some(seed) = seed_device_id else {
            return false;
        };
        verified_author == Some(seed)
            || (saw_hello && authorized_caller_devices.get(&from_ep) == Some(&seed))
    }
}

fn on_auth_caught_up(
    peer: &TreePeer,
    my_id_bytes: [u8; 32],
    receiver: &GossipReceiver,
    auth_complete_sent_to: &mut HashSet<[u8; 32]>,
    out: &Out,
) {
    for (scope, key, msg) in auth_catchup(peer, my_id_bytes, true) {
        out.push(scope, key, &msg);
    }
    if let Some(h) = peer.sign_mesh(peer.hello()) {
        out.push(Scope::Swarm, None, &h);
    }
    if !peer.auth_recovery_blocked() {
        for n in receiver.neighbors() {
            auth_complete_sent_to.insert(*n.as_bytes());
        }
    }
}

fn format_terminal_line(status: &str, head: &str, saved: bool) -> String {
    #[derive(Serialize)]
    struct TerminalLine<'a> {
        status: &'a str,
        head: &'a str,
        saved: bool,
    }
    let json = serde_json::to_string(&TerminalLine { status, head, saved })
        .expect("serialize terminal NDJSON line");
    format!("{json}\n")
}

fn topic_fingerprint(topic: &[u8; 32]) -> String {
    data_encoding::HEXLOWER.encode(&topic[..4])
}

fn unix_now_secs() -> u64 {
    crate::sync::control::unix_now_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    use axum::http::StatusCode;
    use data_encoding::HEXLOWER;
    use riftpipe_core::security::crypto::BoardSecret;
    use riftpipe_core::sync::head::{open_head_outer, open_head_state};
    use riftpipe_core::security::identity::{DeviceKey, TrustEntry};
    use riftpipe_core::security::onboard::JoinRequest;
    use riftpipe_core::security::ticket;
    use riftpipe_core::network::wake::{sign_wake_device, WakeReason};
    use serde_json::json;

    use crate::server::bundle::{load_or_create_identity, BoardStore, StorageCrypto};
    use crate::server::http::{router, ServerConfig, ServerState};
    use crate::server::storage::LocalDirStorage;

    const TEST_ADMIN_TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";

    fn temp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "riftpipe-wake-loop-test-{tag}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    async fn local_relay() -> (iroh_relay::server::Server, Url) {
        let mut config = iroh_relay::server::ServerConfig::default();
        config.relay = Some(iroh_relay::server::RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
        let server = iroh_relay::server::Server::spawn(config)
            .await
            .expect("spawn local relay");
        let url: Url = format!("http://{}", server.http_addr().expect("http addr"))
            .parse()
            .expect("relay url");
        (server, url)
    }

    /// Card-4 finding 1 (P0): `ServerNode::bind` must never fall back to `presets::N0`
    /// or a pkarr address-lookup service — either would let a caller's `EndpointId`
    /// resolve through n0's DNS / an attacker relay, bypassing `sanitize_peer_addr`'s
    /// `allowed_relays` check (SSRF). Once the endpoint is online, its home relay must
    /// be exactly our configured relay, and its address-lookup services must be only
    /// our `MeshAddressLookup` and gossip's own `GossipAddressLookup` (added by
    /// `Gossip::builder().spawn` to share mesh-peer addresses) — never a pkarr/n0 DNS
    /// resolver.
    #[tokio::test(flavor = "multi_thread")]
    async fn server_node_bind_never_falls_back_to_n0_or_pkarr_lookup() {
        use iroh::Watcher;

        let (_relay, relay_url) = local_relay().await;
        let sk = SecretKey::generate();
        let node = ServerNode::bind(sk, std::slice::from_ref(&relay_url)).await.expect("bind");
        let lookup = node.endpoint.address_lookup().expect("address lookup open");
        assert_eq!(lookup.len(), 2, "only MeshAddressLookup + gossip's GossipAddressLookup");
        let services_debug = format!("{lookup:?}");
        assert!(
            services_debug.contains("MeshAddressLookup") && services_debug.contains("GossipAddressLookup"),
            "unexpected address-lookup services: {services_debug}"
        );
        assert!(
            !services_debug.contains("Pkarr") && !services_debug.contains("Dns"),
            "no pkarr/DNS resolver may be registered (SSRF via n0): {services_debug}"
        );
        tokio::time::timeout(std::time::Duration::from_secs(10), node.endpoint.online())
            .await
            .expect("endpoint goes online over the configured relay");
        let status = node.endpoint.home_relay_status().get();
        assert_eq!(
            status.iter().map(|s| s.url().clone()).collect::<Vec<_>>(),
            vec![RelayUrl::from(relay_url)],
            "the endpoint's home relay must be exactly the configured allowlist entry"
        );
        node.close().await;
    }

    async fn make_test_server(
        dir: &Path,
        relay_url: Url,
        wake_grace_secs: u64,
        wake_no_peer_secs: u64,
        wake_cap_secs: u64,
        cooldown_member_secs: u64,
    ) -> (
        String,
        Arc<ServerState>,
        Arc<WakeCoordinator>,
        tokio::task::JoinHandle<()>,
    ) {
        let storage = Arc::new(LocalDirStorage::new(dir).unwrap());
        let crypto = StorageCrypto::new([0x55; 32], None);
        let store = Arc::new(BoardStore::new(storage, crypto).with_allow_dev_urls(true));
        let (identity, _) = load_or_create_identity(store.storage(), store.crypto())
            .await
            .unwrap();

        let mut cfg = ServerConfig::new(TEST_ADMIN_TOKEN.to_string()).unwrap();
        cfg.allow_dev_urls = true;
        cfg.allowed_relays = vec![relay_url];
        cfg.wake_grace_secs = wake_grace_secs;
        cfg.wake_no_peer_secs = wake_no_peer_secs;
        cfg.wake_cap_secs = wake_cap_secs;
        cfg.cooldown_member_secs = cooldown_member_secs;
        cfg.cooldown_restricted_secs = cooldown_member_secs * 5;

        let stub = Arc::new(crate::server::http::StubWakeManager);
        let state = Arc::new(ServerState::new(cfg, store, identity, stub).await.unwrap());
        let shared = Arc::new(SharedWakeCoordinator::new(state.clone()));
        let coord = shared.inner().clone();
        state.set_session_manager(shared).await;
        let app = router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), state, coord, handle)
    }

    async fn enroll_claimed_board(
        client: &reqwest::Client,
        base: &str,
        board: &BoardSecret,
        trust_entries: &[TrustEntry],
    ) {
        let host_sk = SecretKey::from_bytes(&rand::random());
        let host_bytes = postcard::to_allocvec(&EndpointAddr::new(host_sk.public())).unwrap();
        let t = ticket::encode(board, &host_bytes, &[]).unwrap();
        let body = json!({
            "ticket": t,
            "claimed": true,
            "trust_entries": trust_entries,
        });
        let resp = client
            .post(format!("{base}/admin/boards"))
            .header("authorization", format!("Bearer {TEST_ADMIN_TOKEN}"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    fn build_device_wake_body(
        topic: &[u8; 32],
        server_endpoint_id: &[u8; 32],
        caller_key: &DeviceKey,
        peer_addr: &EndpointAddr,
        reason: WakeReason,
    ) -> serde_json::Value {
        let ts = current_time_ms() / 1000;
        let nonce: [u8; 16] = rand::random();
        let peer_addr_bytes = postcard::to_allocvec(peer_addr).unwrap();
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
            riftpipe_core::network::wake::WakeAuth::Device { device_id, sig } => (device_id, sig),
            _ => unreachable!(),
        };
        let reason_str = match reason {
            WakeReason::Edit => "edit",
            WakeReason::Catchup => "catchup",
            WakeReason::Invite => "invite",
        };
        json!({
            "topic": HEXLOWER.encode(topic),
            "ts": ts,
            "nonce": HEXLOWER.encode(&nonce),
            "peer_addr": data_encoding::BASE64URL_NOPAD.encode(&peer_addr_bytes),
            "reason": reason_str,
            "auth": {
                "type": "device",
                "device_id": HEXLOWER.encode(&dev_id),
                "sig": HEXLOWER.encode(&sig),
            }
        })
    }

    async fn post_wake(
        client: &reqwest::Client,
        base: &str,
        body: &serde_json::Value,
    ) -> (StatusCode, String) {
        let resp = client
            .post(format!("{base}/wake"))
            .json(body)
            .send()
            .await
            .unwrap();
        let status = StatusCode::from_u16(resp.status().as_u16()).unwrap();
        let text = resp.text().await.unwrap();
        (status, text)
    }

    #[tokio::test]
    async fn wake_no_peer_persists_cooldown_and_returns_429_before_200() {
        let (_relay, relay_url) = local_relay().await;
        let dir = temp_dir("no-peer");
        let (base, state, coord, server_handle) =
            make_test_server(&dir, relay_url.clone(), 1, 1, 10, 30).await;
        let client = reqwest::Client::new();

        let admin = DeviceKey::from_seed(&[0x11; 32]);
        let board = BoardSecret::CreatorBound {
            nonce: [0x22; 32],
            creator: admin.id(),
        };
        let genesis = admin.bound_genesis(&board.topic(), None);
        enroll_claimed_board(&client, &base, &board, &[genesis]).await;

        // Unreachable peer EndpointAddr on the local relay.
        let ghost_sk = SecretKey::from_bytes(&rand::random());
        let ghost_addr = EndpointAddr::from_parts(
            ghost_sk.public(),
            vec![iroh::TransportAddr::Relay(RelayUrl::from(relay_url))],
        );

        let ep_bytes = state.endpoint_id_bytes();
        let body1 = build_device_wake_body(
            &board.topic(),
            &ep_bytes,
            &admin,
            &ghost_addr,
            WakeReason::Catchup,
        );
        let (st1, text1) = post_wake(&client, &base, &body1).await;
        assert_eq!(st1, StatusCode::OK);
        let lines: Vec<serde_json::Value> = text1
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["status"], "waking");
        assert_eq!(lines.last().unwrap()["status"], "no_peer");
        assert_eq!(lines.last().unwrap()["saved"], false);

        // Meta cooldown was persisted to disk (even across a fresh load_meta).
        let (meta, _) = state.store().load_meta(&board).await.unwrap();
        assert!(meta.last_member_wake_ms > 0);
        assert_eq!(meta.min_bundle_gen, 0);

        // Second wake immediately after no_peer returns 429 before 200.
        let body2 = build_device_wake_body(
            &board.topic(),
            &ep_bytes,
            &admin,
            &ghost_addr,
            WakeReason::Catchup,
        );
        let resp2 = client
            .post(format!("{base}/wake"))
            .json(&body2)
            .send()
            .await
            .unwrap();
        assert_eq!(resp2.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(resp2.headers().get("retry-after").is_some());

        coord.shutdown().await;
        server_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn wake_syncs_admin_and_persists_bundle_meta_and_head() {
        let (_relay, relay_url) = local_relay().await;
        let dir = temp_dir("sync-settle");
        let admin_dir = temp_dir("admin-peer");
        let (base, state, coord, server_handle) =
            make_test_server(&dir, relay_url.clone(), 1, 10, 25, 1).await;
        let client = reqwest::Client::new();

        let admin = DeviceKey::from_seed(&[0x31; 32]);
        let board = BoardSecret::CreatorBound {
            nonce: [0x32; 32],
            creator: admin.id(),
        };
        let binding = BoardBinding::from_secret(&board);
        let server_dev_id = state.identity().device_key().id();
        let server_enc_pub = state.identity().enc_key().public();

        // Admin creates claimed Restricted board, grants server Member, wraps epoch 1, and adds a file.
        let mut admin_peer = TreePeer::new();
        admin_peer.set_board(binding);
        admin_peer.set_allow_dev_urls(true);
        admin_peer.set_identity(DeviceKey::from_seed(&[0x31; 32]), true);
        let genesis = admin.bound_genesis(&board.topic(), None);
        let grant_server = admin.grant(server_dev_id, Role::Member, [3; 16]);
        let _ = admin_peer.authorize_and_apply(MeshMsg::Trust(genesis.clone()), &admin_dir);
        let _ = admin_peer.authorize_and_apply(MeshMsg::Trust(grant_server.clone()), &admin_dir);
        // Teach admin's EpochBook the server's enc_pubkey via a JoinRequest signed by the server.
        let srv_req = JoinRequest::create(&state.identity().device_key(), "server");
        assert_eq!(srv_req.enc_pub, server_enc_pub);
        let _ = admin_peer.authorize_and_apply(MeshMsg::Request(srv_req), &admin_dir);
        let _ = admin_peer.startup();
        std::fs::write(admin_dir.join("notes.md"), "hello from admin\n").unwrap();
        admin_peer.seed(&admin_dir);
        admin_peer.save_auth(&admin_dir);

        enroll_claimed_board(&client, &base, &board, &[genesis, grant_server]).await;

        // Bind a live Admin iroh endpoint on the same test relay and drive a minimal gossip peer.
        let relay_map: RelayMap = RelayConfig::new(RelayUrl::from(relay_url.clone()), None).into();
        let admin_ep = Endpoint::builder(iroh::endpoint::presets::Minimal)
            .relay_mode(RelayMode::Custom(relay_map))
            .transport_config(crate::net::transport::mesh_quic_config())
            .portmapper_config(PortmapperConfig::Disabled)
            .clear_ip_transports()
            .bind()
            .await
            .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), admin_ep.online()).await;
        let admin_gossip = Gossip::builder().spawn(admin_ep.clone());
        let admin_router = Router::builder(admin_ep.clone())
            .accept(iroh_gossip::ALPN, admin_gossip.clone())
            .spawn();
        let (admin_sender, mut admin_receiver) = admin_gossip
            .subscribe(TopicId::from_bytes(board.topic()), Vec::new())
            .await
            .unwrap()
            .split();
        let admin_cipher = Arc::new(board.mesh_cipher());
        let admin_out = Out::new();
        let _admin_drain = spawn_drain(admin_sender.clone(), admin_cipher.clone(), admin_out.clone());
        let admin_ep_id = *admin_ep.id().as_bytes();
        let admin_addr = EndpointAddr::from_parts(
            admin_ep.id(),
            vec![iroh::TransportAddr::Relay(RelayUrl::from(relay_url.clone()))],
        );

        let (stop_tx, mut stop_rx) = watch::channel(false);
        let admin_dir_task = admin_dir.clone();
        let admin_task = tokio::spawn(async move {
            let mut assembler = MeshAssembler::new();
            let start = Instant::now();
            let ae_now = || start.elapsed().as_millis() as u64;
            let mut ae = AntiEntropy::new(0, 7);
            let mut ae_tick = interval(Duration::from_millis(AE_TICK_MS));
            ae_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => break,
                    _ = ae_tick.tick() => {
                        let neighbors: Vec<[u8; 32]> =
                            admin_receiver.neighbors().map(|n| *n.as_bytes()).collect();
                        if let Some(scope) = ae.poll(ae_now(), admin_peer.generation(), &neighbors) {
                            if let Some(mm) = admin_peer.sign_mesh(admin_peer.hello()) {
                                admin_out.push(scope, None, &mm);
                            }
                        }
                    }
                    ev = admin_receiver.next() => {
                        let Some(Ok(ev)) = ev else { break };
                        match ev {
                            Event::NeighborUp(id) => {
                                for (scope, key, msg) in neighbor_up_catchup(&admin_peer, admin_ep_id, true) {
                                    admin_out.push(scope, key, &msg);
                                }
                                ae.on_neighbor_up(ae_now(), *id.as_bytes());
                            }
                            Event::Received(m) => {
                                let from = *m.delivered_from.as_bytes();
                                let is_direct = m.scope.is_direct();
                                let Some(plain) = admin_cipher.open(&m.content) else { continue };
                                let Some(gm) = assembler.feed(&plain) else { continue };
                                match gm {
                                    MeshMsg::Presence { .. }
                                    | MeshMsg::Version { .. }
                                    | MeshMsg::AuthComplete { .. }
                                    | MeshMsg::AuthCompleteRequest
                                    | MeshMsg::ClaimDelegation(_) => {}
                                    other => {
                                        let ob = admin_peer.authorize_and_apply(other, &admin_dir_task);
                                        if let (Some(c), true) = (ob.hello, is_direct) {
                                            ae.on_hello(ae_now(), from, c);
                                        }
                                        for (key, r) in ob.keyed_swarm() {
                                            admin_out.push(Scope::Swarm, key, &r);
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            admin_peer
        });

        let ep_bytes = state.endpoint_id_bytes();
        let wake_body = build_device_wake_body(
            &board.topic(),
            &ep_bytes,
            &admin,
            &admin_addr,
            WakeReason::Edit,
        );
        let (st, text) = post_wake(&client, &base, &wake_body).await;
        assert_eq!(st, StatusCode::OK, "wake response: {text}");
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["status"], "waking");
        let last = lines.last().unwrap();
        assert_eq!(last["status"], "settled", "lines: {lines:?}");
        assert_eq!(last["saved"], true);
        let head_hex = last["head"].as_str().unwrap();
        assert_eq!(head_hex, head_id_hex(&board));

        // Verify persisted meta, bundle, and 161-byte public head.
        let (meta, _) = state.store().load_meta(&board).await.unwrap();
        assert!(meta.auth_caught_up, "pre-seed auth_caught_up must flip true");
        assert!(meta.claimed);
        assert_eq!(meta.min_bundle_gen, 1);

        let (bundle, _) = state
            .store()
            .load_bundle(&board, &meta, &state.identity().enc_key())
            .await
            .unwrap();
        assert_eq!(bundle.bundle_gen, 1);
        let notes_rec = bundle
            .durable_paths
            .iter()
            .find(|d| d.path == "notes.md")
            .expect("synced text file must be persisted in durable_paths");
        let mut restored_sync = riftpipe_core::sync::Syncer::new("check");
        restored_sync.import_committed_text(notes_rec).unwrap();
        assert!(
            matches!(
                restored_sync.current_path_write("notes.md").change,
                Some(riftpipe_core::sync::Change::Write { ref bytes, .. })
                    if bytes == b"hello from admin\n"
            ),
            "restored notes.md must match admin content"
        );

        let head_obj = state
            .store()
            .storage()
            .get(&format!("heads/{head_hex}"), 1024)
            .await
            .unwrap();
        assert_eq!(head_obj.bytes.len(), riftpipe_core::sync::head::HEAD_BLOB_LEN);
        let outer = open_head_outer(&board, &head_obj.bytes).unwrap();
        assert_ne!(outer.epoch_id, [0u8; 8], "Restricted board head must be epoch-keyed");

        let _ = stop_tx.send(true);
        let admin_peer = admin_task.await.unwrap();
        let mut book = riftpipe_core::security::epoch::EpochBook::new(&DeviceKey::from_seed(&[0x31; 32]));
        for a in admin_peer.epoch_announces() {
            let _ = book.ingest(a.clone(), admin_peer.trust_log());
        }
        let payload = open_head_state(&board, AccessMode::Restricted, &outer, &book).unwrap();
        assert!(payload.updated_ms > 0);

        let _ = admin_router.shutdown().await;
        admin_ep.close().await;
        coord.shutdown().await;
        server_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&admin_dir);
    }

    #[tokio::test]
    async fn wake_enforces_max_concurrent_sessions_and_sigterm_flush() {
        let (_relay, relay_url) = local_relay().await;
        let dir = temp_dir("caps-shutdown");
        let (base, state, coord, server_handle) =
            make_test_server(&dir, relay_url.clone(), 1, 20, 30, 1).await;
        let client = reqwest::Client::new();

        let admin = DeviceKey::from_seed(&[0x41; 32]);
        let ghost_sk = SecretKey::from_bytes(&rand::random());
        let ghost_addr = EndpointAddr::from_parts(
            ghost_sk.public(),
            vec![iroh::TransportAddr::Relay(RelayUrl::from(relay_url))],
        );

        let mut boards = Vec::new();
        for i in 0..(MAX_CONCURRENT_SESSIONS + 1) {
            let board = BoardSecret::CreatorBound {
                nonce: [0x50 + i as u8; 32],
                creator: admin.id(),
            };
            let genesis = admin.bound_genesis(&board.topic(), None);
            enroll_claimed_board(&client, &base, &board, &[genesis]).await;
            boards.push(board);
        }

        // Start 4 concurrent wake sessions (all waiting for peers).
        let ep_bytes = state.endpoint_id_bytes();
        let mut resp_streams = Vec::new();
        for board in &boards[..MAX_CONCURRENT_SESSIONS] {
            let body = build_device_wake_body(
                &board.topic(),
                &ep_bytes,
                &admin,
                &ghost_addr,
                WakeReason::Catchup,
            );
            let resp = client
                .post(format!("{base}/wake"))
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            resp_streams.push(resp);
        }
        assert_eq!(coord.active_session_count().await, MAX_CONCURRENT_SESSIONS);

        // 5th concurrent board session is rejected with 429 Too Many Requests + Retry-After.
        let body5 = build_device_wake_body(
            &boards[MAX_CONCURRENT_SESSIONS].topic(),
            &ep_bytes,
            &admin,
            &ghost_addr,
            WakeReason::Catchup,
        );
        let resp5 = client
            .post(format!("{base}/wake"))
            .json(&body5)
            .send()
            .await
            .unwrap();
        assert_eq!(resp5.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(resp5.headers().get("retry-after").is_some());

        // Trigger SIGTERM graceful shutdown: all 4 active streams close cleanly with terminal NDJSON.
        coord.shutdown().await;
        assert_eq!(coord.active_session_count().await, 0);

        for resp in resp_streams {
            let text = resp.text().await.unwrap();
            let lines: Vec<serde_json::Value> = text
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            assert_eq!(lines[0]["status"], "waking");
            assert_eq!(lines.last().unwrap()["status"], "timeout");
        }

        server_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Card-4 finding 3 (P1): once a session has picked its `ExitReason` and set
    /// `ActiveSession::closing` (about to stop draining `attach_tx` and commit), a
    /// second caller for the same board must be rejected (429 + Retry-After) rather
    /// than attach to a channel nobody drains, or race a freshly started session's
    /// `attach_or_start` over the closing session's stale `meta`/`meta_etag`.
    #[tokio::test(flavor = "multi_thread")]
    async fn wake_rejects_second_caller_while_session_is_closing() {
        let (_relay, relay_url) = local_relay().await;
        let dir = temp_dir("closing-toctou");
        let (base, state, coord, server_handle) =
            make_test_server(&dir, relay_url.clone(), 20, 20, 30, 1).await;
        let client = reqwest::Client::new();

        let admin = DeviceKey::from_seed(&[0x41; 32]);
        let ghost_sk = SecretKey::from_bytes(&rand::random());
        let ghost_addr =
            EndpointAddr::from_parts(ghost_sk.public(), vec![iroh::TransportAddr::Relay(RelayUrl::from(relay_url))]);
        let board = BoardSecret::CreatorBound {
            nonce: [0x60; 32],
            creator: admin.id(),
        };
        let genesis = admin.bound_genesis(&board.topic(), None);
        enroll_claimed_board(&client, &base, &board, &[genesis]).await;

        let ep_bytes = state.endpoint_id_bytes();
        let body = build_device_wake_body(&board.topic(), &ep_bytes, &admin, &ghost_addr, WakeReason::Catchup);
        let resp = client.post(format!("{base}/wake")).json(&body).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(coord.active_session_count().await, 1);

        // Simulate the session having picked its `ExitReason` and started closing,
        // before it has committed and been removed from the session map.
        {
            let guard = coord.sessions.lock().await;
            let session = guard.get(&board.topic()).expect("session present");
            session.closing.store(true, std::sync::atomic::Ordering::Release);
        }

        let body2 = build_device_wake_body(&board.topic(), &ep_bytes, &admin, &ghost_addr, WakeReason::Catchup);
        let resp2 = client.post(format!("{base}/wake")).json(&body2).send().await.unwrap();
        assert_eq!(resp2.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(resp2.headers().get("retry-after").is_some());

        server_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Card-4 finding 4 (P1): `should_mark_auth_caught_up` must stay closed for a
    /// claimed/founder board until `admin_auth_confirmed` is true — i.e. until a
    /// verified Admin author, a confirmed `MeshMsg::AuthComplete`, or the pre-seed
    /// LinkEditor proof has actually been seen, never from a bare `NeighborUp`
    /// (which never sets `admin_auth_confirmed`, see `drive_wake_topic`).
    #[test]
    fn should_mark_auth_caught_up_requires_admin_auth_confirmed() {
        let admin = DeviceKey::from_seed(&[0x70; 32]);
        let board_secret = BoardSecret::CreatorBound { nonce: [0x71; 32], creator: admin.id() };
        let scratch = temp_dir("should-mark-auth");

        let mut peer = TreePeer::new();
        peer.set_board(BoardBinding::from_secret(&board_secret));
        let genesis = admin.bound_genesis(&board_secret.topic(), None);
        let _ = peer.authorize_and_apply(MeshMsg::Trust(genesis), &scratch);
        let access = admin.set_access(AccessMode::LinkEditor, 1, [0x72; 16]);
        let _ = peer.authorize_and_apply(MeshMsg::Trust(access), &scratch);
        assert_eq!(peer.founder(), Some(admin.id()));
        assert_eq!(board_mode(peer.trust_log(), true), AccessMode::LinkEditor);

        let no_callers = HashMap::new();
        // A bare `NeighborUp` (or any state short of an authoritative Admin
        // confirmation) must never open the pre-seed gate, even though the board
        // is claimed with a known founder.
        assert!(
            !should_mark_auth_caught_up(&peer, true, None, false, None, false, [0u8; 32], &no_callers),
            "admin_auth_confirmed=false must never open the pre-seed gate"
        );
        // Once a legitimate authoritative confirmation has been seen, the gate opens
        // (LinkEditor mode doesn't seal content, so no epoch catch-up is required).
        assert!(
            should_mark_auth_caught_up(&peer, true, None, true, None, false, [0u8; 32], &no_callers),
            "admin_auth_confirmed=true opens the pre-seed gate once the board is unsealed"
        );
        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[tokio::test]
    async fn wake_loop_large_file_blob_roundtrip() {
        let (_relay, relay_url) = local_relay().await;
        let dir = temp_dir("blob-roundtrip-srv");
        let admin_dir = temp_dir("blob-roundtrip-admin");
        let joiner_dir = temp_dir("blob-roundtrip-joiner");

        let (base, state, coord, server_handle) =
            make_test_server(&dir, relay_url.clone(), 1, 10, 30, 0).await;
        let client = reqwest::Client::new();

        let admin = DeviceKey::from_seed(&[0x51; 32]);
        let joiner = DeviceKey::from_seed(&[0x52; 32]);
        let board = BoardSecret::CreatorBound {
            nonce: [0x53; 32],
            creator: admin.id(),
        };
        let binding = BoardBinding::from_secret(&board);
        let server_dev_id = state.identity().device_key().id();

        // Admin creates claimed Restricted board, grants server + joiner as Members,
        // wraps epoch 1 for both, and seeds a > 512 KiB file.
        let mut admin_peer = TreePeer::new();
        admin_peer.set_board(binding);
        admin_peer.set_allow_dev_urls(true);
        admin_peer.set_identity(DeviceKey::from_seed(&[0x51; 32]), true);
        let genesis = admin.bound_genesis(&board.topic(), None);
        let grant_server = admin.grant(server_dev_id, Role::Member, [11; 16]);
        let grant_joiner = admin.grant(joiner.id(), Role::Member, [12; 16]);
        let _ = admin_peer.authorize_and_apply(MeshMsg::Trust(genesis.clone()), &admin_dir);
        let _ = admin_peer.authorize_and_apply(MeshMsg::Trust(grant_server.clone()), &admin_dir);
        let _ = admin_peer.authorize_and_apply(MeshMsg::Trust(grant_joiner.clone()), &admin_dir);
        let srv_req = JoinRequest::create(&state.identity().device_key(), "server");
        let joiner_req = JoinRequest::create(&joiner, "joiner");
        let _ = admin_peer.authorize_and_apply(MeshMsg::Request(srv_req), &admin_dir);
        let _ = admin_peer.authorize_and_apply(MeshMsg::Request(joiner_req), &admin_dir);
        let _ = admin_peer.startup();

        let large_bytes: Vec<u8> = (0..(600 * 1024))
            .map(|i| ((i * 31 + 17) & 0xff) as u8)
            .collect();
        let admin_file = admin_dir.join("big.bin");
        std::fs::write(&admin_file, &large_bytes).unwrap();
        admin_peer.seed(&admin_dir);
        admin_peer.save_auth(&admin_dir);

        let (_, manifest) = admin_peer
            .active_blob_manifests()
            .get("big.bin")
            .cloned()
            .expect("600 KiB file must be tracked as a blob manifest");

        enroll_claimed_board(&client, &base, &board, &[genesis, grant_server, grant_joiner]).await;

        // Bind admin endpoint with both Gossip and BLOB_ALPN BlobRouter.
        let relay_map: RelayMap = RelayConfig::new(RelayUrl::from(relay_url.clone()), None).into();
        let admin_ep = Endpoint::builder(iroh::endpoint::presets::Minimal)
            .relay_mode(RelayMode::Custom(relay_map))
            .transport_config(crate::net::transport::mesh_quic_config())
            .portmapper_config(PortmapperConfig::Disabled)
            .clear_ip_transports()
            .bind()
            .await
            .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), admin_ep.online()).await;
        let admin_gossip = Gossip::builder().spawn(admin_ep.clone());
        let admin_blob_router = BlobRouter::new(admin_ep.id());
        let mut admin_hydrated = HashMap::new();
        admin_hydrated.insert(manifest.file_hash, (admin_file.clone(), manifest.clone()));
        let admin_blob_ctx = Arc::new(BoardBlobContext::new(build_server_board_auth_snapshot(
            board,
            &admin_peer,
            &admin_hydrated,
        )));
        admin_blob_router.register_board(board.topic(), admin_blob_ctx);
        let admin_router = Router::builder(admin_ep.clone())
            .accept(iroh_gossip::ALPN, admin_gossip.clone())
            .accept(BLOB_ALPN, admin_blob_router.clone())
            .spawn();

        let (admin_sender, mut admin_receiver) = admin_gossip
            .subscribe(TopicId::from_bytes(board.topic()), Vec::new())
            .await
            .unwrap()
            .split();
        let admin_cipher = Arc::new(board.mesh_cipher());
        let admin_out = Out::new();
        let _admin_drain = spawn_drain(admin_sender.clone(), admin_cipher.clone(), admin_out.clone());
        let admin_ep_id = *admin_ep.id().as_bytes();
        let admin_addr = EndpointAddr::from_parts(
            admin_ep.id(),
            vec![iroh::TransportAddr::Relay(RelayUrl::from(relay_url.clone()))],
        );

        let (stop_tx, mut stop_rx) = watch::channel(false);
        let admin_dir_task = admin_dir.clone();
        let admin_task = tokio::spawn(async move {
            let mut assembler = MeshAssembler::new();
            let start = Instant::now();
            let ae_now = || start.elapsed().as_millis() as u64;
            let mut ae = AntiEntropy::new(0, 17);
            let mut ae_tick = interval(Duration::from_millis(AE_TICK_MS));
            ae_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = stop_rx.changed() => break,
                    _ = ae_tick.tick() => {
                        let neighbors: Vec<[u8; 32]> =
                            admin_receiver.neighbors().map(|n| *n.as_bytes()).collect();
                        if let Some(scope) = ae.poll(ae_now(), admin_peer.generation(), &neighbors) {
                            if let Some(mm) = admin_peer.sign_mesh(admin_peer.hello()) {
                                admin_out.push(scope, None, &mm);
                            }
                        }
                    }
                    ev = admin_receiver.next() => {
                        let Some(Ok(ev)) = ev else { break };
                        match ev {
                            Event::NeighborUp(id) => {
                                for (scope, key, msg) in neighbor_up_catchup(&admin_peer, admin_ep_id, true) {
                                    admin_out.push(scope, key, &msg);
                                }
                                ae.on_neighbor_up(ae_now(), *id.as_bytes());
                            }
                            Event::Received(m) => {
                                let from = *m.delivered_from.as_bytes();
                                let is_direct = m.scope.is_direct();
                                let Some(plain) = admin_cipher.open(&m.content) else { continue };
                                let Some(gm) = assembler.feed(&plain) else { continue };
                                match gm {
                                    MeshMsg::Presence { .. }
                                    | MeshMsg::Version { .. }
                                    | MeshMsg::AuthComplete { .. }
                                    | MeshMsg::AuthCompleteRequest
                                    | MeshMsg::ClaimDelegation(_) => {}
                                    other => {
                                        let ob = admin_peer.authorize_and_apply(other, &admin_dir_task);
                                        if let (Some(c), true) = (ob.hello, is_direct) {
                                            ae.on_hello(ae_now(), from, c);
                                        }
                                        for (key, r) in ob.keyed_swarm() {
                                            admin_out.push(Scope::Swarm, key, &r);
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        });

        // Host wakes server #1 -> server fetches big.bin over BLOB_ALPN and persists it.
        let ep_bytes = state.endpoint_id_bytes();
        let wake_body = build_device_wake_body(
            &board.topic(),
            &ep_bytes,
            &admin,
            &admin_addr,
            WakeReason::Edit,
        );
        let (st, text) = post_wake(&client, &base, &wake_body).await;
        assert_eq!(st, StatusCode::OK, "host wake failed: {text}");
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let last = lines.last().unwrap();
        assert_eq!(last["status"], "settled", "lines: {lines:?}");
        assert_eq!(last["saved"], true);

        // Shut down host AND server #1 completely.
        let _ = stop_tx.send(true);
        let _ = admin_task.await;
        let _ = admin_router.shutdown().await;
        admin_ep.close().await;
        coord.shutdown().await;
        server_handle.abort();

        // Restart server #2 from the same LocalDirStorage directory (host is offline!).
        let (base2, state2, coord2, server_handle2) =
            make_test_server(&dir, relay_url.clone(), 1, 10, 30, 0).await;
        let ep_bytes2 = state2.endpoint_id_bytes();
        let server_ep_id2 = EndpointId::from_bytes(&ep_bytes2).unwrap();

        // Offline joiner binds a fresh endpoint and wakes server #2.
        let relay_map2: RelayMap = RelayConfig::new(RelayUrl::from(relay_url.clone()), None).into();
        let joiner_ep = Endpoint::builder(iroh::endpoint::presets::Minimal)
            .relay_mode(RelayMode::Custom(relay_map2))
            .transport_config(crate::net::transport::mesh_quic_config())
            .portmapper_config(PortmapperConfig::Disabled)
            .clear_ip_transports()
            .bind()
            .await
            .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), joiner_ep.online()).await;
        let joiner_gossip = Gossip::builder().spawn(joiner_ep.clone());
        let joiner_router = Router::builder(joiner_ep.clone())
            .accept(iroh_gossip::ALPN, joiner_gossip.clone())
            .spawn();
        let (joiner_sender, mut joiner_receiver) = joiner_gossip
            .subscribe(TopicId::from_bytes(board.topic()), Vec::new())
            .await
            .unwrap()
            .split();
        let joiner_cipher = Arc::new(board.mesh_cipher());
        let joiner_out = Out::new();
        let _joiner_drain =
            spawn_drain(joiner_sender.clone(), joiner_cipher.clone(), joiner_out.clone());
        let joiner_ep_id = *joiner_ep.id().as_bytes();
        let joiner_addr = EndpointAddr::from_parts(
            joiner_ep.id(),
            vec![iroh::TransportAddr::Relay(RelayUrl::from(relay_url.clone()))],
        );

        let mut joiner_peer = TreePeer::new();
        joiner_peer.set_board(binding);
        joiner_peer.set_allow_dev_urls(true);
        joiner_peer.set_identity(DeviceKey::from_seed(&[0x52; 32]), true);
        let _ = joiner_peer.startup();

        let (j_stop_tx, mut j_stop_rx) = watch::channel(false);
        let joiner_dir_task = joiner_dir.clone();
        let joiner_ep_task = joiner_ep.clone();
        let (fetched_tx, fetched_rx) = tokio::sync::oneshot::channel::<PathBuf>();
        let joiner_task = tokio::spawn(async move {
            let mut fetched_tx = Some(fetched_tx);
            let mut assembler = MeshAssembler::new();
            let start = Instant::now();
            let ae_now = || start.elapsed().as_millis() as u64;
            let mut ae = AntiEntropy::new(0, 29);
            let mut ae_tick = interval(Duration::from_millis(AE_TICK_MS));
            ae_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
            let mut fetched = false;
            loop {
                tokio::select! {
                    _ = j_stop_rx.changed() => break,
                    _ = ae_tick.tick() => {
                        let neighbors: Vec<[u8; 32]> =
                            joiner_receiver.neighbors().map(|n| *n.as_bytes()).collect();
                        if let Some(scope) = ae.poll(ae_now(), joiner_peer.generation(), &neighbors) {
                            if let Some(mm) = joiner_peer.sign_mesh(joiner_peer.hello()) {
                                joiner_out.push(scope, None, &mm);
                            }
                        }
                    }
                    ev = joiner_receiver.next() => {
                        let Some(Ok(ev)) = ev else { break };
                        match ev {
                            Event::NeighborUp(id) => {
                                for (scope, key, msg) in neighbor_up_catchup(&joiner_peer, joiner_ep_id, true) {
                                    joiner_out.push(scope, key, &msg);
                                }
                                ae.on_neighbor_up(ae_now(), *id.as_bytes());
                            }
                            Event::Received(m) => {
                                let from = *m.delivered_from.as_bytes();
                                let is_direct = m.scope.is_direct();
                                let Some(plain) = joiner_cipher.open(&m.content) else { continue };
                                let Some(gm) = assembler.feed(&plain) else { continue };
                                match gm {
                                    MeshMsg::Presence { .. }
                                    | MeshMsg::Version { .. }
                                    | MeshMsg::AuthComplete { .. }
                                    | MeshMsg::AuthCompleteRequest
                                    | MeshMsg::ClaimDelegation(_) => {}
                                    other => {
                                        let ob = joiner_peer.authorize_and_apply(other, &joiner_dir_task);
                                        if let (Some(c), true) = (ob.hello, is_direct) {
                                            ae.on_hello(ae_now(), from, c);
                                        }
                                        for (key, r) in ob.keyed_swarm() {
                                            joiner_out.push(Scope::Swarm, key, &r);
                                        }
                                    }
                                }
                                if !fetched {
                                    if let Some((ver, mfest)) = joiner_peer.pending_blobs().get("big.bin").cloned() {
                                        if let Some(auth) = build_server_blob_fetch_auth(board, &joiner_peer) {
                                            let dst = joiner_dir_task.join("big.bin");
                                            let res = crate::sync::blob_transport::fetch_blob_staged(
                                                &joiner_ep_task,
                                                &[server_ep_id2],
                                                &auth,
                                                &joiner_dir_task,
                                                Some(&dst),
                                                &mfest,
                                                &[],
                                                None,
                                            )
                                            .await;
                                            if let Ok((staging, _)) = res {
                                                if staging.commit_to(&dst).is_ok() {
                                                    let _ = joiner_peer.complete_blob_materialization(
                                                        &joiner_dir_task,
                                                        "big.bin",
                                                        ver,
                                                        mfest,
                                                    );
                                                    fetched = true;
                                                    if let Some(tx) = fetched_tx.take() {
                                                        let _ = tx.send(dst);
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        });

        let wake_body2 = build_device_wake_body(
            &board.topic(),
            &ep_bytes2,
            &joiner,
            &joiner_addr,
            WakeReason::Catchup,
        );
        let (st2, text2) = post_wake(&client, &base2, &wake_body2).await;
        assert_eq!(st2, StatusCode::OK, "joiner wake failed: {text2}");

        let dst_path = tokio::time::timeout(Duration::from_secs(10), fetched_rx)
            .await
            .expect("joiner should receive big.bin before timeout")
            .expect("fetched channel closed");
        let received = std::fs::read(&dst_path).unwrap();
        assert_eq!(received.len(), large_bytes.len());
        assert_eq!(received, large_bytes, "joiner must receive exact >512 KiB file over BLOB_ALPN");

        let _ = j_stop_tx.send(true);
        let _ = joiner_task.await;
        let _ = joiner_router.shutdown().await;
        joiner_ep.close().await;
        coord2.shutdown().await;
        server_handle2.abort();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&admin_dir);
        let _ = std::fs::remove_dir_all(&joiner_dir);
    }

    #[test]
    fn server_pod_enforces_rogue_viewer_and_drop_and_blob_read_auth() {
        use riftpipe_core::sync::SyncMsg;
        let admin_dir = temp_dir("pod-roles-admin");
        let server_dir = temp_dir("pod-roles-server");
        let viewer_dir = temp_dir("pod-roles-viewer");
        let drop_dir = temp_dir("pod-roles-drop");

        let admin = DeviceKey::from_seed(&[0x71; 32]);
        let server_dk = DeviceKey::from_seed(&[0x72; 32]);
        let viewer = DeviceKey::from_seed(&[0x73; 32]);
        let dropper = DeviceKey::from_seed(&[0x74; 32]);
        let board = BoardSecret::CreatorBound {
            nonce: [0x75; 32],
            creator: admin.id(),
        };
        let binding = BoardBinding::from_secret(&board);

        let genesis = admin.bound_genesis(&board.topic(), None);
        let grant_server = admin.grant(server_dk.id(), Role::Member, [1; 16]);
        let grant_viewer = admin.grant(viewer.id(), Role::Viewer, [2; 16]);
        let grant_drop = admin.grant_drop(dropper.id(), "drop-aabbccdd/".to_string(), [3; 16]);

        let mut admin_peer = TreePeer::new();
        admin_peer.set_board(binding);
        admin_peer.set_identity(DeviceKey::from_seed(&[0x71; 32]), true);
        for entry in [&genesis, &grant_server, &grant_viewer, &grant_drop] {
            let _ = admin_peer.authorize_and_apply(MeshMsg::Trust(entry.clone()), &admin_dir);
        }
        let srv_req = JoinRequest::create(&server_dk, "server");
        let viewer_req = JoinRequest::create(&viewer, "viewer");
        let drop_req = JoinRequest::create(&dropper, "dropper");
        for req in [srv_req, viewer_req, drop_req] {
            let _ = admin_peer.authorize_and_apply(MeshMsg::Request(req), &admin_dir);
        }
        let _ = admin_peer.startup();

        // Admin creates a file on the board.
        std::fs::write(admin_dir.join("board.bin"), b"original").unwrap();
        let admin_msgs = admin_peer.local_changes(&admin_dir.join("board.bin"), &admin_dir);

        // Bring up server pod peer, viewer peer, and drop peer with full auth catch-up.
        let mut server_peer = TreePeer::new();
        server_peer.set_board(binding);
        server_peer.set_identity(DeviceKey::from_seed(&[0x72; 32]), true);

        let mut viewer_peer = TreePeer::new();
        viewer_peer.set_board(binding);
        viewer_peer.set_identity(DeviceKey::from_seed(&[0x73; 32]), true);

        let mut drop_peer = TreePeer::new();
        drop_peer.set_board(binding);
        drop_peer.set_identity(DeviceKey::from_seed(&[0x74; 32]), true);

        for entry in [&genesis, &grant_server, &grant_viewer, &grant_drop] {
            let _ = server_peer.authorize_and_apply(MeshMsg::Trust(entry.clone()), &server_dir);
            let _ = viewer_peer.authorize_and_apply(MeshMsg::Trust(entry.clone()), &viewer_dir);
            let _ = drop_peer.authorize_and_apply(MeshMsg::Trust(entry.clone()), &drop_dir);
        }
        for ann in admin_peer.epochs().unwrap().announces() {
            let _ = server_peer.authorize_and_apply(MeshMsg::Epoch(ann.clone()), &server_dir);
            let _ = viewer_peer.authorize_and_apply(MeshMsg::Epoch(ann.clone()), &viewer_dir);
            let _ = drop_peer.authorize_and_apply(MeshMsg::Epoch(ann.clone()), &drop_dir);
        }
        for msg in admin_msgs {
            let sealed = admin_peer.sign_mesh(msg).unwrap();
            let _ = server_peer.authorize_and_apply(sealed, &server_dir);
        }
        assert_eq!(std::fs::read(server_dir.join("board.bin")).unwrap(), b"original");

        // Server BlobAuth allows Admin/Member/Viewer and rejects Drop.
        let blob_snap = build_server_board_auth_snapshot(board, &server_peer, &HashMap::new());
        assert!(blob_snap.can_read(&admin.id()));
        assert!(blob_snap.can_read(&server_dk.id()));
        assert!(blob_snap.can_read(&viewer.id()));
        assert!(!blob_snap.can_read(&dropper.id()), "server BlobAuth must reject Role::Drop");

        // Rogue Viewer sends signed+sealed create, overwrite, and delete -> server drops all writes.
        let seal_as = |key: &DeviceKey, peer: &TreePeer, msg: &SyncMsg| -> MeshMsg {
            let plain = postcard::to_allocvec(msg).unwrap();
            let inner = MeshMsg::SignedSync(key.sign_write(plain));
            peer.epochs().unwrap().seal(&inner, peer.trust_log()).unwrap()
        };
        let _ = server_peer.authorize_and_apply(
            seal_as(
                &viewer,
                &viewer_peer,
                &SyncMsg::Lww {
                    path: "rogue.bin".into(),
                    version: 1000,
                    bytes: b"bad".to_vec(),
                },
            ),
            &server_dir,
        );
        let _ = server_peer.authorize_and_apply(
            seal_as(
                &viewer,
                &viewer_peer,
                &SyncMsg::Lww {
                    path: "board.bin".into(),
                    version: u64::MAX,
                    bytes: b"corrupted".to_vec(),
                },
            ),
            &server_dir,
        );
        let _ = server_peer.authorize_and_apply(
            seal_as(
                &viewer,
                &viewer_peer,
                &SyncMsg::Delete {
                    path: "board.bin".into(),
                    ids: vec![1],
                    seen: vec![],
                    origin: None,
                    vv: vec![],
                    version: u64::MAX,
                },
            ),
            &server_dir,
        );
        assert!(!server_dir.join("rogue.bin").exists());
        assert_eq!(std::fs::read(server_dir.join("board.bin")).unwrap(), b"original");

        // Honest Viewer Hello -> server answers with sealed board state.
        let v_hello = viewer_peer.sign_mesh(viewer_peer.hello()).unwrap();
        let ob = server_peer.authorize_and_apply(v_hello, &server_dir);
        assert!(!ob.swarm.is_empty(), "server pod must answer Viewer Hello");
        for m in ob.swarm {
            let _ = viewer_peer.authorize_and_apply(m, &viewer_dir);
        }
        assert_eq!(std::fs::read(viewer_dir.join("board.bin")).unwrap(), b"original");

        // Drop peer creates under prefix -> server accepts & persists, sends no replies.
        let drop_create = drop_peer
            .sign_mesh(SyncMsg::Lww {
                path: "drop-aabbccdd/in.bin".into(),
                version: 1000,
                bytes: b"deposited".to_vec(),
            })
            .unwrap();
        let ob = server_peer.authorize_and_apply(drop_create, &server_dir);
        assert!(ob.swarm.is_empty(), "server must not reply to Drop peer");
        assert_eq!(std::fs::read(server_dir.join("drop-aabbccdd/in.bin")).unwrap(), b"deposited");

        // Rogue Drop overwrite, delete, and out-of-prefix create -> all rejected.
        for bad in [
            SyncMsg::Lww {
                path: "drop-aabbccdd/in.bin".into(),
                version: u64::MAX,
                bytes: b"overwritten".to_vec(),
            },
            SyncMsg::Delete {
                path: "drop-aabbccdd/in.bin".into(),
                ids: vec![1],
                seen: vec![],
                origin: None,
                vv: vec![],
                version: u64::MAX,
            },
            SyncMsg::Lww {
                path: "other/escape.bin".into(),
                version: 1000,
                bytes: b"nope".to_vec(),
            },
        ] {
            let ob = server_peer.authorize_and_apply(seal_as(&dropper, &drop_peer, &bad), &server_dir);
            assert!(ob.swarm.is_empty());
        }
        assert_eq!(std::fs::read(server_dir.join("drop-aabbccdd/in.bin")).unwrap(), b"deposited");
        assert!(!server_dir.join("other/escape.bin").exists());

        for d in [&admin_dir, &server_dir, &viewer_dir, &drop_dir] {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}
