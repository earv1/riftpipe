//! Hermetic end-to-end integration tests for `TelemetryCollector` (`docs/telemetry.md` §2, §4, §5, §6).
//!
//! Uses an in-process plain-HTTP `iroh_relay::server::Server` and [`LocalPkarrRelay`] on
//! `127.0.0.1` so nothing leaves localhost.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

use iroh::RelayUrl;
use iroh_relay::server::{RelayConfig, Server, ServerConfig};
use riftpipe::file_types::wal::segments::{append_wal_line, discover_wal_segments};
use riftpipe::net::pkarr_relay::LocalPkarrRelay;
use riftpipe::net::rendezvous::DiscoveryConfig;
use riftpipe::net::transport::IrohNet;
use riftpipe::security::auth_store;
use riftpipe::security::invite::{InviteJoinConfig, InviteJoiner};
use riftpipe::sync::checkpoint::read_checkpoint;
use riftpipe::sync::mesh::telemetry_channel;
use riftpipe::sync::telemetry_collector::{
    collector_status, init_collector_dir, TelemetryCollector, TelemetryCollectorConfig,
    TelemetrySink, DEFAULT_COLLECTOR_CHECKPOINT_PATH,
};
use riftpipe::sync::telemetry_producer::{
    configure_board_manifest, save_telemetry_ticket, telemetry_tree_dir, TelemetryProducer,
    TelemetryProducerConfig, DEFAULT_TELEMETRY_CHECKPOINT_PATH,
};
use riftpipe_core::file_types::wal::{encode_line, Frame};
use riftpipe_core::security::auth_session::{AuthConfig, AuthSession};
use riftpipe_core::security::crypto::BoardSecret;
use riftpipe_core::security::identity::{BoardBinding, DeviceKey};
use riftpipe_core::security::invite::InviteOutcome;
use riftpipe_core::sync::board_meta::topic_fingerprint;
use riftpipe_core::sync::telemetry::{SyncTelemetrySnapshot, TELEMETRY_SCHEMA_VERSION};
use riftpipe_core::sync::telemetry_manifest::{
    device_id_short, telemetry_wal_prefix, TelemetryRecord,
};

const BUDGET: Duration = Duration::from_secs(45);
static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
        "riftpipe-telemetry-collector-e2e-{tag}-{}-{}",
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

#[derive(Clone)]
struct RecordingSink {
    records: Arc<Mutex<Vec<TelemetryRecord>>>,
    fail_next: Arc<AtomicBool>,
    calls: Arc<AtomicUsize>,
}

impl RecordingSink {
    fn new(fail_first: bool) -> Self {
        Self {
            records: Arc::new(Mutex::new(Vec::new())),
            fail_next: Arc::new(AtomicBool::new(fail_first)),
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn set_fail(&self, fail: bool) {
        self.fail_next.store(fail, Ordering::SeqCst);
    }

    fn snapshot(&self) -> Vec<TelemetryRecord> {
        self.records.lock().unwrap().clone()
    }
}

impl TelemetrySink for RecordingSink {
    fn ingest(&mut self, batch: &[TelemetryRecord]) -> Result<(), String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_next.load(Ordering::SeqCst) {
            return Err("simulated transient sink outage".to_string());
        }
        self.records.lock().unwrap().extend_from_slice(batch);
        Ok(())
    }
}

/// Full hermetic end-to-end loop:
/// 1. `init_collector_dir` creates a `Restricted` collector topic and an `inv1.` invite.
/// 2. `TelemetryCollector` starts with `allowlisted_devices: vec![producer_key.id()]`.
/// 3. Producer joins via `InviteJoiner` (`inv1.`) -> auto-approved -> receives `t2.` ticket.
/// 4. Producer saves `t2.` ticket, configures signed `riftpipe-telemetry.json`, and runs
///    `TelemetryProducer`, emitting `SyncTelemetrySnapshot` WAL frames.
/// 5. `TelemetryCollector` syncs the WAL, ingests records through `TelemetrySink`, and
///    atomically writes `checkpoints/aggregator.json`.
/// 6. `checkpoints/aggregator.json` syncs back to the producer's telemetry tree dir.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn collector_invite_ingest_checkpoint_end_to_end() {
    let _env_guard = ENV_LOCK.lock().await;
    let (_relay, relay_url) = local_relay().await;
    let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn local pkarr relay");

