//! Hermetic `HAL_NETWORK=none` integration tests for online `--server` share sync
//! and opt-in `--offline` zero-knowledge E2EE pickup.
//!
//! All tests run exclusively against in-process loopback services:
//! - `axum` board/pickup server on `127.0.0.1:0` backed by `LocalDirStorage`
//! - `iroh_relay::server::Server` on `127.0.0.1:0`
//! - `LocalPkarrRelay` on `127.0.0.1:0`
//! - isolated temp `RIFTPIPE_CONFIG_DIR` and `RIFTPIPE_SECRETS_DIR`

#![cfg(all(
    feature = "server",
    feature = "mesh",
    feature = "tree",
    feature = "http-server"
))]

use std::ffi::OsString;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use iroh::RelayUrl;
use iroh_relay::server::{RelayConfig, Server, ServerConfig as RelayServerConfig};
use riftpipe::net::pkarr_relay::LocalPkarrRelay;
use riftpipe::net::rendezvous::DiscoveryConfig;
use riftpipe::net::transport::IrohNet;
use riftpipe::security::user_config::{
    load_user_config, resolve_server_url, save_user_config_to, user_config_path, ServerUserConfig,
    UserConfig,
};
use riftpipe::server::bundle::{load_or_create_identity, BoardStore, StorageCrypto};
use riftpipe::server::http::{router, ServerConfig, ServerState, StubWakeManager};
use riftpipe::server::storage::LocalDirStorage;
use riftpipe::server::wake_loop::{SharedWakeCoordinator, WakeCoordinator};
use riftpipe::sync::layout::ContentTarget;
use riftpipe::sync::pickup_client::PickupClientError;
use riftpipe::sync::share_registry::ShareMetadata;
use riftpipe::sync::share_session::{
    revoke_offline_share, ShareHostOptions, ShareHostSession, ShareJoinError, ShareJoinOptions,
    ShareJoinOutcome, ShareJoinSession,
};
use riftpipe::sync::ShareMode;
use riftpipe_core::security::pickup::PickupError;
use tokio::sync::{Mutex, OwnedMutexGuard};
use url::Url;
use zeroize::Zeroizing;

const TEST_ADMIN_TOKEN: &str = "test-admin-token-0123456789abcdef";

/// Serialize tests in this binary that mutate `RIFTPIPE_CONFIG_DIR` / `RIFTPIPE_SECRETS_DIR`.
fn env_mutex() -> Arc<Mutex<()>> {
    static LOCK: OnceLock<Arc<Mutex<()>>> = OnceLock::new();
    LOCK.get_or_init(|| Arc::new(Mutex::new(()))).clone()
}

struct IsolatedEnv {
    _guard: OwnedMutexGuard<()>,
    root: PathBuf,
    prev_config: Option<OsString>,
    prev_secrets: Option<OsString>,
}

