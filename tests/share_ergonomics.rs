//! Hermetic end-to-end tests for Share 4 ergonomics:
//! - Mixed tree + 10 MiB large-file `BLOB_ALPN` sync
//! - `.riftpipeignore`, built-in default ignores, and `--exclude` filtering
//! - Live `SyncProgressSnapshot` in-flight chunk reporting and peer `ConnKind`
//! - `--once`-style convergence via `wait_converged` and clean shutdown
//!
//! Runs exclusively against an in-process loopback `iroh_relay::server::Server`
//! with external discovery disabled — compatible with `HAL_NETWORK=none`.

use std::fs::File;
use std::io::{Read, Write};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use iroh::RelayUrl;
use iroh_relay::server::{RelayConfig, Server, ServerConfig};
use riftpipe::net::rendezvous::DiscoveryConfig;
use riftpipe::net::transport::IrohNet;
use riftpipe::sync::layout::{ContentTarget, StateLayout};
use riftpipe::sync::mesh::{
    self, confirm_channel, decode_ticket, load_or_create_host, progress_channel, RunOpts,
};
use riftpipe::sync::mesh_node::{MeshNode, MeshNodeConfig, TopicJoinOpts};
use riftpipe::sync::tree::filter::load_path_filter;
use riftpipe::sync::tree::TreePeer;
use riftpipe::sync::{wait_converged, ConvergeOpts};
use riftpipe_core::network::rendezvous::DiscoveryMode;
use riftpipe_core::security::identity::BoardBinding;
use riftpipe_core::sync::blob::DEFAULT_CHUNK_SIZE;
use riftpipe_core::sync::filter::PathFilterConfig;
use riftpipe_core::sync::progress::TransferDirection;
use riftpipe_core::sync::telemetry::ConnKind;
use tokio::sync::{oneshot, watch};

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "riftpipe-share-ergonomics-{label}-{}-{}",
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
        file.write_all(&buf[..take]).expect("write chunk");
        hasher.update(&buf[..take]);
        remaining -= take as u64;
    }
    file.flush().expect("flush file");
    *hasher.finalize().as_bytes()
}

fn stream_hash_file(path: &Path) -> std::io::Result<(u64, [u8; 32])> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 128 * 1024];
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