    std::env::set_var("RIFTPIPE_IROH_RELAY", relay_url.to_string());
    std::env::set_var("RIFTPIPE_IROH_PKARR", pkarr.url());
    let cfg_dir = temp_dir("cfg-e2e");
    std::env::set_var("RIFTPIPE_CONFIG_DIR", &cfg_dir);
    std::env::set_var("RIFTPIPE_KEYSTORE", "file");

    let discovery = DiscoveryConfig {
        pkarr_relays: Some(vec![pkarr.url().to_string()]),
        ..Default::default()
    };
    let iroh_net = IrohNet::from_env()
        .with_relay(url::Url::parse(relay_url.as_str()).unwrap())
        .with_pkarr(url::Url::parse(pkarr.url()).unwrap());

    let collector_dir = temp_dir("collector-e2e");
    let main_board_dir = temp_dir("main-board-e2e");

    // 1. Initialize main board + producer device key.
    let (main_board, producer_key, _main_auth) = init_main_board_with_admin(&main_board_dir);
    let main_board_fp = topic_fingerprint(&main_board.topic());
    let main_binding = BoardBinding::from_secret(&main_board);
    let dev_short = device_id_short(&producer_key.id());

    // 2. Initialize Restricted collector dir + inv1. invite.
    let init = init_collector_dir(
        &collector_dir,
        true,
        Some(600_000),
        Some("collector-test"),
    )
    .expect("init collector dir");
    let invite_link = init.invite_link.expect("inv1 invite created");
    assert!(invite_link.starts_with("inv1."));

    // 3. Start TelemetryCollector with producer_key allowlisted for automatic invite approval.
    let sink = RecordingSink::new(false);
    let mut ccfg = TelemetryCollectorConfig::new(collector_dir.clone(), discovery.clone());
    ccfg.iroh_net = Some(iroh_net.clone());
    ccfg.poll_interval = Duration::from_millis(150);
    ccfg.allowlisted_devices = vec![producer_key.id()];
    let collector = TelemetryCollector::start(ccfg, Box::new(sink.clone()))
        .await
        .expect("start telemetry collector");

    // 4. Join the Restricted collector via InviteJoiner (inv1. -> t2.).
    let joiner = InviteJoiner::start(InviteJoinConfig {
        link: invite_link.clone(),
        name: "producer-1".to_string(),
        device_key: clone_key(&producer_key),
        discovery: discovery.clone(),
        iroh_net: Some(iroh_net.clone()),
    })
    .await
    .expect("start invite joiner");

    let outcome = tokio::time::timeout(BUDGET, joiner.wait())
        .await
        .expect("invite approval within budget");
    let approved_ticket = match outcome {
        InviteOutcome::Approved { link, .. } => link,
        other => panic!("expected Approved invite outcome, got {other:?}"),
    };
    assert!(
        approved_ticket.starts_with("t2."),
        "expected t2. ticket, got {approved_ticket}"
    );

    // 5. Configure the main board manifest and persist the approved t2. ticket.
    let manifest = configure_board_manifest(
        &main_board_dir,
        main_binding,
        &producer_key,
        Some(invite_link.clone()),
        Some("collector-test".to_string()),
        Some(10_000),
        1_700_000_000_000,
    )
    .expect("configure signed board telemetry manifest");
    assert_eq!(manifest.board_fp, main_board_fp);
    save_telemetry_ticket(&main_board_dir, &approved_ticket).expect("save telemetry ticket");

    // 5b. Seed an older-than-today WAL segment in the producer's telemetry tree so we can prove:
    //     (a) it syncs to the collector and is checkpointed in checkpoints/aggregator.json,
    //     (b) once today's segment pushes local WAL size above `cap_bytes`, TelemetryProducer
    //         evicts the older segment locally via TreePeer::evict_local_wal, and
    //     (c) the collector retains its copy of the older segment (zero network Delete tombstone).
    let producer_tree = telemetry_tree_dir(&main_board_dir);
    let old_rel_path = format!(
        "{}/2025-01-01.0000.wal",
        telemetry_wal_prefix(&main_board_fp, &dev_short)
    );
    let old_producer_path = producer_tree.join(&old_rel_path);
    let mut old_snap = SyncTelemetrySnapshot {
        board_fp: main_board_fp.clone(),
        device_id: dev_short.clone(),
        ts_ms: 1_735_689_600_000,
        ..Default::default()
    };
    old_snap.sync.peers = 1;
    old_snap.net.bytes_sent_total = 1111;
    let old_frame = Frame {
        writer: dev_short.clone(),
        seq: 0,
        deps: Vec::new(),
        payload: serde_json::to_vec(&old_snap).expect("serialize old snapshot"),
    };
    append_wal_line(&old_producer_path, &encode_line(&old_frame)).expect("seed old wal segment");
    let old_bytes = std::fs::metadata(&old_producer_path)
        .expect("stat seeded old wal segment")
        .len();
    assert!(old_bytes > 0);

