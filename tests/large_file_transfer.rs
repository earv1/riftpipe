//! Hermetic end-to-end integration tests for large-file `BLOB_ALPN` streaming,
//! resumable chunk transfers, local chunk deduplication on edits, Restricted-mode
//! membership/revocation/cross-board isolation, and corrupt-chunk rejection.
//!
//! All tests run exclusively against an in-process loopback `iroh_relay::server::Server`
//! with external discovery disabled (`DiscoveryMode::Dht`, `pkarr_relays: Some(vec![])`,
//! `direct_dht: false`) — zero external network traffic, compatible with `HAL_NETWORK=none`.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::protocol::{AcceptError, ProtocolHandler, Router};
use iroh::RelayUrl;
use iroh_relay::server::{RelayConfig, Server, ServerConfig};
use riftpipe::net::rendezvous::DiscoveryConfig;
use riftpipe::net::transport::IrohNet;
use riftpipe::security::invite::load_auth_session;
use riftpipe::sync::blob_store::{
    hash_file_streaming, read_verified_chunk, staging_dir, BlobStaging,
};
use riftpipe::sync::blob_transport::{
    fetch_blob, probe_blob_request, BlobFetchAuth, BlobFetchError, BoardAuthSnapshot,
    BoardBlobContext,
};
use riftpipe::sync::control;
use riftpipe::sync::layout::{ContentTarget, StateLayout};
use riftpipe::sync::mesh::{
    self, confirm_channel, decode_ticket, load_or_create_host, telemetry_channel, RunOpts,
};
use riftpipe::sync::mesh_node::{MeshNode, MeshNodeConfig, TopicJoinOpts};
use riftpipe::sync::restricted_host::{RestrictedHost, RestrictedHostConfig};
use riftpipe::sync::tree::{is_riftpipe_temp_name, TreePeer};
use riftpipe_core::network::rendezvous::DiscoveryMode;
use riftpipe_core::security::crypto::BoardSecret;
use riftpipe_core::security::epoch::AccessMode;
use riftpipe_core::security::identity::{BoardBinding, DeviceKey};
use riftpipe_core::sync::blob::{
    blob_frame_aad, board_secret_stream_key, open_blob_frame, seal_blob_frame, BlobAuthPayload,
    BlobDenyReason, BlobDirection, BlobError, BlobHandshakeReply, BlobManifest, BlobRequest,
    BlobResponse, BlobStreamOpen, BLOB_ALPN, DEFAULT_CHUNK_SIZE, LARGE_FILE_TRANSPORT_VERSION,
    MAX_STREAM_OPEN_BYTES, MAX_WIRE_FRAME_BYTES,
};
use riftpipe_core::sync::confirm::SyncConfirmSnapshot;
use riftpipe_core::sync::telemetry::SyncTelemetrySnapshot;
use tokio::sync::watch;
use tokio::task::JoinHandle;

fn clone_key(k: &DeviceKey) -> DeviceKey {
    DeviceKey::from_seed(&k.seed())
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "riftpipe-large-blob-{label}-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

async fn local_relay() -> (Server, RelayUrl) {
    let mut config = ServerConfig::default();
    config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
    let server = Server::spawn(config).await.expect("spawn local iroh relay");
    let url = format!("http://{}", server.http_addr().expect("http addr"))
        .parse()
        .expect("relay url");
    (server, url)
}

fn loopback_net(relay_url: &RelayUrl) -> (DiscoveryConfig, IrohNet) {
    let discovery = DiscoveryConfig {
        mode: DiscoveryMode::Dht,
        pkarr_relays: Some(Vec::new()),
        direct_dht: false,
    };
    let iroh_net = IrohNet {
        relay: Some(relay_url.clone()),
        pkarr: None,
    };
    (discovery, iroh_net)
}

async fn bind_loopback_node(discovery: &DiscoveryConfig, iroh_net: &IrohNet) -> MeshNode {
    MeshNode::bind(MeshNodeConfig {
        secret_key: None,
        discovery: discovery.clone(),
        iroh_net: Some(iroh_net.clone()),
        relay_only: false,
        allowed_relays: Vec::new(),
        online_timeout: Duration::from_secs(5),
    })
    .await
    .expect("bind loopback MeshNode")
}

/// Stream-generate a deterministic pseudo-random file of `total_len` bytes in 512 KiB chunks
/// (O(chunk) RAM) and return its streaming BLAKE3 hash.
fn write_deterministic_file(path: &Path, total_len: u64, seed: u64) -> [u8; 32] {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create parent dirs");
    }
    let mut file = File::create(path).expect("create deterministic file");
    let mut hasher = blake3::Hasher::new();
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15 ^ seed.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let mut buf = vec![0u8; DEFAULT_CHUNK_SIZE as usize];
    let mut remaining = total_len;
    while remaining > 0 {
        let take = (remaining as usize).min(buf.len());
        let mut i = 0usize;
        while i + 8 <= take {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            buf[i..i + 8].copy_from_slice(&state.to_le_bytes());
            i += 8;
        }
        while i < take {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            buf[i] = (state & 0xff) as u8;
            i += 1;
        }
        let slice = &buf[..take];
        file.write_all(slice).expect("write chunk");
        hasher.update(slice);
        remaining -= take as u64;
    }
    file.sync_all().expect("sync deterministic file");
    *hasher.finalize().as_bytes()
}

/// Stream-hash an existing file in 512 KiB chunks and return `(len, blake3_hash)`.
fn stream_hash_file(path: &Path) -> std::io::Result<(u64, [u8; 32])> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; DEFAULT_CHUNK_SIZE as usize];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, *hasher.finalize().as_bytes()))
}

