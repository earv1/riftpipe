//! Hermetic end-to-end integration tests for `TelemetryProducer` (`docs/telemetry.md` §2.2, §2.3, §3).
//!
//! Uses an in-process plain-HTTP `iroh_relay::server::Server` and [`LocalPkarrRelay`] on
//! `127.0.0.1` so nothing leaves localhost.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::time::Duration;

use iroh::RelayUrl;
use iroh_relay::server::{RelayConfig, Server, ServerConfig};
use riftpipe::file_types::wal::segments::discover_wal_segments;
use riftpipe::net::pkarr_relay::LocalPkarrRelay;
use riftpipe::net::rendezvous::DiscoveryConfig;
use riftpipe::security::auth_store;
use riftpipe::security::secrets::SEALED_PREFIX;
use riftpipe::sync::checkpoint::{write_checkpoint, CommittedOffset, ConsumerCheckpoint};
use riftpipe::sync::mesh::{
    encode_ticket, load_or_create_host, open_host, run_with, telemetry_channel, RunOpts,
};
use riftpipe::sync::telemetry_producer::{
    configure_board_manifest, load_telemetry_ticket, remove_manifest, save_telemetry_ticket,
    telemetry_ticket_path, telemetry_tree_dir, verify_board_manifest, TelemetryProducer,
    TelemetryProducerConfig, TelemetryStopReason, VerifiedManifest,
    DEFAULT_TELEMETRY_CHECKPOINT_PATH,
};
use riftpipe::sync::tree::TreePeer;
use riftpipe_core::file_types::wal::{parse_lines, Replica};
use riftpipe_core::security::auth_session::{AuthConfig, AuthSession};
use riftpipe_core::security::crypto::BoardSecret;
use riftpipe_core::security::identity::{BoardBinding, DeviceKey, Role};
use riftpipe_core::sync::board_meta::topic_fingerprint;
use riftpipe_core::sync::telemetry::{SyncTelemetrySnapshot, TELEMETRY_SCHEMA_VERSION};
use riftpipe_core::sync::telemetry_manifest::{device_id_short, telemetry_wal_prefix};
use riftpipe_core::sync::SyncMode;
use tokio::sync::oneshot;

const BUDGET: Duration = Duration::from_secs(45);

fn clone_key(k: &DeviceKey) -> DeviceKey {
    DeviceKey::from_seed(&k.seed())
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

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "riftpipe-telemetry-e2e-{tag}-{}-{}",
        std::process::id(),
        rand::random::<u64>()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    std::fs::canonicalize(&dir).unwrap_or(dir)
}