impl IsolatedEnv {
    async fn new(label: &str) -> Self {
        let guard = env_mutex().lock_owned().await;
        let root = std::env::temp_dir().join(format!(
            "riftpipe-share-offline-{label}-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let config_dir = root.join("config");
        let secrets_dir = root.join("secrets");
        std::fs::create_dir_all(&config_dir).expect("create isolated config dir");
        std::fs::create_dir_all(&secrets_dir).expect("create isolated secrets dir");

        let prev_config = std::env::var_os("RIFTPIPE_CONFIG_DIR");
        let prev_secrets = std::env::var_os("RIFTPIPE_SECRETS_DIR");
        // Safety: serialized by `env_mutex()` across all tests in this integration binary.
        unsafe {
            std::env::set_var("RIFTPIPE_CONFIG_DIR", &config_dir);
            std::env::set_var("RIFTPIPE_SECRETS_DIR", &secrets_dir);
        }

        Self {
            _guard: guard,
            root,
            prev_config,
            prev_secrets,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }
}

impl Drop for IsolatedEnv {
    fn drop(&mut self) {
        // Safety: serialized by `env_mutex()` while guard is still held.
        unsafe {
            match &self.prev_config {
                Some(v) => std::env::set_var("RIFTPIPE_CONFIG_DIR", v),
                None => std::env::remove_var("RIFTPIPE_CONFIG_DIR"),
            }
            match &self.prev_secrets {
                Some(v) => std::env::set_var("RIFTPIPE_SECRETS_DIR", v),
                None => std::env::remove_var("RIFTPIPE_SECRETS_DIR"),
            }
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

async fn local_relay() -> (Server, RelayUrl) {
    let mut config = RelayServerConfig::default();
    config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
    let server = Server::spawn(config).await.expect("spawn local iroh relay");
    let url = format!("http://{}", server.http_addr().expect("http addr"))
        .parse()
        .expect("relay url");
    (server, url)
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

struct TestServer {
    url: String,
    data_dir: PathBuf,
    _state: Arc<ServerState>,
    _coord: Arc<WakeCoordinator>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn_test_server(data_dir: PathBuf, relay_url: Url) -> TestServer {
    std::fs::create_dir_all(&data_dir).expect("create server data_dir");
    let storage = Arc::new(LocalDirStorage::new(&data_dir).expect("local storage"));
    let crypto = StorageCrypto::new([0x5a; 32], None);
    let store = Arc::new(BoardStore::new(storage, crypto).with_allow_dev_urls(true));
    let (identity, _) = load_or_create_identity(store.storage(), store.crypto())
        .await
        .expect("load server identity");

    let mut cfg = ServerConfig::new(TEST_ADMIN_TOKEN.to_string()).expect("server config");
    cfg.allow_dev_urls = true;
    cfg.allowed_relays = vec![relay_url];
    cfg.wake_grace_secs = 2;
    cfg.wake_no_peer_secs = 15;
    cfg.wake_cap_secs = 30;
    cfg.cooldown_member_secs = 1;
    cfg.cooldown_restricted_secs = 1;

    let stub = Arc::new(StubWakeManager);
    let state = Arc::new(
        ServerState::new(cfg, store, identity, stub)
            .await
            .expect("server state"),
    );
    let shared = Arc::new(SharedWakeCoordinator::new(state.clone()));
    let coord = shared.inner().clone();
    state.set_session_manager(shared).await;

    let app = router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test server");
    let addr = listener.local_addr().expect("local addr");
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    TestServer {
        url: format!("http://{addr}"),
        data_dir,
        _state: state,
        _coord: coord,
        handle,
    }
}

fn deterministic_bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| {
            let x = (i as u64).wrapping_mul(31).wrapping_add(seed as u64 * 131 + 17);
            ((x ^ (x >> 8)) & 0xff) as u8
        })
        .collect()
}

fn blake3_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

async fn wait_for_file_bytes(path: &Path, expected: &[u8], timeout: Duration) {
    let expected_hash = blake3_hex(expected);
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(got) = std::fs::read(path) {
            if got.len() == expected.len() && blake3_hex(&got) == expected_hash {
                return;
            }
        }
        if Instant::now() >= deadline {
            let actual_len = std::fs::metadata(path).ok().map(|m| m.len());
            panic!(
                "timed out waiting for {} ({} bytes, blake3={expected_hash}); actual_len={actual_len:?}",
                path.display(),
                expected.len()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_server_blob_count(server_data_dir: &Path, min_blobs: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let count = count_files_matching(server_data_dir, |p| {
            p.to_string_lossy().contains("/blobs/")
                && p.file_name().and_then(|n| n.to_str()) == Some("0.enc")
        });
        if count >= min_blobs {
            return;
        }
        if Instant::now() >= deadline {
            panic!(
                "timed out waiting for server to store >= {min_blobs} board blob(s) under {}; found {count}",
                server_data_dir.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn count_files_matching(root: &Path, pred: impl Fn(&Path) -> bool + Copy) -> usize {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut total = 0;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            total += count_files_matching(&p, pred);
        } else if pred(&p) {
            total += 1;
        }
    }
    total
}

fn find_first_file_matching(root: &Path, pred: impl Fn(&Path) -> bool + Copy) -> Option<PathBuf> {
    let entries = std::fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if let Some(found) = find_first_file_matching(&p, pred) {
                return Some(found);
            }
        } else if pred(&p) {
            return Some(p);
        }
    }
    None
}

fn flip_one_byte(path: &Path) {
    let mut data = std::fs::read(path).expect("read file to tamper");
    assert!(
        !data.is_empty(),
        "cannot flip byte in empty file {}",
        path.display()
    );
    let idx = data.len() / 2;
    data[idx] ^= 0x01;
    std::fs::write(path, &data).expect("write tampered file");
}

/// 1. Host shares dir (small text file + 700 KiB binary file) with `--server` + `--auto-approve`;
/// joiner joins online & converges; joiner goes offline; host edits small file + adds second
/// 700 KiB file; server holds updated bundle + blobs; host shuts down; joiner resumes while host
/// is offline and syncs both updated small and large files from the server with exact BLAKE3 match.
#[tokio::test(flavor = "multi_thread")]
async fn online_server_dir_share_async_offline_sync_with_large_file() {
    let env = IsolatedEnv::new("online-dir-server").await;
    let (_relay, relay_url) = local_relay().await;
    let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn local pkarr");
    let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());

    let relay_as_url: Url = relay_url.to_string().parse().expect("relay url");
    let server = spawn_test_server(env.path("server-data"), relay_as_url).await;

    let host_dir = env.path("host-dir");
    let host_state = env.path("host-state");
    let join_dir = env.path("join-dir");
    let join_state = env.path("join-state");
    std::fs::create_dir_all(&host_dir).unwrap();
    std::fs::create_dir_all(&join_dir).unwrap();

    let small_v1 = b"initial small text\n".to_vec();
    let big_v1 = deterministic_bytes(700 * 1024, 1);
    std::fs::write(host_dir.join("note.txt"), &small_v1).unwrap();
    std::fs::write(host_dir.join("big1.bin"), &big_v1).unwrap();

    let mut host_opts = ShareHostOptions::new(ContentTarget::Dir(host_dir.clone()));
    host_opts.name = Some("srv-dir-share".into());
    host_opts.mode = ShareMode::Rw;
    host_opts.auto_approve = true;
    host_opts.state_dir = Some(host_state.clone());
    host_opts.discovery = discovery.clone();
    host_opts.iroh_net = Some(iroh_net.clone());
    host_opts.server_url = Some(server.url.clone());
    host_opts.server_token = Some(Zeroizing::new(TEST_ADMIN_TOKEN.to_string()));
    host_opts.allow_dev_urls = true;

    let host = ShareHostSession::start(host_opts)
        .await
        .expect("start server-backed host");
    let invite_link = host.info().invite_link.clone();

    // Joiner connects online and receives initial small + 700 KiB files.
    let mut join_opts =
        ShareJoinOptions::new(Some(invite_link), ContentTarget::Dir(join_dir.clone()));
    join_opts.name = Some("srv-dir-joiner".into());
    join_opts.state_dir = Some(join_state.clone());
    join_opts.discovery = discovery.clone();
    join_opts.iroh_net = Some(iroh_net.clone());
    join_opts.allow_dev_urls = true;

    let joiner = ShareJoinSession::join_and_sync(join_opts, |_| {})
        .await
        .expect("joiner online");
    wait_for_file_bytes(&join_dir.join("note.txt"), &small_v1, Duration::from_secs(20)).await;
    wait_for_file_bytes(&join_dir.join("big1.bin"), &big_v1, Duration::from_secs(20)).await;

    // Wait for server to have at least big1.bin blob stored.
    wait_for_server_blob_count(&server.data_dir, 1, Duration::from_secs(20)).await;

    // Joiner goes offline before host makes edits.
    joiner.shutdown().await;

    // Host edits small file and adds a second 700 KiB file while joiner is offline.
    let small_v2 = b"updated while joiner offline\n".to_vec();
    let big_v2 = deterministic_bytes(700 * 1024, 2);
    std::fs::write(host_dir.join("note.txt"), &small_v2).unwrap();
    std::fs::write(host_dir.join("big2.bin"), &big_v2).unwrap();

    // Wait for server to catch up and persist the second 700 KiB blob.
    wait_for_server_blob_count(&server.data_dir, 2, Duration::from_secs(25)).await;
    // Give the server's wake session a moment to flush the updated bundle manifest too.
    tokio::time::sleep(Duration::from_secs(3)).await;

    // Host shuts down completely.
    host.shutdown().await;

    // Joiner resumes while host is offline and syncs from the server.
    let mut resume_opts = ShareJoinOptions::new(None, ContentTarget::Dir(join_dir.clone()));
    resume_opts.name = Some("srv-dir-joiner".into());
    resume_opts.state_dir = Some(join_state.clone());
    resume_opts.discovery = discovery.clone();
    resume_opts.iroh_net = Some(iroh_net.clone());
    resume_opts.allow_dev_urls = true;

    let resumed_joiner = ShareJoinSession::join_and_sync(resume_opts, |_| {})
        .await
        .expect("resumed joiner");
    wait_for_file_bytes(&join_dir.join("note.txt"), &small_v2, Duration::from_secs(25)).await;
    wait_for_file_bytes(&join_dir.join("big2.bin"), &big_v2, Duration::from_secs(25)).await;
    assert_eq!(
        blake3_hex(&std::fs::read(join_dir.join("big1.bin")).unwrap()),
        blake3_hex(&big_v1)
    );

    resumed_joiner.shutdown().await;
    drop(server);
}

/// 2. Host shares a single 700 KiB file with `--server`; joiner joins online, goes offline,
/// host updates the single 700 KiB file and exits; joiner resumes while host is offline and
/// receives the exact updated 700 KiB single file via server.
#[tokio::test(flavor = "multi_thread")]
async fn online_server_single_file_share_large_file() {
    let env = IsolatedEnv::new("online-file-server").await;
    let (_relay, relay_url) = local_relay().await;
    let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn local pkarr");
    let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());

    let relay_as_url: Url = relay_url.to_string().parse().expect("relay url");
    let server = spawn_test_server(env.path("server-data"), relay_as_url).await;

    let host_dir = env.path("host-dir");
    let join_dir = env.path("join-dir");
    let host_state = env.path("host-state");
    let join_state = env.path("join-state");
    std::fs::create_dir_all(&host_dir).unwrap();
    std::fs::create_dir_all(&join_dir).unwrap();

    let host_file = host_dir.join("payload.bin");
    let join_file = join_dir.join("payload.bin");
    let v1 = deterministic_bytes(700 * 1024, 11);
    std::fs::write(&host_file, &v1).unwrap();

    let mut host_opts = ShareHostOptions::new(ContentTarget::File(host_file.clone()));
    host_opts.name = Some("srv-file-share".into());
    host_opts.mode = ShareMode::Rw;
    host_opts.auto_approve = true;
    host_opts.state_dir = Some(host_state.clone());
    host_opts.discovery = discovery.clone();
    host_opts.iroh_net = Some(iroh_net.clone());
    host_opts.server_url = Some(server.url.clone());
    host_opts.server_token = Some(Zeroizing::new(TEST_ADMIN_TOKEN.to_string()));
    host_opts.allow_dev_urls = true;

    let host = ShareHostSession::start(host_opts)
        .await
        .expect("start server-backed single-file host");
    let invite_link = host.info().invite_link.clone();

    let mut join_opts =
        ShareJoinOptions::new(Some(invite_link), ContentTarget::File(join_file.clone()));
    join_opts.name = Some("srv-file-joiner".into());
    join_opts.state_dir = Some(join_state.clone());
    join_opts.discovery = discovery.clone();
    join_opts.iroh_net = Some(iroh_net.clone());
    join_opts.allow_dev_urls = true;

    let joiner = ShareJoinSession::join_and_sync(join_opts, |_| {})
        .await
        .expect("joiner online");
    wait_for_file_bytes(&join_file, &v1, Duration::from_secs(20)).await;
    wait_for_server_blob_count(&server.data_dir, 1, Duration::from_secs(20)).await;

    // Joiner goes offline; host updates the single 700 KiB file; server stores v2; host exits.
    joiner.shutdown().await;
    let v2 = deterministic_bytes(700 * 1024, 22);
    std::fs::write(&host_file, &v2).unwrap();
    wait_for_server_blob_count(&server.data_dir, 2, Duration::from_secs(25)).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    host.shutdown().await;

    // Joiner resumes while host is offline and receives v2 from the server.
    let mut resume_opts = ShareJoinOptions::new(None, ContentTarget::File(join_file.clone()));
    resume_opts.name = Some("srv-file-joiner".into());
    resume_opts.state_dir = Some(join_state.clone());
    resume_opts.discovery = discovery.clone();
    resume_opts.iroh_net = Some(iroh_net.clone());
    resume_opts.allow_dev_urls = true;

    let resumed = ShareJoinSession::join_and_sync(resume_opts, |_| {})
        .await
        .expect("resumed single-file joiner");
    wait_for_file_bytes(&join_file, &v2, Duration::from_secs(25)).await;

    resumed.shutdown().await;
    drop(server);
}

/// 3. Host runs `deposit_offline` on dir (small + 700 KiB file) with `max_uses = Some(1)` and exits;
/// joiner #1 runs `join_auto` with `<server_url>/#inv1...` -> receives all files with exact bytes;
/// joiner #2 runs `join_auto` with same invite -> fails closed (`Gone`).
#[tokio::test(flavor = "multi_thread")]
async fn offline_pickup_dir_with_large_file_and_max_uses_enforcement() {
    let env = IsolatedEnv::new("offline-dir-max-uses").await;
    let (_relay, relay_url) = local_relay().await;
    let relay_as_url: Url = relay_url.to_string().parse().expect("relay url");
    let server = spawn_test_server(env.path("server-data"), relay_as_url).await;

    let host_dir = env.path("host-dir");
    let host_state = env.path("host-state");
    std::fs::create_dir_all(&host_dir).unwrap();

    let small_bytes = b"hello offline pickup!\n".to_vec();
    let large_bytes = deterministic_bytes(700 * 1024, 33);
    std::fs::write(host_dir.join("hello.txt"), &small_bytes).unwrap();
    std::fs::write(host_dir.join("large.bin"), &large_bytes).unwrap();

    let mut host_opts = ShareHostOptions::new(ContentTarget::Dir(host_dir.clone()));
    host_opts.name = Some("offline-dir".into());
    host_opts.state_dir = Some(host_state);
    host_opts.server_url = Some(server.url.clone());
    host_opts.server_token = Some(Zeroizing::new(TEST_ADMIN_TOKEN.to_string()));
    host_opts.allow_dev_urls = true;
    host_opts.max_uses = Some(1);

    let deposited = ShareHostSession::deposit_offline(host_opts)
        .await
        .expect("deposit offline dir pickup");
    assert!(deposited.invite_link.contains("/#inv1"));
    assert!(deposited.offline);
    assert!(deposited.pickup_id.is_some());

    // Joiner #1 claims via `<server_url>/#inv1...` (no explicit server_url needed).
    let j1_dir = env.path("joiner1-dir");
    let j1_state = env.path("joiner1-state");
    std::fs::create_dir_all(&j1_dir).unwrap();
    let mut j1_opts = ShareJoinOptions::new(
        Some(deposited.invite_link.clone()),
        ContentTarget::Dir(j1_dir.clone()),
    );
    j1_opts.state_dir = Some(j1_state);
    j1_opts.allow_dev_urls = true;

    let outcome = ShareJoinSession::join_auto(j1_opts, |_| {})
        .await
        .expect("joiner #1 claim should succeed");
    match outcome {
        ShareJoinOutcome::OfflinePickedUp(summary) => {
            assert_eq!(summary.file_count, 2);
            assert_eq!(summary.blob_count, 1);
            assert_eq!(summary.remaining_uses, Some(0));
        }
        ShareJoinOutcome::Live(_) => panic!("expected OfflinePickedUp outcome"),
    }

    assert_eq!(std::fs::read(j1_dir.join("hello.txt")).unwrap(), small_bytes);
    assert_eq!(
        blake3_hex(&std::fs::read(j1_dir.join("large.bin")).unwrap()),
        blake3_hex(&large_bytes)
    );

    // Joiner #2 attempts to claim the same max_uses=1 pickup -> fails closed with Gone (or NotFound
    // if immediately reaped on exhaustion).
    let j2_dir = env.path("joiner2-dir");
    let j2_state = env.path("joiner2-state");
    std::fs::create_dir_all(&j2_dir).unwrap();
    let mut j2_opts = ShareJoinOptions::new(
        Some(deposited.invite_link.clone()),
        ContentTarget::Dir(j2_dir.clone()),
    );
    j2_opts.state_dir = Some(j2_state);
    j2_opts.allow_dev_urls = true;

    let err = ShareJoinSession::join_auto(j2_opts, |_| {})
        .await
        .err()
        .expect("second joiner must fail closed on max_uses=1 pickup");
    assert!(
        matches!(
            err,
            ShareJoinError::Pickup(PickupClientError::Gone(_))
                | ShareJoinError::InvalidInvite(_)
        ),
        "expected Gone or exhausted InvalidInvite, got {err:?}"
    );
    assert_eq!(std::fs::read_dir(&j2_dir).unwrap().count(), 0);

    drop(server);
}

/// 4. Host deposits single 700 KiB file; joiner passes bare `inv1...` + `server_url` resolved
/// from `config.toml` under isolated `RIFTPIPE_CONFIG_DIR` -> materializes single file with exact bytes.
#[tokio::test(flavor = "multi_thread")]
async fn offline_pickup_single_large_file_via_bare_inv1_and_config_server() {
    let env = IsolatedEnv::new("offline-file-bare-inv1").await;
    let (_relay, relay_url) = local_relay().await;
    let relay_as_url: Url = relay_url.to_string().parse().expect("relay url");
    let server = spawn_test_server(env.path("server-data"), relay_as_url).await;

    // Persist server URL in isolated `config.toml`.
    let cfg = UserConfig {
        server: ServerUserConfig {
            url: Some(server.url.clone()),
            token: None,
            allow_dev_urls: true,
        },
    };
    save_user_config_to(&user_config_path(), &cfg).expect("save isolated config.toml");

    let host_dir = env.path("host-dir");
    let host_state = env.path("host-state");
    std::fs::create_dir_all(&host_dir).unwrap();
    let host_file = host_dir.join("archive.bin");
    let large_bytes = deterministic_bytes(700 * 1024, 44);
    std::fs::write(&host_file, &large_bytes).unwrap();

    let mut host_opts = ShareHostOptions::new(ContentTarget::File(host_file));
    host_opts.name = Some("offline-single-file".into());
    host_opts.state_dir = Some(host_state);
    host_opts.server_url = Some(server.url.clone());
    host_opts.server_token = Some(Zeroizing::new(TEST_ADMIN_TOKEN.to_string()));
    host_opts.allow_dev_urls = true;

    let deposited = ShareHostSession::deposit_offline(host_opts)
        .await
        .expect("deposit single-file offline pickup");
    let (_, bare_inv1) = deposited
        .invite_link
        .rsplit_once('#')
        .expect("invite_link has #inv1 fragment");
    assert!(bare_inv1.starts_with("inv1"));

    // Resolve server URL from isolated `config.toml` just like the CLI does.
    let loaded_cfg = load_user_config().expect("load isolated config.toml");
    let resolved_url = resolve_server_url(
        None,
        false,
        None,
        &loaded_cfg,
        loaded_cfg.server.allow_dev_urls,
    )
    .expect("resolve server url from config.toml");
    assert_eq!(resolved_url.as_deref(), Some(server.url.as_str()));

    let join_dir = env.path("join-dir");
    let join_state = env.path("join-state");
    std::fs::create_dir_all(&join_dir).unwrap();
    let dest_file = join_dir.join("archive.bin");

    let mut join_opts = ShareJoinOptions::new(
        Some(bare_inv1.to_string()),
        ContentTarget::File(dest_file.clone()),
    );
    join_opts.server_url = resolved_url;
    join_opts.allow_dev_urls = loaded_cfg.server.allow_dev_urls;
    join_opts.state_dir = Some(join_state);

    let outcome = ShareJoinSession::join_auto(join_opts, |_| {})
        .await
        .expect("claim bare inv1 via config server");
    match outcome {
        ShareJoinOutcome::OfflinePickedUp(summary) => {
            assert_eq!(summary.file_count, 1);
            assert_eq!(summary.blob_count, 1);
        }
        ShareJoinOutcome::Live(_) => panic!("expected OfflinePickedUp"),
    }

    assert_eq!(
        blake3_hex(&std::fs::read(&dest_file).unwrap()),
        blake3_hex(&large_bytes)
    );

    drop(server);
}

/// 5. Host deposits pickup, calls `revoke_offline_share` (using sealed `revoke_secret`,
/// no admin token), joiner fails closed (`NotFound`).
#[tokio::test(flavor = "multi_thread")]
async fn offline_pickup_host_revocation() {
    let env = IsolatedEnv::new("offline-revoke").await;
    let (_relay, relay_url) = local_relay().await;
    let relay_as_url: Url = relay_url.to_string().parse().expect("relay url");
    let server = spawn_test_server(env.path("server-data"), relay_as_url).await;

    let host_dir = env.path("host-dir");
    let host_state = env.path("host-state");
    std::fs::create_dir_all(&host_dir).unwrap();
    std::fs::write(host_dir.join("secret.txt"), b"revoke me\n").unwrap();

    let mut host_opts = ShareHostOptions::new(ContentTarget::Dir(host_dir));
    host_opts.name = Some("revokable-offline".into());
    host_opts.state_dir = Some(host_state.clone());
    host_opts.server_url = Some(server.url.clone());
    host_opts.server_token = Some(Zeroizing::new(TEST_ADMIN_TOKEN.to_string()));
    host_opts.allow_dev_urls = true;

    let deposited = ShareHostSession::deposit_offline(host_opts)
        .await
        .expect("deposit pickup");

    // Revoke using only the sealed `revoke_secret` persisted in ShareMetadata (no admin token).
    let meta = ShareMetadata::load(&host_state)
        .expect("load host ShareMetadata")
        .expect("host ShareMetadata exists");
    assert!(meta.sealed_revoke_secret.is_some());
    let revoked = revoke_offline_share(&meta, None, true)
        .await
        .expect("revoke_offline_share should succeed");
    assert!(
        revoked,
        "expected share to have an active offline pickup to revoke"
    );

    // Joiner must fail closed with NotFound -> InvalidInvite for embedded URL.
    let join_dir = env.path("join-dir");
    let join_state = env.path("join-state");
    std::fs::create_dir_all(&join_dir).unwrap();
    let mut join_opts = ShareJoinOptions::new(
        Some(deposited.invite_link.clone()),
        ContentTarget::Dir(join_dir.clone()),
    );
    join_opts.state_dir = Some(join_state);
    join_opts.allow_dev_urls = true;

    let err = ShareJoinSession::join_auto(join_opts, |_| {})
        .await
        .err()
        .expect("joiner must fail closed after host revocation");
    assert!(
        matches!(err, ShareJoinError::InvalidInvite(_)),
        "expected InvalidInvite (NotFound on embedded URL), got {err:?}"
    );
    assert_eq!(std::fs::read_dir(&join_dir).unwrap().count(), 0);

    drop(server);
}

/// 6. Corrupt 1 byte of `envelope.enc` (case A) and 1 byte of a blob chunk `.bin` (case B)
/// directly in `LocalDirStorage` -> joiner fails closed with AEAD error and writes **zero**
/// files to destination directory.
#[tokio::test(flavor = "multi_thread")]
async fn offline_pickup_server_ciphertext_tamper_fails_closed() {
    let env = IsolatedEnv::new("offline-tamper").await;
    let (_relay, relay_url) = local_relay().await;
    let relay_as_url: Url = relay_url.to_string().parse().expect("relay url");
    let server = spawn_test_server(env.path("server-data"), relay_as_url).await;

    let host_dir = env.path("host-dir");
    std::fs::create_dir_all(&host_dir).unwrap();
    std::fs::write(host_dir.join("small.txt"), b"do not materialize on tamper\n").unwrap();
    std::fs::write(host_dir.join("big.bin"), deterministic_bytes(700 * 1024, 66)).unwrap();

    // Case A: tamper with `envelope.enc`.
    let mut host_a = ShareHostOptions::new(ContentTarget::Dir(host_dir.clone()));
    host_a.state_dir = Some(env.path("host-state-a"));
    host_a.server_url = Some(server.url.clone());
    host_a.server_token = Some(Zeroizing::new(TEST_ADMIN_TOKEN.to_string()));
    host_a.allow_dev_urls = true;

    let dep_a = ShareHostSession::deposit_offline(host_a)
        .await
        .expect("deposit pickup A");
    let pickup_id_a = dep_a.pickup_id.as_deref().expect("pickup_id A");
    let env_path = server
        .data_dir
        .join("pickups")
        .join(pickup_id_a)
        .join("envelope.enc");
    flip_one_byte(&env_path);

    let dest_a = env.path("dest-a");
    std::fs::create_dir_all(&dest_a).unwrap();
    let mut join_a = ShareJoinOptions::new(
        Some(dep_a.invite_link.clone()),
        ContentTarget::Dir(dest_a.clone()),
    );
    join_a.state_dir = Some(env.path("join-state-a"));
    join_a.allow_dev_urls = true;

    let err_a = ShareJoinSession::join_auto(join_a, |_| {})
        .await
        .err()
        .expect("tampered envelope.enc must fail closed");
    assert!(
        matches!(
            err_a,
            ShareJoinError::Pickup(PickupClientError::Crypto(PickupError::DecryptFailed))
        ),
        "expected AEAD DecryptFailed for tampered envelope, got {err_a:?}"
    );
    assert_eq!(
        std::fs::read_dir(&dest_a).unwrap().count(),
        0,
        "dest_a must contain zero files after envelope tamper"
    );

    // Case B: tamper with a blob chunk `.bin`.
    let mut host_b = ShareHostOptions::new(ContentTarget::Dir(host_dir.clone()));
    host_b.state_dir = Some(env.path("host-state-b"));
    host_b.server_url = Some(server.url.clone());
    host_b.server_token = Some(Zeroizing::new(TEST_ADMIN_TOKEN.to_string()));
    host_b.allow_dev_urls = true;

    let dep_b = ShareHostSession::deposit_offline(host_b)
        .await
        .expect("deposit pickup B");
    let pickup_id_b = dep_b.pickup_id.as_deref().expect("pickup_id B");
    let blobs_root = server
        .data_dir
        .join("pickups")
        .join(pickup_id_b)
        .join("blobs");
    let chunk_path = find_first_file_matching(&blobs_root, |p| {
        p.extension().and_then(|e| e.to_str()) == Some("bin")
    })
    .expect("deposited pickup B must have at least one blob chunk .bin");
    flip_one_byte(&chunk_path);

    let dest_b = env.path("dest-b");
    std::fs::create_dir_all(&dest_b).unwrap();
    let mut join_b = ShareJoinOptions::new(
        Some(dep_b.invite_link.clone()),
        ContentTarget::Dir(dest_b.clone()),
    );
    join_b.state_dir = Some(env.path("join-state-b"));
    join_b.allow_dev_urls = true;

    let err_b = ShareJoinSession::join_auto(join_b, |_| {})
        .await
        .err()
        .expect("tampered blob chunk must fail closed");
    assert!(
        matches!(
            err_b,
            ShareJoinError::Pickup(PickupClientError::Crypto(PickupError::DecryptFailed))
        ),
        "expected AEAD DecryptFailed for tampered blob chunk, got {err_b:?}"
    );
    assert_eq!(
        std::fs::read_dir(&dest_b).unwrap().count(),
        0,
        "dest_b must contain zero files (not even small.txt) after blob chunk tamper"
    );

    drop(server);
}

/// 7. User has default `config.toml` server, joins an online host via bare `inv1.` -> server
/// returns `404` on pickup check -> joiner falls through seamlessly to live P2P `inv1.` onboarding.
#[tokio::test(flavor = "multi_thread")]
async fn bare_online_inv1_falls_through_when_config_server_returns_404() {
    let env = IsolatedEnv::new("bare-inv1-fallthrough").await;
    let (_relay, relay_url) = local_relay().await;
    let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn local pkarr");
    let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());

    let relay_as_url: Url = relay_url.to_string().parse().expect("relay url");
    let server = spawn_test_server(env.path("server-data"), relay_as_url).await;

    // Configure default server in isolated `config.toml`.
    let cfg = UserConfig {
        server: ServerUserConfig {
            url: Some(server.url.clone()),
            token: None,
            allow_dev_urls: true,
        },
    };
    save_user_config_to(&user_config_path(), &cfg).expect("save isolated config.toml");

    let host_dir = env.path("host-dir");
    let host_state = env.path("host-state");
    let join_dir = env.path("join-dir");
    let join_state = env.path("join-state");
    std::fs::create_dir_all(&host_dir).unwrap();
    std::fs::create_dir_all(&join_dir).unwrap();
    std::fs::write(host_dir.join("live.txt"), b"p2p fallthrough works\n").unwrap();

    // Host starts a normal P2P online share (no server attached -> bare `inv1...`).
    let mut host_opts = ShareHostOptions::new(ContentTarget::Dir(host_dir));
    host_opts.name = Some("p2p-live-host".into());
    host_opts.auto_approve = true;
    host_opts.state_dir = Some(host_state);
    host_opts.discovery = discovery.clone();
    host_opts.iroh_net = Some(iroh_net.clone());

    let host = ShareHostSession::start(host_opts)
        .await
        .expect("start online P2P host");
    let invite_link = host.info().invite_link.clone();
    assert!(invite_link.starts_with("inv1"));

    // Joiner resolves default server from `config.toml` and calls `join_auto` with bare `inv1...`.
    let loaded_cfg = load_user_config().expect("load isolated config.toml");
    let resolved_url = resolve_server_url(
        None,
        false,
        None,
        &loaded_cfg,
        loaded_cfg.server.allow_dev_urls,
    )
    .expect("resolve config server url");

    let mut join_opts =
        ShareJoinOptions::new(Some(invite_link), ContentTarget::Dir(join_dir.clone()));
    join_opts.server_url = resolved_url;
    join_opts.allow_dev_urls = loaded_cfg.server.allow_dev_urls;
    join_opts.name = Some("p2p-live-joiner".into());
    join_opts.state_dir = Some(join_state);
    join_opts.discovery = discovery.clone();
    join_opts.iroh_net = Some(iroh_net.clone());

    let outcome = ShareJoinSession::join_auto(join_opts, |_| {})
        .await
        .expect("join_auto should fall through 404 to live P2P");
    let session = match outcome {
        ShareJoinOutcome::Live(s) => s,
        ShareJoinOutcome::OfflinePickedUp(_) => {
            panic!("expected Live fallback, got OfflinePickedUp")
        }
    };

    wait_for_file_bytes(
        &join_dir.join("live.txt"),
        b"p2p fallthrough works\n",
        Duration::from_secs(20),
    )
    .await;

    session.shutdown().await;
    host.shutdown().await;
    drop(server);
}