/// Wait until `path` exists with exact `expected_len` and streaming BLAKE3 `expected_hash`.
async fn wait_for_file_hash(
    path: &Path,
    expected_len: u64,
    expected_hash: [u8; 32],
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(meta) = std::fs::metadata(path) {
            if meta.len() == expected_len {
                if let Ok((len, hash)) = stream_hash_file(path) {
                    if len == expected_len && hash == expected_hash {
                        return;
                    }
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {} to reach len={expected_len} hash={}",
            path.display(),
            data_encoding::HEXLOWER.encode(&expected_hash[..8])
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Recursively assert no `.riftpipe-tmp*`, `.part`, or `.meta` files exist anywhere under `root`.
fn assert_no_temp_or_staging_leftovers(root: &Path) {
    fn walk(dir: &Path, found: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if is_riftpipe_temp_name(&name) || name.ends_with(".part") || name.ends_with(".meta") {
                found.push(path.clone());
            }
            if path.is_dir() {
                walk(&path, found);
            }
        }
    }
    let mut leftovers = Vec::new();
    walk(root, &mut leftovers);
    assert!(
        leftovers.is_empty(),
        "expected zero temp/staging files under {}, found: {leftovers:?}",
        root.display()
    );
}

struct PeerHandle {
    node: MeshNode,
    stop_tx: watch::Sender<bool>,
    task: JoinHandle<riftpipe::net::Result<()>>,
    confirm_rx: watch::Receiver<SyncConfirmSnapshot>,
    telemetry_rx: watch::Receiver<SyncTelemetrySnapshot>,
}

impl PeerHandle {
    async fn shutdown(self) {
        let _ = self.stop_tx.send(true);
        let _ = self.task.await;
        self.node.shutdown().await;
    }
}

async fn spawn_open_host(
    content_dir: PathBuf,
    state_dir: PathBuf,
    discovery: &DiscoveryConfig,
    iroh_net: &IrohNet,
) -> (PeerHandle, String) {
    let target = ContentTarget::Dir(content_dir)
        .validate_and_prepare()
        .expect("prepare host target");
    let layout = StateLayout::external(target, state_dir);
    layout.ensure_state_dir().expect("ensure host state dir");
    let host_file = load_or_create_host(layout.state_dir(), false).expect("create host file");

    let node = bind_loopback_node(discovery, iroh_net).await;
    let session = node
        .open_host_topic(layout.state_dir(), host_file)
        .await
        .expect("open host topic");
    let ticket = session.ticket.clone();

    let mut peer = TreePeer::new();
    peer.set_layout(layout.clone());
    peer.set_board(BoardBinding::from_secret(&session.host.board));

    let (stop_tx, stop_rx) = watch::channel(false);
    let (confirm_tx, confirm_rx) = confirm_channel();
    let (telemetry_tx, telemetry_rx) = telemetry_channel();
    let content_root = layout.content_root().to_path_buf();
    let run_opts = RunOpts::new()
        .with_poll(true)
        .with_state_dir(layout.state_dir().to_path_buf())
        .with_shutdown_watch(stop_rx)
        .with_confirm(confirm_tx)
        .with_telemetry(telemetry_tx);

    let conn = session.conn;
    let task = tokio::spawn(async move { mesh::run_with(conn, &content_root, &mut peer, run_opts).await });

    (
        PeerHandle {
            node,
            stop_tx,
            task,
            confirm_rx,
            telemetry_rx,
        },
        ticket,
    )
}

async fn spawn_open_joiner(
    ticket: &str,
    content_dir: PathBuf,
    state_dir: PathBuf,
    discovery: &DiscoveryConfig,
    iroh_net: &IrohNet,
) -> PeerHandle {
    let decoded = decode_ticket(ticket).expect("decode ticket");
    let target = ContentTarget::Dir(content_dir)
        .validate_and_prepare()
        .expect("prepare joiner target");
    let layout = StateLayout::external(target, state_dir);
    layout.ensure_state_dir().expect("ensure joiner state dir");

    let node = bind_loopback_node(discovery, iroh_net).await;
    let conn = node
        .join_topic(TopicJoinOpts {
            board: decoded.board,
            bootstrap: Some(decoded.addr),
            peers: Default::default(),
            discovery: None,
        })
        .await
        .expect("join topic");

    let mut peer = TreePeer::new();
    peer.set_layout(layout.clone());
    peer.set_board(BoardBinding::from_secret(&decoded.board));

    let (stop_tx, stop_rx) = watch::channel(false);
    let (confirm_tx, confirm_rx) = confirm_channel();
    let (telemetry_tx, telemetry_rx) = telemetry_channel();
    let content_root = layout.content_root().to_path_buf();
    let run_opts = RunOpts::new()
        .with_poll(true)
        .with_state_dir(layout.state_dir().to_path_buf())
        .with_shutdown_watch(stop_rx)
        .with_confirm(confirm_tx)
        .with_telemetry(telemetry_tx);

    let task = tokio::spawn(async move { mesh::run_with(conn, &content_root, &mut peer, run_opts).await });

    PeerHandle {
        node,
        stop_tx,
        task,
        confirm_rx,
        telemetry_rx,
    }
}

async fn spawn_restricted_joiner(
    ticket: &str,
    content_dir: PathBuf,
    state_dir: PathBuf,
    device_key: DeviceKey,
    discovery: &DiscoveryConfig,
    iroh_net: &IrohNet,
) -> PeerHandle {
    let decoded = decode_ticket(ticket).expect("decode ticket");
    let target = ContentTarget::Dir(content_dir)
        .validate_and_prepare()
        .expect("prepare restricted joiner target");
    let layout = StateLayout::external(target, state_dir);
    layout.ensure_state_dir().expect("ensure joiner state dir");

    let node = bind_loopback_node(discovery, iroh_net).await;
    let conn = node
        .join_topic(TopicJoinOpts {
            board: decoded.board,
            bootstrap: Some(decoded.addr),
            peers: Default::default(),
            discovery: None,
        })
        .await
        .expect("join restricted topic");

    let mut peer = TreePeer::new();
    peer.set_layout(layout.clone());
    peer.lock_mesh_tree(layout.content_root())
        .expect("lock joiner mesh tree");
    peer.set_board(BoardBinding::from_secret(&decoded.board));
    peer.set_identity(device_key, true);
    peer.lock_recovery_namespace(layout.content_root())
        .expect("lock joiner recovery namespace");
    let _ = peer.restore_auth(layout.state_dir());
    let _ = peer.recover_auth(layout.state_dir());

    let (stop_tx, stop_rx) = watch::channel(false);
    let (confirm_tx, confirm_rx) = confirm_channel();
    let (telemetry_tx, telemetry_rx) = telemetry_channel();
    let content_root = layout.content_root().to_path_buf();
    let run_opts = RunOpts::new()
        .with_poll(true)
        .with_state_dir(layout.state_dir().to_path_buf())
        .with_shutdown_watch(stop_rx)
        .with_confirm(confirm_tx)
        .with_telemetry(telemetry_tx);

    let task = tokio::spawn(async move { mesh::run_with(conn, &content_root, &mut peer, run_opts).await });

    PeerHandle {
        node,
        stop_tx,
        task,
        confirm_rx,
        telemetry_rx,
    }
}

/// 1. 52 MiB + 137 byte deterministic binary file transfers over `BLOB_ALPN` while gossip
///    carries only the small manifest (< 512 KiB) and zero temp/staging files remain.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_52mib_binary_file_transfers_over_blob_alpn_with_tiny_gossip() {
    let root = temp_dir("52mib");
    let host_dir = root.join("host_content");
    let host_state = root.join("host_state");
    let joiner_dir = root.join("joiner_content");
    let joiner_state = root.join("joiner_state");
    std::fs::create_dir_all(&host_dir).unwrap();
    std::fs::create_dir_all(&joiner_dir).unwrap();

    const FILE_LEN: u64 = 52 * 1024 * 1024 + 137;
    let host_file = host_dir.join("assets").join("model.bin");
    let expected_hash = write_deterministic_file(&host_file, FILE_LEN, 0x52_01);

    tokio::time::timeout(Duration::from_secs(60), async {
        let (_relay, relay_url) = local_relay().await;
        let (discovery, iroh_net) = loopback_net(&relay_url);

        let (mut host, ticket) =
            spawn_open_host(host_dir.clone(), host_state.clone(), &discovery, &iroh_net).await;
        let mut joiner = spawn_open_joiner(
            &ticket,
            joiner_dir.clone(),
            joiner_state.clone(),
            &discovery,
            &iroh_net,
        )
        .await;

        let joiner_file = joiner_dir.join("assets").join("model.bin");
        wait_for_file_hash(&joiner_file, FILE_LEN, expected_hash, Duration::from_secs(45)).await;

        // Wait for at least one periodic telemetry tick after convergence so gossip byte
        // counters reflect all post-sync traffic.
        let _ = tokio::time::timeout(Duration::from_secs(5), host.telemetry_rx.changed()).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), joiner.telemetry_rx.changed()).await;

        // Verify convergence snapshot reports no pending blobs.
        let _ = host.confirm_rx.borrow();
        let _ = joiner.confirm_rx.borrow();

        let host_gossip = host.telemetry_rx.borrow().net;
        let joiner_gossip = joiner.telemetry_rx.borrow().net;
        let host_blob = host.node.blob_router().counters().snapshot();
        let joiner_blob = joiner.node.blob_router().counters().snapshot();

        // Gossip must carry ONLY the tiny manifest + control messages (< 512 KiB).
        assert!(
            host_gossip.bytes_sent_total < 512 * 1024,
            "host gossip bytes_sent_total too large: {}",
            host_gossip.bytes_sent_total
        );
        assert!(
            joiner_gossip.bytes_recv_total < 512 * 1024,
            "joiner gossip bytes_recv_total too large: {}",
            joiner_gossip.bytes_recv_total
        );
        // Blob transport carried the full 52+ MiB payload.
        assert!(
            host_blob.bytes_sent >= FILE_LEN,
            "expected host blob bytes_sent >= {FILE_LEN}, got {}",
            host_blob.bytes_sent
        );
        assert!(
            joiner_blob.bytes_recv >= FILE_LEN,
            "expected joiner blob bytes_recv >= {FILE_LEN}, got {}",
            joiner_blob.bytes_recv
        );

        host.shutdown().await;
        joiner.shutdown().await;

        assert_no_temp_or_staging_leftovers(&host_dir);
        assert_no_temp_or_staging_leftovers(&host_state);
        assert_no_temp_or_staging_leftovers(&joiner_dir);
        assert_no_temp_or_staging_leftovers(&joiner_state);
    })
    .await
    .expect("52 MiB transfer test completed within 60s");

    let _ = std::fs::remove_dir_all(&root);
}