fn init_main_board_with_admin(dir: &std::path::Path) -> (BoardSecret, DeviceKey, AuthSession) {
    let founder = DeviceKey::generate();
    let board = BoardSecret::generate_bound(founder.id());
    let mut auth = AuthSession::new(AuthConfig::native());
    auth.set_identity(clone_key(&founder), true, None);
    let _ = auth.set_board(BoardBinding::from_secret(&board));
    auth.claim_self().expect("claim_self as founder");
    let topic = board.topic();
    let path = auth_store::auth_path(dir, &topic);
    let announces = auth.epochs().map(|b| b.announces()).unwrap_or(&[]);
    auth_store::save(&path, &topic, &founder, auth.trust_entries(), announces)
        .expect("save main board auth.state");
    (board, founder, auth)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn telemetry_producer_syncs_wal_receives_checkpoint_and_stops_on_unconfigure() {
    let (_relay, relay_url) = local_relay().await;
    let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn local pkarr relay");

    // Pin all MeshConn endpoints in this test process to localhost relays.
    std::env::set_var("RIFTPIPE_IROH_RELAY", relay_url.to_string());
    std::env::set_var("RIFTPIPE_IROH_PKARR", pkarr.url());
    // Ensure device master key sealing uses a temp config dir.
    let cfg_dir = temp_dir("cfg");
    std::env::set_var("RIFTPIPE_CONFIG_DIR", &cfg_dir);

    let discovery = DiscoveryConfig {
        pkarr_relays: Some(vec![pkarr.url().to_string()]),
        ..Default::default()
    };

    let collector_dir = temp_dir("collector");
    let main_board_dir = temp_dir("main-board");

    // 1. Start the telemetry collector host in sink_allowing(["checkpoints/"]) mode.
    let collector_host = load_or_create_host(&collector_dir, true).expect("create collector host");
    let collector_session = open_host(
        &collector_dir,
        collector_host,
        discovery.clone(),
        Duration::from_secs(5),
    )
    .await
    .expect("open collector host");
    let collector_ticket = encode_ticket(
        &collector_session.host.board,
        &collector_session.conn.endpoint().addr(),
        &[],
    );
    let (collector_stop_tx, collector_stop_rx) = oneshot::channel();
    let collector_dir_task = collector_dir.clone();
    let collector_handle = tokio::spawn(async move {
        let mut peer = TreePeer::new();
        let (_watcher, watch_rx) = riftpipe::sync::tree::watch(&collector_dir_task);
        let opts = RunOpts::new()
            .with_watch(watch_rx)
            .with_poll(true)
            .with_mode(SyncMode::sink_allowing(["checkpoints/"]))
            .with_shutdown(collector_stop_rx);
        run_with(collector_session.conn, &collector_dir_task, &mut peer, opts).await
    });

    // 2. Initialize the main board's TrustLog with an active Admin and sign riftpipe-telemetry.json.
    let (main_board, admin_key, _auth) = init_main_board_with_admin(&main_board_dir);
    let main_binding = BoardBinding::from_secret(&main_board);
    let board_fp = topic_fingerprint(&main_binding.topic);
    let dev_short = device_id_short(&admin_key.id());
    let expected_prefix = telemetry_wal_prefix(&board_fp, &dev_short);

    let manifest = configure_board_manifest(
        &main_board_dir,
        main_binding,
        &admin_key,
        Some(collector_ticket.clone()),
        Some("test-collector".to_string()),
        Some(10_000),
        1_766_000_000_000,
    )
    .expect("configure signed telemetry manifest");
    assert_eq!(manifest.board_fp, board_fp);
    assert!(matches!(
        verify_board_manifest(&main_board_dir, main_binding, &admin_key).unwrap(),
        VerifiedManifest::Active(_)
    ));

    // 3. Seal & store the telemetry ticket on disk and verify no plaintext leakage.
    save_telemetry_ticket(&main_board_dir, &collector_ticket).expect("save sealed ticket");
    let raw_ticket_file =
        std::fs::read_to_string(telemetry_ticket_path(&main_board_dir)).expect("read raw ticket");
    assert!(
        raw_ticket_file.starts_with(SEALED_PREFIX),
        "stored telemetry ticket must be sealed: {raw_ticket_file}"
    );
    assert!(
        !raw_ticket_file.contains(&collector_ticket),
        "stored telemetry ticket must not contain plaintext"
    );
    let loaded_ticket = load_telemetry_ticket(&main_board_dir)
        .expect("load ticket")
        .expect("ticket present");
    assert_eq!(loaded_ticket, collector_ticket);

    // 4. Start TelemetryProducer with fast manifest check + tick intervals.
    let mut cfg = TelemetryProducerConfig::new(
        main_board_dir.clone(),
        main_binding,
        clone_key(&admin_key),
        loaded_ticket,
        discovery.clone(),
    );
    cfg.manifest_check_interval = Duration::from_millis(250);
    cfg.tick_interval = Duration::from_millis(200);

    let (snap_tx, snap_rx) = telemetry_channel();
    let (_prod_stop_tx, prod_stop_rx) = oneshot::channel();
    let producer_handle = tokio::spawn(TelemetryProducer::run(cfg, snap_rx, prod_stop_rx));

    // Emit an anomaly snapshot (non-zero lagged_total triggers immediate emission).
    let mut snap = SyncTelemetrySnapshot {
        board_fp: board_fp.clone(),
        device_id: dev_short.clone(),
        ..Default::default()
    };
    snap.mesh.lagged_total = 3;
    snap.sync.peers = 1;
    snap.sync.health = riftpipe_core::sync::status::SyncHealthState::Synced;
    snap_tx.send(snap).expect("send telemetry snapshot");

    // 5. Wait until the collector receives the producer's WAL segment under metrics/<fp>/<dev>/.
    let received_wal = tokio::time::timeout(BUDGET, async {
        loop {
            if let Ok(segs) = discover_wal_segments(&collector_dir, &expected_prefix) {
                if let Some(seg) = segs.into_iter().find(|s| s.size_bytes > 0) {
                    return seg;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("collector should receive producer telemetry WAL segment within budget");

    // Verify WAL frame content on collector.
    let wal_text = std::fs::read_to_string(collector_dir.join(&received_wal.rel_path))
        .expect("read received WAL");
    let parsed = parse_lines(&wal_text);
    let frames = parsed.frames;
    assert!(
        !frames.is_empty(),
        "received WAL segment should contain at least one frame"
    );
    let mut replica = Replica::new();
    for f in &frames {
        replica.add(f.clone());
    }
    let decoded_snap: SyncTelemetrySnapshot =
        serde_json::from_slice(&frames[0].payload).expect("decode SyncTelemetrySnapshot from WAL");
    assert_eq!(decoded_snap.v, TELEMETRY_SCHEMA_VERSION);
    assert_eq!(decoded_snap.board_fp, board_fp);
    assert_eq!(decoded_snap.mesh.lagged_total, 3);
    assert!(
        decoded_snap.wal.is_some(),
        "producer must populate snapshot.wal"
    );

    // Verify isolation: main_board_dir itself has no metrics/ directory.
    assert!(
        !main_board_dir.join("metrics").exists(),
        "telemetry WAL must stay inside .riftpipe-telemetry/tree, never in main board root"
    );

    // 6. Collector commits a checkpoint and verifies it replicates back to the producer's tree.
    let mut ckpt = ConsumerCheckpoint::new("test-collector", 1_766_000_005_000);
    let max_seq = frames.iter().map(|f| f.seq).max().unwrap_or(0);
    ckpt.advance(
        received_wal.rel_path.clone(),
        CommittedOffset::wal_seq(max_seq, 1_766_000_005_000)
            .with_byte_offset(received_wal.size_bytes),
        1_766_000_005_000,
    );
    write_checkpoint(&collector_dir, DEFAULT_TELEMETRY_CHECKPOINT_PATH, &ckpt)
        .expect("write collector checkpoint");

    let producer_tree = telemetry_tree_dir(&main_board_dir);
    tokio::time::timeout(BUDGET, async {
        loop {
            if let Ok(Some(replicated)) = riftpipe::sync::checkpoint::read_checkpoint(
                &producer_tree,
                DEFAULT_TELEMETRY_CHECKPOINT_PATH,
            ) {
                if replicated.paths.contains_key(&received_wal.rel_path) {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("collector checkpoint should replicate back to scoped producer");

    // 7. Admin unconfigures telemetry (`collector_invite: null`) -> producer stops cleanly.
    configure_board_manifest(
        &main_board_dir,
        main_binding,
        &admin_key,
        None,
        None,
        None,
        1_766_000_010_000,
    )
    .expect("unconfigure manifest");

    let stop_reason = tokio::time::timeout(Duration::from_secs(10), producer_handle)
        .await
        .expect("producer should exit promptly after unconfigure")
        .expect("producer task join")
        .expect("producer clean Ok");
    assert!(
        matches!(stop_reason, TelemetryStopReason::ManifestInvalidated(_)),
        "expected ManifestInvalidated, got {stop_reason:?}"
    );

    // Shut down collector cleanly.
    let _ = collector_stop_tx.send(());
    let _ = tokio::time::timeout(Duration::from_secs(5), collector_handle).await;

    let _ = std::fs::remove_dir_all(&collector_dir);
    let _ = std::fs::remove_dir_all(&main_board_dir);
    let _ = std::fs::remove_dir_all(&cfg_dir);
}

#[test]
fn revoked_admin_invalidates_signed_manifest() {
    let dir = temp_dir("revoked-admin");
    let (board, founder, mut auth) = init_main_board_with_admin(&dir);
    let binding = BoardBinding::from_secret(&board);
    let second_admin = DeviceKey::generate();

    // Grant second_admin Role::Admin and save TrustLog.
    auth.grant(second_admin.id(), Role::Admin, [1u8; 16])
        .expect("grant second admin");
    let topic = board.topic();
    let path = auth_store::auth_path(&dir, &topic);
    let announces = auth.epochs().map(|b| b.announces()).unwrap_or(&[]);
    auth_store::save(&path, &topic, &founder, auth.trust_entries(), announces)
        .expect("save auth.state with second admin");
    // Also save under second_admin's key? Wait: verify_board_manifest loads auth.state using `key`.
    // In a real board, founder has auth.state keyed by founder, and second_admin has its own dir.
    // Sign the manifest using second_admin directly, then verify as founder!
    let dummy_ticket = encode_ticket(
        &BoardSecret::generate_bound(founder.id()),
        &iroh::EndpointAddr::new(iroh::SecretKey::generate().public()),
        &[],
    );
    let manifest = riftpipe_core::sync::telemetry_manifest::TelemetryManifest::sign(
        &second_admin,
        topic_fingerprint(&topic),
        Some(dummy_ticket),
        Some("collector".into()),
        15_000,
        1_766_000_000_000,
    )
    .expect("sign manifest");
    riftpipe::sync::telemetry_producer::write_manifest(&dir, &manifest).expect("write manifest");

    assert!(matches!(
        verify_board_manifest(&dir, binding, &founder).unwrap(),
        VerifiedManifest::Active(_)
    ));

    // Now founder revokes second_admin and persists updated TrustLog.
    auth.revoke(second_admin.id(), [2u8; 16]).expect("revoke second admin");
    let announces = auth.epochs().map(|b| b.announces()).unwrap_or(&[]);
    auth_store::save(&path, &topic, &founder, auth.trust_entries(), announces)
        .expect("save revoked auth.state");

    let err = verify_board_manifest(&dir, binding, &founder)
        .expect_err("revoked admin manifest must be rejected");
    assert!(
        err.contains("not an active Admin"),
        "unexpected error: {err}"
    );

    // Removing the manifest returns Absent.
    assert!(remove_manifest(&dir).unwrap());
    assert_eq!(
        verify_board_manifest(&dir, binding, &founder).unwrap(),
        VerifiedManifest::Absent
    );

    let _ = std::fs::remove_dir_all(&dir);
}