    // 6. Start TelemetryProducer with a cap slightly above the single seeded segment so the
    //    seeded segment stays under cap until today's segment is written, then gets evicted.
    let (tx, rx) = telemetry_channel();
    let mut pcfg = TelemetryProducerConfig::new(
        main_board_dir.clone(),
        main_binding,
        clone_key(&producer_key),
        approved_ticket.clone(),
        discovery.clone(),
    );
    pcfg.manifest_check_interval = Duration::from_millis(250);
    pcfg.tick_interval = Duration::from_millis(200);
    pcfg.cap_bytes = old_bytes + 32;
    pcfg.checkpoint_rel_path = DEFAULT_TELEMETRY_CHECKPOINT_PATH.to_string();

    let (prod_stop_tx, prod_stop_rx) = tokio::sync::oneshot::channel();
    let producer_handle = tokio::spawn(TelemetryProducer::run(pcfg, rx, prod_stop_rx));

    // 6b. Wait for the seeded older-than-today segment to sync to the collector, be ingested,
    //     and have its checkpoint replicate back to the producer before writing today's segment.
    let old_deadline = tokio::time::Instant::now() + BUDGET;
    loop {
        let recs = sink.snapshot();
        if recs.iter().any(|r| r.snapshot.net.bytes_sent_total == 1111) {
            if let Ok(Some(pckpt)) =
                read_checkpoint(&producer_tree, DEFAULT_TELEMETRY_CHECKPOINT_PATH)
            {
                if pckpt.paths.contains_key(&old_rel_path) {
                    break;
                }
            }
        }
        if tokio::time::Instant::now() >= old_deadline {
            let st = collector.stats().borrow().clone();
            let segs = discover_wal_segments(&collector_dir, "metrics").unwrap_or_default();
            panic!(
                "timed out waiting for seeded old WAL segment to ingest & checkpoint; stats={st:?} segs={segs:?} recs={recs:?}"
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let old_collector_path = collector_dir.join(&old_rel_path);
    assert!(
        old_collector_path.exists(),
        "collector should have synced copy of seeded old segment"
    );
    let old_collector_bytes = std::fs::read(&old_collector_path).expect("read collector old wal");

    // 7. Emit today's anomaly snapshot (creates today's active segment, pushing total > cap_bytes)
    //    and wait for collector sink to ingest it and update checkpoints/aggregator.json.
    let mut snap = SyncTelemetrySnapshot {
        board_fp: main_board_fp.clone(),
        ts_ms: 1_700_000_001_000,
        ..Default::default()
    };
    snap.sync.peers = 2;
    snap.net.bytes_sent_total = 4096;
    snap.mesh.lagged_total = 1; // anomaly -> immediate emit
    let _ = tx.send(snap.clone());

    let deadline = tokio::time::Instant::now() + BUDGET;
    loop {
        let recs = sink.snapshot();
        if let Some(rec) = recs.iter().find(|r| r.snapshot.net.bytes_sent_total == 4096) {
            assert_eq!(rec.board_fp, main_board_fp);
            assert_eq!(rec.device_id, dev_short);
            assert_eq!(rec.snapshot.v, TELEMETRY_SCHEMA_VERSION);
            assert_eq!(rec.snapshot.sync.peers, 2);
            assert!(
                rec.wal_path
                    .starts_with(&telemetry_wal_prefix(&main_board_fp, &dev_short)),
                "unexpected wal_path: {}",
                rec.wal_path
            );
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            let st = collector.stats().borrow().clone();
            let segs = discover_wal_segments(&collector_dir, "metrics").unwrap_or_default();
            panic!(
                "timed out waiting for collector sink to ingest telemetry record; stats={st:?} segs={segs:?} recs={recs:?}"
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // 8. Emit a second anomaly snapshot on today's segment so `plan_wal_retention` sees both
    //    the older segment and today's segment (> cap_bytes) and evicts the older segment locally.
    let mut snap2 = snap.clone();
    snap2.ts_ms = 1_700_000_002_000;
    snap2.net.bytes_sent_total = 8192;
    snap2.mesh.lagged_total = 2; // new anomaly delta -> immediate emit
    let _ = tx.send(snap2);

    let evict_deadline = tokio::time::Instant::now() + BUDGET;
    loop {
        let recs = sink.snapshot();
        let synced_snap2 = recs.iter().find(|r| r.snapshot.net.bytes_sent_total == 8192);
        if let Some(rec2) = synced_snap2 {
            if !old_producer_path.exists() {
                let wal_stats = rec2
                    .snapshot
                    .wal
                    .as_ref()
                    .expect("emitted snapshot should carry WalTelemetryStats");
                assert!(
                    wal_stats.pruned_total >= 1,
                    "expected pruned_total >= 1 after local eviction, got {wal_stats:?}"
                );
                break;
            }
        }
        if tokio::time::Instant::now() >= evict_deadline {
            panic!(
                "timed out waiting for local WAL eviction of {old_rel_path}; producer_exists={} recs={:?}",
                old_producer_path.exists(),
                recs
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Give the mesh a moment after eviction + follow-up sync, then assert the collector STILL
    // holds its full copy of the older segment (proving no network Delete tombstone was sent).
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !old_producer_path.exists(),
        "evicted old WAL segment should stay deleted on producer"
    );
    assert!(
        old_collector_path.exists(),
        "collector must retain evicted WAL segment (no network Delete tombstone)"
    );
    assert_eq!(
        std::fs::read(&old_collector_path).expect("re-read collector old wal"),
        old_collector_bytes,
        "collector copy of evicted WAL segment must remain intact"
    );

    // 9. Verify checkpoints/aggregator.json exists on collector AND syncs back to producer tree.
    let collector_ckpt = read_checkpoint(&collector_dir, DEFAULT_COLLECTOR_CHECKPOINT_PATH)
        .expect("read collector checkpoint")
        .expect("collector checkpoint should exist after ingest");
    assert!(
        collector_ckpt.paths.len() >= 2,
        "expected both old and today WAL segments in collector checkpoint, got {:?}",
        collector_ckpt.paths.keys().collect::<Vec<_>>()
    );

    let ckpt_deadline = tokio::time::Instant::now() + BUDGET;
    loop {
        if let Ok(Some(pckpt)) = read_checkpoint(&producer_tree, DEFAULT_TELEMETRY_CHECKPOINT_PATH) {
            if pckpt.paths.len() >= 2 {
                break;
            }
        }
        if tokio::time::Instant::now() >= ckpt_deadline {
            panic!("timed out waiting for updated checkpoints/aggregator.json to sync back to producer");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // 10. Verify collector_status reflects running collector + synced WALs + checkpoint.
    let status = collector_status(&collector_dir, DEFAULT_COLLECTOR_CHECKPOINT_PATH)
        .expect("collector status");
    assert!(status.running);
    assert!(status.segments >= 2);
    assert!(status.checkpoint_present);
    assert!(status.authorized_members >= 2, "founder + approved producer");

    let _ = prod_stop_tx.send(());
    let _ = producer_handle.await;
    collector.shutdown().await.expect("shutdown collector");
    let _ = std::fs::remove_dir_all(collector_dir);
    let _ = std::fs::remove_dir_all(main_board_dir);
    let _ = std::fs::remove_dir_all(cfg_dir);
}

/// Durability & restart idempotency test:
/// 1. Sink fails on first ingest -> `checkpoints/aggregator.json` is NOT written/advanced.
/// 2. Sink recovers -> batch is retried and checkpoint advances.
/// 3. Collector restarts on the same directory with a fresh sink -> previously checkpointed
///    records are NOT re-delivered; only newly appended records are ingested.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn collector_failure_retry_and_restart_idempotency() {
    let _env_guard = ENV_LOCK.lock().await;
    let (_relay, relay_url) = local_relay().await;
    let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn local pkarr relay");

    std::env::set_var("RIFTPIPE_IROH_RELAY", relay_url.to_string());
    std::env::set_var("RIFTPIPE_IROH_PKARR", pkarr.url());
    let cfg_dir = temp_dir("cfg-durability");
    std::env::set_var("RIFTPIPE_CONFIG_DIR", &cfg_dir);
    std::env::set_var("RIFTPIPE_KEYSTORE", "file");

    let discovery = DiscoveryConfig {
        pkarr_relays: Some(vec![pkarr.url().to_string()]),
        ..Default::default()
    };
    let iroh_net = IrohNet::from_env()
        .with_relay(url::Url::parse(relay_url.as_str()).unwrap())
        .with_pkarr(url::Url::parse(pkarr.url()).unwrap());

    let collector_dir = temp_dir("collector-durability");
    init_collector_dir(&collector_dir, false, None, None).expect("init collector");

    // Seed a valid WAL frame + one malformed frame under metrics/<board_fp>/<device_id>/2026-12-20.0000.wal.
    let board_fp = "a1b2c3d4";
    let dev = "deadbeef01234567";
    let rel_wal = format!("metrics/{board_fp}/{dev}/2026-12-20.0000.wal");
    let wal_abs = collector_dir.join(&rel_wal);
    std::fs::create_dir_all(wal_abs.parent().unwrap()).unwrap();

    let mut s1 = SyncTelemetrySnapshot {
        board_fp: board_fp.to_string(),
        device_id: dev.to_string(),
        ts_ms: 1_700_000_010_000,
        ..Default::default()
    };
    s1.net.bytes_sent_total = 101;
    let f1 = Frame {
        writer: dev.to_string(),
        seq: 0,
        deps: Vec::new(),
        payload: serde_json::to_vec(&s1).unwrap(),
    };
    let f2 = Frame {
        writer: dev.to_string(),
        seq: 1,
        deps: vec![(dev.to_string(), 0)],
        payload: b"{not-json".to_vec(),
    };
    append_wal_line(&wal_abs, &encode_line(&f1)).unwrap();
    append_wal_line(&wal_abs, &encode_line(&f2)).unwrap();

    // 1. Start collector with a failing sink.
    let sink1 = RecordingSink::new(true);
    let mut ccfg = TelemetryCollectorConfig::new(collector_dir.clone(), discovery.clone());
    ccfg.iroh_net = Some(iroh_net.clone());
    ccfg.enable_invite_host = false;
    ccfg.poll_interval = Duration::from_millis(100);
    let collector1 = TelemetryCollector::start(ccfg, Box::new(sink1.clone()))
        .await
        .expect("start collector 1");

    // Wait until at least one failed ingest attempt has occurred.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if collector1.stats().borrow().ingest_errors >= 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for failing sink error"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Durability invariant: checkpoint must NOT exist while sink is failing.
    assert!(
        read_checkpoint(&collector_dir, DEFAULT_COLLECTOR_CHECKPOINT_PATH)
            .unwrap()
            .is_none(),
        "checkpoint must not be written when sink.ingest fails"
    );
    assert!(sink1.snapshot().is_empty());

    // 2. Recover sink and trigger immediate ingest.
    sink1.set_fail(false);
    collector1.wake_ingest();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if sink1.snapshot().len() == 1
            && read_checkpoint(&collector_dir, DEFAULT_COLLECTOR_CHECKPOINT_PATH)
                .unwrap()
                .is_some()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for retry recovery"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(sink1.snapshot()[0].snapshot.net.bytes_sent_total, 101);
    assert!(collector1.stats().borrow().malformed_skipped >= 1);

    collector1.shutdown().await.expect("shutdown collector 1");

    // 3. Append one new valid record (seq 3), then restart collector with a fresh sink.
    let mut s2 = SyncTelemetrySnapshot {
        board_fp: board_fp.to_string(),
        device_id: dev.to_string(),
        ts_ms: 1_700_000_020_000,
        ..Default::default()
    };
    s2.net.bytes_sent_total = 202;
    let f3 = Frame {
        writer: dev.to_string(),
        seq: 2,
        deps: vec![(dev.to_string(), 1)],
        payload: serde_json::to_vec(&s2).unwrap(),
    };
    append_wal_line(&wal_abs, &encode_line(&f3)).unwrap();

    let sink2 = RecordingSink::new(false);
    let mut ccfg2 = TelemetryCollectorConfig::new(collector_dir.clone(), discovery.clone());
    ccfg2.iroh_net = Some(iroh_net);
    ccfg2.enable_invite_host = false;
    ccfg2.poll_interval = Duration::from_millis(100);
    let collector2 = TelemetryCollector::start(ccfg2, Box::new(sink2.clone()))
        .await
        .expect("start collector 2");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if !sink2.snapshot().is_empty() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for post-restart record"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Give one more poll cycle to confirm seq 1 is NOT re-delivered.
    tokio::time::sleep(Duration::from_millis(250)).await;

    let recs2 = sink2.snapshot();
    assert_eq!(recs2.len(), 1, "expected only seq 2 after restart, got {recs2:?}");
    assert_eq!(recs2[0].snapshot.net.bytes_sent_total, 202);
    assert_eq!(recs2[0].seq, 2);

    collector2.shutdown().await.expect("shutdown collector 2");
    let _ = std::fs::remove_dir_all(collector_dir);
    let _ = std::fs::remove_dir_all(cfg_dir);
}