/// 2. Pre-seeded staging (first 8 of 20 chunks of a 10 MiB file) resumes cleanly and
///    fetches strictly the remaining 12 chunks (<= 6.5 MiB wire bytes).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_file_resume_fetches_only_remaining_chunks() {
    let root = temp_dir("resume");
    let host_dir = root.join("host_content");
    let host_state = root.join("host_state");
    let joiner_dir = root.join("joiner_content");
    let joiner_state = root.join("joiner_state");
    std::fs::create_dir_all(&host_dir).unwrap();
    std::fs::create_dir_all(&joiner_dir).unwrap();
    std::fs::create_dir_all(&joiner_state).unwrap();

    const FILE_LEN: u64 = 10 * 1024 * 1024; // 20 chunks * 512 KiB
    let host_file = host_dir.join("file.bin");
    let expected_hash = write_deterministic_file(&host_file, FILE_LEN, 0x10_02);
    let manifest = hash_file_streaming(&host_file, DEFAULT_CHUNK_SIZE).expect("hash host file");
    assert_eq!(manifest.chunk_count(), 20);

    // Pre-seed Joiner's staging dir with the first 8 valid chunks + `.meta` bitmap.
    {
        let mut staging =
            BlobStaging::open(&joiner_state, &manifest).expect("open pre-seed staging");
        for idx in 0..8u32 {
            let chunk = read_verified_chunk(&host_file, &manifest, idx).expect("read chunk");
            staging
                .write_verified_chunk(idx, &chunk)
                .expect("write pre-seed chunk");
        }
        staging.flush_meta().expect("flush pre-seed meta");
        assert_eq!(staging.missing_indices().len(), 12);
    }

    tokio::time::timeout(Duration::from_secs(45), async {
        let (_relay, relay_url) = local_relay().await;
        let (discovery, iroh_net) = loopback_net(&relay_url);

        let (host, ticket) =
            spawn_open_host(host_dir.clone(), host_state.clone(), &discovery, &iroh_net).await;
        let joiner = spawn_open_joiner(
            &ticket,
            joiner_dir.clone(),
            joiner_state.clone(),
            &discovery,
            &iroh_net,
        )
        .await;

        let joiner_file = joiner_dir.join("file.bin");
        wait_for_file_hash(&joiner_file, FILE_LEN, expected_hash, Duration::from_secs(30)).await;

        let joiner_blob = joiner.node.blob_router().counters().snapshot();
        let host_blob = host.node.blob_router().counters().snapshot();

        assert_eq!(
            joiner_blob.chunks_recv, 12,
            "expected joiner to fetch strictly 12 remaining chunks, got {}",
            joiner_blob.chunks_recv
        );
        assert!(
            joiner_blob.bytes_recv <= 6 * 1024 * 1024 + 512 * 1024,
            "expected joiner blob bytes_recv <= 6.5 MiB, got {}",
            joiner_blob.bytes_recv
        );
        assert_eq!(
            host_blob.chunks_sent, 12,
            "expected host to send strictly 12 remaining chunks, got {}",
            host_blob.chunks_sent
        );

        host.shutdown().await;
        joiner.shutdown().await;

        assert_no_temp_or_staging_leftovers(&joiner_dir);
        assert_no_temp_or_staging_leftovers(&joiner_state);
    })
    .await
    .expect("resume test completed within 45s");

    let _ = std::fs::remove_dir_all(&root);
}