#[tokio::test]
async fn once_join_syncs_mixed_tree_and_large_file_respects_ignores_and_exits() {
    let root = temp_dir("once-mixed");
    let host_content = root.join("host");
    let host_state = root.join("host-state");
    let joiner_content = root.join("joiner");
    let joiner_state = root.join("joiner-state");
    std::fs::create_dir_all(&host_content).unwrap();
    std::fs::create_dir_all(&joiner_content).unwrap();

    // Populate host folder with mixed synced + ignored/excluded files.
    let readme_body = "# Riftpipe Share 4\n\nMixed tree + large binary + filters.\n";
    let row_body = "status = \"in_progress\"\ntitle = \"Ship Share 4\"\n";
    std::fs::write(host_content.join("README.md"), readme_body).unwrap();
    std::fs::create_dir_all(host_content.join("tickets/tk_1")).unwrap();
    std::fs::write(host_content.join("tickets/tk_1/row.toml"), row_body).unwrap();

    let archive_len: u64 = 10 * 1024 * 1024; // 10 MiB = 20 * 512 KiB chunks
    let archive_hash = write_deterministic_file(
        &host_content.join("bin/archive.bin"),
        archive_len,
        0x5a17_0004,
    );

    // Ignored / excluded files that must NOT sync to joiner.
    std::fs::write(host_content.join(".riftpipeignore"), "*.tmp\n").unwrap();
    std::fs::write(host_content.join("scratch.tmp"), "temporary scratch").unwrap();
    std::fs::create_dir_all(host_content.join("node_modules/pkg")).unwrap();
    std::fs::write(
        host_content.join("node_modules/pkg/index.js"),
        "module.exports = 42;\n",
    )
    .unwrap();
    std::fs::write(host_content.join("extra.bak"), "backup data").unwrap();

    let filter_cfg = PathFilterConfig {
        no_default_ignore: false,
        ignore_file_rules: Vec::new(),
        exclude_patterns: vec!["*.bak".to_string()],
        include_patterns: Vec::new(),
    };

    tokio::time::timeout(Duration::from_secs(60), async {
        let (relay_server, relay_url) = local_relay().await;
        let (discovery, iroh_net) = loopback_net(&relay_url);

        // Start host.
        let host_target = ContentTarget::Dir(host_content.clone())
            .validate_and_prepare()
            .expect("prepare host target");
        let host_layout = StateLayout::external(host_target, host_state);
        host_layout.ensure_state_dir().expect("host state dir");
        let host_file = load_or_create_host(host_layout.state_dir(), false).expect("host file");
        let host_node = bind_loopback_node(&discovery, &iroh_net).await;
        let host_peer_id = *host_node.endpoint_id().as_bytes();
        let session = host_node
            .open_host_topic(host_layout.state_dir(), host_file)
            .await
            .expect("open host topic");
        let ticket = session.ticket.clone();

        let host_filter = load_path_filter(&host_content, &filter_cfg);
        let mut host_peer = TreePeer::new();
        host_peer.set_layout(host_layout.clone());
        host_peer.set_path_filter(host_filter.clone());
        host_peer.set_board(BoardBinding::from_secret(&session.host.board));

        let (host_stop_tx, host_stop_rx) = watch::channel(false);
        let host_run_opts = RunOpts::new()
            .with_poll(true)
            .with_state_dir(host_layout.state_dir().to_path_buf())
            .with_path_filter(host_filter)
            .with_shutdown_watch(host_stop_rx);
        let host_conn = session.conn;
        let host_root = host_content.clone();
        let host_task = tokio::spawn(async move {
            mesh::run_with(host_conn, &host_root, &mut host_peer, host_run_opts).await
        });

        // Start joiner mirroring `connect <ticket> <dir> --exclude '*.bak' --once`.
        let decoded = decode_ticket(&ticket).expect("decode ticket");
        let joiner_target = ContentTarget::Dir(joiner_content.clone())
            .validate_and_prepare()
            .expect("prepare joiner target");
        let joiner_layout = StateLayout::external(joiner_target, joiner_state);
        joiner_layout.ensure_state_dir().expect("joiner state dir");
        let joiner_node = bind_loopback_node(&discovery, &iroh_net).await;
        let joiner_conn = joiner_node
            .join_topic(TopicJoinOpts {
                board: decoded.board,
                bootstrap: Some(decoded.addr),
                peers: Default::default(),
                discovery: None,
            })
            .await
            .expect("join topic");

        let joiner_filter = load_path_filter(&joiner_content, &filter_cfg);
        let mut joiner_peer = TreePeer::new();
        joiner_peer.set_layout(joiner_layout.clone());
        joiner_peer.set_path_filter(joiner_filter.clone());
        joiner_peer.set_board(BoardBinding::from_secret(&decoded.board));

        let (confirm_tx, mut confirm_rx) = confirm_channel();
        let (progress_tx, mut progress_rx) = progress_channel();
        let (joiner_stop_tx, joiner_stop_rx) = oneshot::channel::<()>();

        // Observe live in-flight progress for bin/archive.bin during transfer.
        let mut observer_rx = progress_rx.clone();
        let observer_task = tokio::spawn(async move {
            let mut saw_in_flight = false;
            loop {
                let snap = observer_rx.borrow_and_update().clone();
                if let Some(entry) = snap.in_flight.iter().find(|f| f.path == "bin/archive.bin") {
                    if entry.direction == TransferDirection::Receiving
                        && ((entry.chunks_done > 0 && entry.chunks_done < entry.chunks_total)
                            || entry.chunks_total == 20)
                    {
                        saw_in_flight = true;
                    }
                }
                if observer_rx.changed().await.is_err() {
                    break;
                }
            }
            saw_in_flight
        });

        let joiner_run_opts = RunOpts::new()
            .with_poll(true)
            .with_state_dir(joiner_layout.state_dir().to_path_buf())
            .with_path_filter(joiner_filter)
            .with_confirm(confirm_tx)
            .with_progress(progress_tx)
            .with_shutdown(joiner_stop_rx);
        let joiner_root = joiner_content.clone();
        let joiner_task = tokio::spawn(async move {
            mesh::run_with(joiner_conn, &joiner_root, &mut joiner_peer, joiner_run_opts).await
        });

        // Wait for verified convergence, then trigger `--once` shutdown.
        let final_snap = wait_converged(
            &mut confirm_rx,
            &mut progress_rx,
            ConvergeOpts {
                min_peers: 1,
                quiet_window: Duration::from_millis(500),
                timeout: Some(Duration::from_secs(45)),
            },
        )
        .await
        .expect("joiner should converge within 45s");

        let _ = joiner_stop_tx.send(());
        joiner_task
            .await
            .expect("joiner task panicked")
            .expect("joiner exited with error");
        let saw_in_flight = observer_task.await.expect("observer task");

        // Assertions on final progress snapshot.
        assert!(final_snap.converged, "expected converged == true");
        assert!(
            final_snap.bytes_received >= archive_len,
            "expected bytes_received >= {archive_len}, got {}",
            final_snap.bytes_received
        );
        assert_eq!(final_snap.pending_inbound_blobs, 0);
        assert!(
            final_snap.in_flight.is_empty(),
            "expected empty in_flight, got {:?}",
            final_snap.in_flight
        );
        let host_prog = final_snap
            .peers
            .iter()
            .find(|p| p.peer_id == host_peer_id)
            .expect("expected host in final_snap.peers");
        assert_eq!(
            host_prog.conn_kind,
            ConnKind::Direct,
            "expected Direct loopback connection"
        );
        assert!(host_prog.in_sync, "expected host peer in_sync == true");
        assert!(
            saw_in_flight,
            "expected progress_rx to observe in_flight entry for bin/archive.bin during transfer"
        );

        // Assertions on joiner filesystem contents.
        assert_eq!(
            std::fs::read_to_string(joiner_content.join("README.md")).expect("read README.md"),
            readme_body
        );
        assert_eq!(
            std::fs::read_to_string(joiner_content.join("tickets/tk_1/row.toml"))
                .expect("read row.toml"),
            row_body
        );
        let (got_len, got_hash) =
            stream_hash_file(&joiner_content.join("bin/archive.bin")).expect("hash archive.bin");
        assert_eq!(got_len, archive_len);
        assert_eq!(got_hash, archive_hash);

        // Ignored and excluded files must NOT exist on joiner disk.
        assert!(
            !joiner_content.join("scratch.tmp").exists(),
            "scratch.tmp should be ignored via .riftpipeignore"
        );
        assert!(
            !joiner_content.join("node_modules").exists(),
            "node_modules/ should be ignored via default ignores"
        );
        assert!(
            !joiner_content.join("extra.bak").exists(),
            "extra.bak should be excluded via --exclude '*.bak'"
        );

        // Clean shutdown.
        let _ = host_stop_tx.send(true);
        let _ = host_task.await;
        joiner_node.shutdown().await;
        host_node.shutdown().await;
        let _ = relay_server.shutdown().await;
    })
    .await
    .expect("once_join_syncs_mixed_tree_and_large_file_respects_ignores_and_exits within 60s");

    let _ = std::fs::remove_dir_all(&root);
}