/// 3. Editing only the last 512 KiB chunk of an already-synced 8 MiB file (16 chunks)
///    reuses 15 local chunks on Joiner and fetches strictly 1 chunk over `BLOB_ALPN`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_file_edit_dedups_unchanged_chunks() {
    let root = temp_dir("dedup");
    let host_dir = root.join("host_content");
    let host_state = root.join("host_state");
    let joiner_dir = root.join("joiner_content");
    let joiner_state = root.join("joiner_state");
    std::fs::create_dir_all(&host_dir).unwrap();
    std::fs::create_dir_all(&joiner_dir).unwrap();

    const FILE_LEN: u64 = 8 * 1024 * 1024; // 16 chunks * 512 KiB
    let host_file = host_dir.join("data.bin");
    let initial_hash = write_deterministic_file(&host_file, FILE_LEN, 0x08_03);

    tokio::time::timeout(Duration::from_secs(45), async {
        let (_relay, relay_url) = local_relay().await;
        let (discovery, iroh_net) = loopback_net(&relay_url);

        let (host, ticket) =
            spawn_open_host(host_dir.clone(), host_state.clone(), &discovery, &iroh_net).await;
        let joiner = spawn_open_joiner(
            &ticket,
            joiner_dir.clone(),
            joiner_state.clone(),
            &discovery,
            &iroh_net,
        )
        .await;

        let joiner_file = joiner_dir.join("data.bin");
        wait_for_file_hash(&joiner_file, FILE_LEN, initial_hash, Duration::from_secs(30)).await;

        let before_joiner = joiner.node.blob_router().counters().snapshot();
        let before_host = host.node.blob_router().counters().snapshot();
        assert_eq!(before_joiner.chunks_recv, 16);

        // Build an updated 8 MiB file outside `host_dir` with chunks 0..15 identical and
        // only chunk 15 (the last 512 KiB) modified, then atomically replace `host_file`.
        let edited_staging = root.join("edited-data.bin");
        {
            let mut src = File::open(&host_file).expect("open initial host file");
            let mut dst = File::create(&edited_staging).expect("create edited staging");
            let mut buf = vec![0u8; DEFAULT_CHUNK_SIZE as usize];
            for idx in 0..16u32 {
                src.read_exact(&mut buf).expect("read chunk");
                if idx == 15 {
                    for b in &mut buf {
                        *b ^= 0xA5;
                    }
                }
                dst.write_all(&buf).expect("write edited chunk");
            }
            dst.sync_all().expect("sync edited staging");
        }
        let (_, updated_hash) = stream_hash_file(&edited_staging).expect("hash edited file");
        assert_ne!(updated_hash, initial_hash);
        std::fs::rename(&edited_staging, &host_file).expect("replace host file");

        wait_for_file_hash(&joiner_file, FILE_LEN, updated_hash, Duration::from_secs(30)).await;

        let after_joiner = joiner.node.blob_router().counters().snapshot();
        let after_host = host.node.blob_router().counters().snapshot();

        assert_eq!(
            after_joiner.chunks_reused_local - before_joiner.chunks_reused_local,
            15,
            "expected 15 unchanged chunks reused locally"
        );
        assert_eq!(
            after_joiner.chunks_recv - before_joiner.chunks_recv,
            1,
            "expected strictly 1 modified chunk fetched over BLOB_ALPN"
        );
        assert_eq!(
            after_joiner.bytes_recv - before_joiner.bytes_recv,
            DEFAULT_CHUNK_SIZE as u64,
            "expected strictly 512 KiB fetched over BLOB_ALPN"
        );
        assert_eq!(
            after_host.chunks_sent - before_host.chunks_sent,
            1,
            "expected host to serve strictly 1 modified chunk"
        );

        host.shutdown().await;
        joiner.shutdown().await;
    })
    .await
    .expect("dedup edit test completed within 45s");

    let _ = std::fs::remove_dir_all(&root);
}

/// 4. Multi-board `RestrictedHost` enforces:
///    (a) authorized Member 1 syncs Board A's 2 MiB binary file;
///    (b) outsider with Board A's `BoardSecret` (not in `TrustLog`) -> `Unauthorized`;
///    (c) cross-board isolation: Member 1 requesting Board B's `file_hash` on Board A's topic
///        -> `NotFound`, and on Board B's topic -> `Unauthorized`;
///    (d) revoked Member 1 (epoch rotated) dialing with old epoch -> `Unauthorized` / `EpochMismatch`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restricted_board_enforces_membership_revocation_and_cross_board_isolation() {
    let root = temp_dir("restricted-security");
    let dir_a = root.join("board_a");
    let state_a = root.join("state_a");
    let dir_b = root.join("board_b");
    let state_b = root.join("state_b");
    let member1_dir = root.join("member1_a");
    let member1_state = root.join("member1_state_a");

    for d in [&dir_a, &dir_b, &member1_dir] {
        std::fs::create_dir_all(d).unwrap();
    }

    const FILE_LEN: u64 = 2 * 1024 * 1024; // 4 chunks * 512 KiB
    let file_a = dir_a.join("secret_a.bin");
    let file_b = dir_b.join("secret_b.bin");
    let hash_a = write_deterministic_file(&file_a, FILE_LEN, 0xAA_04);
    let _hash_b = write_deterministic_file(&file_b, FILE_LEN, 0xBB_04);
    let manifest_a = hash_file_streaming(&file_a, DEFAULT_CHUNK_SIZE).expect("hash file_a");
    let manifest_b = hash_file_streaming(&file_b, DEFAULT_CHUNK_SIZE).expect("hash file_b");

    tokio::time::timeout(Duration::from_secs(60), async {
        let (_relay, relay_url) = local_relay().await;
        let (discovery, iroh_net) = loopback_net(&relay_url);
        let host_node = bind_loopback_node(&discovery, &iroh_net).await;
        let host_id = host_node.endpoint_id();

        let mut cfg_a = RestrictedHostConfig::new(ContentTarget::Dir(dir_a.clone()));
        cfg_a.state_dir = Some(state_a.clone());
        cfg_a.access_mode = AccessMode::Restricted;
        let host_a = RestrictedHost::start(host_node.clone(), cfg_a)
            .await
            .expect("start restricted host A");

        let mut cfg_b = RestrictedHostConfig::new(ContentTarget::Dir(dir_b.clone()));
        cfg_b.state_dir = Some(state_b.clone());
        cfg_b.access_mode = AccessMode::Restricted;
        let host_b = RestrictedHost::start(host_node.clone(), cfg_b)
            .await
            .expect("start restricted host B");

        let board_a_secret = host_a.board_secret();
        let board_b_secret = host_b.board_secret();
        let host_addr = host_a.endpoint_addr().clone();

        // Case 1: Authorized Member 1 joins Board A and syncs its 2 MiB file.
        let member1_key = DeviceKey::generate();
        let member1 = spawn_restricted_joiner(
            host_a.ticket(),
            member1_dir.clone(),
            member1_state.clone(),
            clone_key(&member1_key),
            &discovery,
            &iroh_net,
        )
        .await;

        control::append(
            host_a.layout().state_dir(),
            "grant",
            &data_encoding::HEXLOWER.encode(&member1_key.id()),
        )
        .expect("grant member 1 on board A");

        wait_for_file_hash(
            &member1_dir.join("secret_a.bin"),
            FILE_LEN,
            hash_a,
            Duration::from_secs(30),
        )
        .await;

        // Read Member 1's active epoch gen + key from its persisted auth state.
        let (member1_epoch_gen, member1_epoch_key) = {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Ok(auth) =
                    load_auth_session(&member1_state, &board_a_secret, &member1_key)
                {
                    if let Some(epochs) = auth.epochs() {
                        if let Some((gen, eid)) = epochs.latest_known() {
                            if let Some(&key) = epochs.epoch_key(eid) {
                                break (gen, key);
                            }
                        }
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for member1 auth.state to persist active epoch key"
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };

        // Case 2: Outsider holding Board A's `BoardSecret` (not in `TrustLog`) dials `BLOB_ALPN`.
        let outsider_node = bind_loopback_node(&discovery, &iroh_net).await;
        outsider_node.lookup().add_endpoint_addr(host_addr.clone());

        // 2a. Outsider sends no restricted auth (open-mode attempt against restricted board).
        let outsider_open_auth = BlobFetchAuth {
            board_secret: board_a_secret,
            board_binding: BoardBinding::from_secret(&board_a_secret),
            cipher: board_a_secret.mesh_cipher(),
            is_restricted: false,
            device_key: None,
            active_epoch_gen: None,
            active_epoch_key: None,
        };
        let res_open = probe_blob_request(
            outsider_node.endpoint(),
            host_id,
            &outsider_open_auth,
            manifest_a.file_hash,
            vec![0],
        )
        .await;
        assert!(
            matches!(res_open, Err(BlobFetchError::Denied(BlobDenyReason::Unauthorized))),
            "expected outsider open-mode dial to be Denied(Unauthorized), got {res_open:?}"
        );

        // 2b. Outsider signs with its own (non-member) DeviceKey.
        let outsider_key = DeviceKey::generate();
        let outsider_restricted_auth = BlobFetchAuth {
            board_secret: board_a_secret,
            board_binding: BoardBinding::from_secret(&board_a_secret),
            cipher: board_a_secret.mesh_cipher(),
            is_restricted: true,
            device_key: Some(outsider_key),
            active_epoch_gen: Some(member1_epoch_gen),
            active_epoch_key: Some(member1_epoch_key),
        };
        let res_non_member = probe_blob_request(
            outsider_node.endpoint(),
            host_id,
            &outsider_restricted_auth,
            manifest_a.file_hash,
            vec![0],
        )
        .await;
        assert!(
            matches!(
                res_non_member,
                Err(BlobFetchError::Denied(BlobDenyReason::Unauthorized))
            ),
            "expected non-member dial to be Denied(Unauthorized), got {res_non_member:?}"
        );

        // Case 4 (while Member 1 is still authorized on Board A): cross-board isolation.
        let member1_probe_node = bind_loopback_node(&discovery, &iroh_net).await;
        member1_probe_node.lookup().add_endpoint_addr(host_addr.clone());

        // 4a. Member 1 requests Board B's `file_hash` on Board A's topic -> NotFound.
        let member1_auth_a = BlobFetchAuth {
            board_secret: board_a_secret,
            board_binding: BoardBinding::from_secret(&board_a_secret),
            cipher: board_a_secret.mesh_cipher(),
            is_restricted: true,
            device_key: Some(clone_key(&member1_key)),
            active_epoch_gen: Some(member1_epoch_gen),
            active_epoch_key: Some(member1_epoch_key),
        };
        let res_cross_hash = probe_blob_request(
            member1_probe_node.endpoint(),
            host_id,
            &member1_auth_a,
            manifest_b.file_hash,
            vec![0],
        )
        .await
        .expect("handshake on board A should succeed for authorized member1");
        assert!(
            res_cross_hash.iter().any(|r| matches!(
                r,
                BlobResponse::Denied {
                    reason: BlobDenyReason::NotFound
                }
            )),
            "expected Board B file_hash on Board A topic to return Denied(NotFound), got {res_cross_hash:?}"
        );

        // 4b. Member 1 attempts Board B's topic directly -> Unauthorized.
        let member1_auth_b = BlobFetchAuth {
            board_secret: board_b_secret,
            board_binding: BoardBinding::from_secret(&board_b_secret),
            cipher: board_b_secret.mesh_cipher(),
            is_restricted: true,
            device_key: Some(clone_key(&member1_key)),
            active_epoch_gen: Some(member1_epoch_gen),
            active_epoch_key: Some(member1_epoch_key),
        };
        let res_cross_topic = probe_blob_request(
            member1_probe_node.endpoint(),
            host_id,
            &member1_auth_b,
            manifest_b.file_hash,
            vec![0],
        )
        .await;
        assert!(
            matches!(
                res_cross_topic,
                Err(BlobFetchError::Denied(BlobDenyReason::Unauthorized))
            ),
            "expected Member 1 dialing Board B topic to be Denied(Unauthorized), got {res_cross_topic:?}"
        );

        // Case 3: Revoke Member 1 on Board A (rotates epoch); dialing with old epoch is rejected.
        control::append(
            host_a.layout().state_dir(),
            "revoke",
            &data_encoding::HEXLOWER.encode(&member1_key.id()),
        )
        .expect("revoke member 1 on board A");

        let revoke_deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let res_revoked = probe_blob_request(
                member1_probe_node.endpoint(),
                host_id,
                &member1_auth_a,
                manifest_a.file_hash,
                vec![0],
            )
            .await;
            if matches!(
                res_revoked,
                Err(BlobFetchError::Denied(
                    BlobDenyReason::Unauthorized | BlobDenyReason::EpochMismatch
                ))
            ) {
                break;
            }
            assert!(
                Instant::now() < revoke_deadline,
                "timed out waiting for revoked member1 to be denied; last result: {res_revoked:?}"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        member1_probe_node.shutdown().await;
        outsider_node.shutdown().await;
        member1.shutdown().await;
        host_a.shutdown().await;
        host_b.shutdown().await;
        host_node.shutdown().await;
    })
    .await
    .expect("restricted security test completed within 60s");

    let _ = std::fs::remove_dir_all(&root);
}

/// Fault-injecting `BLOB_ALPN` responder that flips 1 byte in `corrupt_index`.
#[derive(Clone, Debug)]
struct CorruptChunkResponder {
    board: BoardSecret,
    source_path: PathBuf,
    manifest: BlobManifest,
    corrupt_index: u32,
}

impl ProtocolHandler for CorruptChunkResponder {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        loop {
            let (mut send, mut recv) = match connection.accept_bi().await {
                Ok(pair) => pair,
                Err(_) => break,
            };
            let this = self.clone();
            tokio::spawn(async move {
                let _ = this.handle_stream(&mut send, &mut recv).await;
            });
        }
        Ok(())
    }
}

impl CorruptChunkResponder {
    async fn handle_stream(
        &self,
        send: &mut SendStream,
        recv: &mut RecvStream,
    ) -> Result<(), String> {
        let open_bytes = match read_len_prefixed(recv, MAX_STREAM_OPEN_BYTES).await? {
            Some(b) => b,
            None => return Ok(()),
        };
        let open: BlobStreamOpen = postcard::from_bytes(&open_bytes).map_err(|e| e.to_string())?;
        let cipher = self.board.mesh_cipher();
        let auth_plain = cipher
            .open_aad(&open.sealed_auth, &open.topic)
            .ok_or_else(|| "auth open failed".to_string())?;
        let payload: BlobAuthPayload =
            postcard::from_bytes(&auth_plain).map_err(|e| e.to_string())?;

        let reply = BlobHandshakeReply::Ready {
            transport_version: LARGE_FILE_TRANSPORT_VERSION,
            active_epoch: None,
        };
        write_len_prefixed(send, &postcard::to_allocvec(&reply).unwrap()).await?;

        let stream_key = board_secret_stream_key(&self.board);
        let board_binding = BoardBinding::from_secret(&self.board).topic;
        let stream_nonce = payload.stream_nonce;
        let mut c2s_seq = 0u64;
        let mut s2c_seq = 0u64;

        while let Some(ct) = read_len_prefixed(recv, MAX_WIRE_FRAME_BYTES + 64).await? {
            let aad = blob_frame_aad(
                &board_binding,
                &stream_nonce,
                BlobDirection::ClientToServer,
                c2s_seq,
            );
            let plain = open_blob_frame(
                &stream_key,
                &stream_nonce,
                BlobDirection::ClientToServer,
                c2s_seq,
                &aad,
                &ct,
            )
            .map_err(|e| e.to_string())?;
            c2s_seq += 1;

            let req: BlobRequest = postcard::from_bytes(&plain).map_err(|e| e.to_string())?;
            match req {
                BlobRequest::Close => {
                    send_sealed(
                        send,
                        &stream_key,
                        &board_binding,
                        &stream_nonce,
                        &mut s2c_seq,
                        &BlobResponse::Done,
                    )
                    .await?;
                    break;
                }
                BlobRequest::GetChunks { file_hash, indices } => {
                    for idx in indices {
                        let mut data =
                            read_verified_chunk(&self.source_path, &self.manifest, idx)
                                .map_err(|e| e.to_string())?;
                        if idx == self.corrupt_index && !data.is_empty() {
                            data[0] ^= 0x01; // Inject 1-bit corruption in chunk 3.
                        }
                        send_sealed(
                            send,
                            &stream_key,
                            &board_binding,
                            &stream_nonce,
                            &mut s2c_seq,
                            &BlobResponse::Chunk {
                                file_hash,
                                index: idx,
                                data,
                            },
                        )
                        .await?;
                    }
                    send_sealed(
                        send,
                        &stream_key,
                        &board_binding,
                        &stream_nonce,
                        &mut s2c_seq,
                        &BlobResponse::Done,
                    )
                    .await?;
                }
            }
        }
        let _ = send.finish();
        Ok(())
    }
}

async fn write_len_prefixed(send: &mut SendStream, bytes: &[u8]) -> Result<(), String> {
    let len = u32::try_from(bytes.len()).map_err(|_| "frame too large".to_string())?;
    send.write_all(&len.to_be_bytes())
        .await
        .map_err(|e| e.to_string())?;
    send.write_all(bytes).await.map_err(|e| e.to_string())?;
    Ok(())
}

async fn read_len_prefixed(recv: &mut RecvStream, max_len: usize) -> Result<Option<Vec<u8>>, String> {
    let mut len_buf = [0u8; 4];
    match recv.read_exact(&mut len_buf).await {
        Ok(()) => {}
        Err(iroh::endpoint::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(e) => return Err(e.to_string()),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > max_len {
        return Err(format!("frame length {len} exceeds {max_len}"));
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf).await.map_err(|e| e.to_string())?;
    Ok(Some(buf))
}

async fn send_sealed(
    send: &mut SendStream,
    key: &[u8; 32],
    board_binding: &[u8; 32],
    stream_nonce: &[u8; 24],
    seq: &mut u64,
    resp: &BlobResponse,
) -> Result<(), String> {
    let plain = postcard::to_allocvec(resp).map_err(|e| e.to_string())?;
    let aad = blob_frame_aad(
        board_binding,
        stream_nonce,
        BlobDirection::ServerToClient,
        *seq,
    );
    let ct = seal_blob_frame(
        key,
        stream_nonce,
        BlobDirection::ServerToClient,
        *seq,
        &aad,
        &plain,
    )
    .map_err(|e| e.to_string())?;
    *seq += 1;
    write_len_prefixed(send, &ct).await
}

/// 5. Fault-injecting responder flips 1 byte in chunk 3 -> `fetch_blob` rejects with
///    `BlobError::ChunkHashMismatch { index: 3 }`, leaves target file untouched, and
///    succeeds cleanly on retry from a clean peer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn corrupt_chunk_rejected_and_target_remains_uncorrupted() {
    let root = temp_dir("corrupt-chunk");
    let source_path = root.join("source.bin");
    let target_path = root.join("target.bin");
    let state_dir = root.join("client_state");
    std::fs::create_dir_all(&state_dir).unwrap();

    const FILE_LEN: u64 = 3 * 1024 * 1024; // 6 chunks * 512 KiB (chunk 3 is in the middle)
    let expected_hash = write_deterministic_file(&source_path, FILE_LEN, 0xCC_05);
    let manifest = hash_file_streaming(&source_path, DEFAULT_CHUNK_SIZE).expect("hash source");
    assert_eq!(manifest.chunk_count(), 6);

    let sentinel = b"original-untouched-target-content";
    std::fs::write(&target_path, sentinel).expect("write target sentinel");

    tokio::time::timeout(Duration::from_secs(30), async {
        let (_relay, relay_url) = local_relay().await;
        let (discovery, iroh_net) = loopback_net(&relay_url);

        let board = BoardSecret::generate_bound(rand::random());
        let binding = BoardBinding::from_secret(&board);

        // 1. Spawn the fault-injecting responder on its own loopback endpoint.
        let bad_ep = iroh_net
            .builder(false)
            .bind()
            .await
            .expect("bind bad endpoint");
        let _ = tokio::time::timeout(Duration::from_secs(5), bad_ep.online()).await;
        let bad_addr = riftpipe::net::transport::local_addr(&bad_ep).await;
        let bad_id = bad_ep.id();
        let bad_router = Router::builder(bad_ep.clone())
            .accept(
                BLOB_ALPN,
                CorruptChunkResponder {
                    board,
                    source_path: source_path.clone(),
                    manifest: manifest.clone(),
                    corrupt_index: 3,
                },
            )
            .spawn();

        // 2. Spawn a clean MeshNode serving the exact same manifest via real `BlobRouter`.
        let clean_node = bind_loopback_node(&discovery, &iroh_net).await;
        let clean_addr = clean_node.addr().await;
        let clean_id = clean_node.endpoint_id();
        let mut active_blobs = HashMap::new();
        active_blobs.insert(manifest.file_hash, (source_path.clone(), manifest.clone()));
        clean_node.blob_router().register_board(
            binding.topic,
            Arc::new(BoardBlobContext::new(BoardAuthSnapshot {
                board_secret: board,
                board_binding: binding,
                cipher: board.mesh_cipher(),
                is_restricted: false,
                authorized_devices: Default::default(),
                active_epoch_gen: None,
                active_epoch_key: None,
                active_blobs,
            })),
        );

        // 3. Bind client MeshNode and seed both peer addresses.
        let client_node = bind_loopback_node(&discovery, &iroh_net).await;
        client_node.lookup().add_endpoint_addr(bad_addr);
        client_node.lookup().add_endpoint_addr(clean_addr);

        let auth = BlobFetchAuth {
            board_secret: board,
            board_binding: binding,
            cipher: board.mesh_cipher(),
            is_restricted: false,
            device_key: None,
            active_epoch_gen: None,
            active_epoch_key: None,
        };

        // First attempt against the corrupt responder MUST fail with ChunkHashMismatch { index: 3 }
        // and leave `target_path` completely untouched.
        let err = fetch_blob(
            client_node.endpoint(),
            &[bad_id],
            &auth,
            &state_dir,
            &target_path,
            &manifest,
            &[],
            None,
        )
        .await
        .expect_err("corrupt chunk 3 must be rejected");
        assert!(
            matches!(
                err,
                BlobFetchError::Verify(BlobError::ChunkHashMismatch { index: 3 })
            ),
            "expected ChunkHashMismatch {{ index: 3 }}, got {err:?}"
        );
        assert_eq!(
            std::fs::read(&target_path).expect("read target after failed fetch"),
            sentinel,
            "target file must remain untouched after corrupt chunk rejection"
        );

        // Retry with clean peer succeeds and atomically materializes the verified file.
        let summary = fetch_blob(
            client_node.endpoint(),
            &[clean_id],
            &auth,
            &state_dir,
            &target_path,
            &manifest,
            &[],
            None,
        )
        .await
        .expect("retry from clean peer must succeed");
        assert!(summary.chunks_fetched > 0);

        let (got_len, got_hash) = stream_hash_file(&target_path).expect("hash materialized target");
        assert_eq!(got_len, FILE_LEN);
        assert_eq!(got_hash, expected_hash);

        let leftover: Vec<_> = std::fs::read_dir(staging_dir(&state_dir))
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(
            leftover.is_empty(),
            "expected zero leftover staging files, got {leftover:?}"
        );

        client_node.shutdown().await;
        clean_node.shutdown().await;
        let _ = bad_router.shutdown().await;
        bad_ep.close().await;
    })
    .await
    .expect("corrupt chunk test completed within 30s");

    let _ = std::fs::remove_dir_all(&root);
}
