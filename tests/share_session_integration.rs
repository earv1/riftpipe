//! Hermetic end-to-end integration tests for [`ShareHostSession`] and [`ShareJoinSession`].
//!
//! All tests run exclusively against an in-process loopback `iroh_relay::server::Server` and
//! [`LocalPkarrRelay`] with isolated temp `RIFTPIPE_CONFIG_DIR` and `RIFTPIPE_SECRETS_DIR` —
//! zero external network traffic and zero writes to the user's real home/config directory.

use std::ffi::OsString;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use iroh::RelayUrl;
use iroh_relay::server::{RelayConfig, Server, ServerConfig};
use riftpipe::net::pkarr_relay::LocalPkarrRelay;
use riftpipe::net::rendezvous::DiscoveryConfig;
use riftpipe::net::transport::IrohNet;
use riftpipe::sync::layout::ContentTarget;
use riftpipe::sync::progress::ConvergeOpts;
use riftpipe::sync::share_session::{
    ShareHostOptions, ShareHostSession, ShareJoinError, ShareJoinOptions, ShareJoinSession,
};
use riftpipe::sync::share_control::{list_share_peers, revoke_share_peer};
use riftpipe::sync::ShareMode;
use tokio::sync::{Mutex, OwnedMutexGuard};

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
            "riftpipe-share-session-{label}-{}-{}",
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
    let mut config = ServerConfig::default();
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

async fn wait_for_file_eq(path: &Path, expected: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(got) = std::fs::read_to_string(path) {
            if got == expected {
                return;
            }
        }
        if Instant::now() >= deadline {
            let actual = std::fs::read_to_string(path).ok();
            panic!(
                "timed out waiting for {} == {expected:?}; got {actual:?}",
                path.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn assert_no_metadata_files(dir: &Path) {
    for entry in std::fs::read_dir(dir).expect("read dir") {
        let name = entry.expect("dir entry").file_name();
        let name = name.to_string_lossy();
        assert!(
            !name.starts_with(".riftpipe") && name != ".device" && name != "invites",
            "unexpected metadata entry {name:?} in content directory {}",
            dir.display()
        );
    }
}

/// Test 1: Single-file host + `--once` joiner converge cleanly with zero metadata pollution.
#[tokio::test]
async fn host_and_joiner_single_file_once_converges_cleanly() {
    let env = IsolatedEnv::new("single-file-once").await;

    let host_dir = env.path("host_content");
    let join_dir = env.path("join_content");
    let host_state = env.path("host_state");
    let join_state = env.path("join_state");
    std::fs::create_dir_all(&host_dir).unwrap();
    std::fs::create_dir_all(&join_dir).unwrap();

    let host_file = host_dir.join("notes.md");
    std::fs::write(&host_file, "# Hello Share 5/7\nConverged via --once!\n").unwrap();
    let join_file = join_dir.join("notes.md");

    tokio::time::timeout(Duration::from_secs(60), async {
        let (relay, relay_url) = local_relay().await;
        let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn pkarr");
        let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());

        let mut host_opts = ShareHostOptions::new(ContentTarget::File(host_file.clone()));
        host_opts.name = Some("notes-share".into());
        host_opts.state_dir = Some(host_state.clone());
        host_opts.discovery = discovery.clone();
        host_opts.iroh_net = Some(iroh_net.clone());
        host_opts.ttl_ms = 60_000;
        host_opts.max_uses = Some(1);
        host_opts.auto_approve = true;

        let host = ShareHostSession::start(host_opts)
            .await
            .expect("start single-file ShareHostSession");
        let invite_link = host.info().invite_link.clone();
        assert!(invite_link.starts_with("inv1."));

        let mut join_opts =
            ShareJoinOptions::new(Some(invite_link), ContentTarget::File(join_file.clone()));
        join_opts.name = Some("once-joiner".into());
        join_opts.state_dir = Some(join_state.clone());
        join_opts.discovery = discovery.clone();
        join_opts.iroh_net = Some(iroh_net.clone());
        join_opts.once = true;
        join_opts.converge = ConvergeOpts {
            min_peers: 1,
            quiet_window: Duration::from_millis(300),
            timeout: Some(Duration::from_secs(30)),
        };

        let mut saw_safety_code = false;
        let joiner = ShareJoinSession::join_and_sync(join_opts, |code| {
            saw_safety_code = !code.is_empty();
        })
        .await
        .expect("join single-file share");
        assert!(saw_safety_code, "expected non-empty safety code callback");

        let converge = ConvergeOpts {
            min_peers: 1,
            quiet_window: Duration::from_millis(300),
            timeout: Some(Duration::from_secs(30)),
        };
        let snap = joiner
            .wait_once(&converge)
            .await
            .expect("wait_once should converge cleanly");
        assert!(snap.converged);

        assert_eq!(
            std::fs::read_to_string(&join_file).expect("read joined file"),
            "# Hello Share 5/7\nConverged via --once!\n"
        );
        assert_no_metadata_files(&host_dir);
        assert_no_metadata_files(&join_dir);

        host.shutdown().await;
        drop(pkarr);
        relay.shutdown().await.ok();
    })
    .await
    .expect("test timed out");
}

/// Test 2: Folder bidirectional sync, clean joiner shutdown, offline host edit, and `--resume`.
#[tokio::test]
async fn host_and_joiner_folder_bidirectional_sync_and_resume() {
    let env = IsolatedEnv::new("folder-bidir-resume").await;

    let host_dir = env.path("host_folder");
    let join_dir = env.path("join_folder");
    let host_state = env.path("host_state");
    let join_state = env.path("join_state");
    std::fs::create_dir_all(&host_dir).unwrap();
    std::fs::create_dir_all(&join_dir).unwrap();

    std::fs::write(host_dir.join("alpha.txt"), "from-host-initial\n").unwrap();

    tokio::time::timeout(Duration::from_secs(90), async {
        let (relay, relay_url) = local_relay().await;
        let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn pkarr");
        let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());

        let mut host_opts = ShareHostOptions::new(ContentTarget::Dir(host_dir.clone()));
        host_opts.name = Some("docs-folder".into());
        host_opts.state_dir = Some(host_state.clone());
        host_opts.discovery = discovery.clone();
        host_opts.iroh_net = Some(iroh_net.clone());
        host_opts.ttl_ms = 60_000;
        host_opts.max_uses = Some(1);
        host_opts.auto_approve = true;

        let host = ShareHostSession::start(host_opts)
            .await
            .expect("start folder ShareHostSession");
        let invite_link = host.info().invite_link.clone();

        let mut join_opts =
            ShareJoinOptions::new(Some(invite_link), ContentTarget::Dir(join_dir.clone()));
        join_opts.name = Some("laptop-joiner".into());
        join_opts.state_dir = Some(join_state.clone());
        join_opts.discovery = discovery.clone();
        join_opts.iroh_net = Some(iroh_net.clone());

        let joiner = ShareJoinSession::join_and_sync(join_opts, |_| {})
            .await
            .expect("join folder share");

        // Host -> Joiner
        wait_for_file_eq(
            &join_dir.join("alpha.txt"),
            "from-host-initial\n",
            Duration::from_secs(20),
        )
        .await;

        // Joiner -> Host
        std::fs::write(join_dir.join("beta.txt"), "from-joiner-live\n").unwrap();
        wait_for_file_eq(
            &host_dir.join("beta.txt"),
            "from-joiner-live\n",
            Duration::from_secs(20),
        )
        .await;

        // Shut down joiner, make an offline edit on host, then resume joiner without invite link.
        joiner.shutdown().await;
        std::fs::write(host_dir.join("gamma.txt"), "written-while-joiner-offline\n").unwrap();

        let mut resume_opts = ShareJoinOptions::new(None, ContentTarget::Dir(join_dir.clone()));
        resume_opts.state_dir = Some(join_state.clone());
        resume_opts.discovery = discovery.clone();
        resume_opts.iroh_net = Some(iroh_net.clone());

        let resumed = ShareJoinSession::join_and_sync(resume_opts, |_| {
            panic!("safety code callback must not be invoked on --resume");
        })
        .await
        .expect("resume folder share");

        wait_for_file_eq(
            &join_dir.join("gamma.txt"),
            "written-while-joiner-offline\n",
            Duration::from_secs(20),
        )
        .await;

        assert_eq!(
            std::fs::read_to_string(join_dir.join("alpha.txt")).unwrap(),
            "from-host-initial\n"
        );
        assert_eq!(
            std::fs::read_to_string(join_dir.join("beta.txt")).unwrap(),
            "from-joiner-live\n"
        );
        assert_no_metadata_files(&host_dir);
        assert_no_metadata_files(&join_dir);

        resumed.shutdown().await;
        host.shutdown().await;
        drop(pkarr);
        relay.shutdown().await.ok();
    })
    .await
    .expect("test timed out");
}

/// Test 3: Single-use invite (`max_uses = Some(1)`) approves the first joiner and rejects a second.
#[tokio::test]
async fn single_use_invite_rejects_second_joiner() {
    let env = IsolatedEnv::new("single-use-reject").await;

    let host_dir = env.path("host_dir");
    let j1_dir = env.path("j1_dir");
    let j2_dir = env.path("j2_dir");
    let host_state = env.path("host_state");
    let j1_state = env.path("j1_state");
    let j2_state = env.path("j2_state");
    std::fs::create_dir_all(&host_dir).unwrap();
    std::fs::create_dir_all(&j1_dir).unwrap();
    std::fs::create_dir_all(&j2_dir).unwrap();
    std::fs::write(host_dir.join("secret.txt"), "one-time-only\n").unwrap();

    tokio::time::timeout(Duration::from_secs(60), async {
        let (relay, relay_url) = local_relay().await;
        let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn pkarr");
        let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());

        let mut host_opts = ShareHostOptions::new(ContentTarget::Dir(host_dir.clone()));
        host_opts.name = Some("single-use-share".into());
        host_opts.state_dir = Some(host_state.clone());
        host_opts.discovery = discovery.clone();
        host_opts.iroh_net = Some(iroh_net.clone());
        // Short TTL so even if the invite channel is closed after use 1, joiner 2 settles quickly.
        host_opts.ttl_ms = 5_000;
        host_opts.max_uses = Some(1);
        host_opts.auto_approve = true;

        let host = ShareHostSession::start(host_opts)
            .await
            .expect("start host");
        let invite_link = host.info().invite_link.clone();

        // First joiner redeems and syncs successfully.
        let mut j1_opts =
            ShareJoinOptions::new(Some(invite_link.clone()), ContentTarget::Dir(j1_dir.clone()));
        j1_opts.name = Some("joiner-1".into());
        j1_opts.state_dir = Some(j1_state.clone());
        j1_opts.discovery = discovery.clone();
        j1_opts.iroh_net = Some(iroh_net.clone());

        let j1 = ShareJoinSession::join_and_sync(j1_opts, |_| {})
            .await
            .expect("first joiner should be approved");
        wait_for_file_eq(
            &j1_dir.join("secret.txt"),
            "one-time-only\n",
            Duration::from_secs(15),
        )
        .await;

        // Second joiner attempting the same single-use invite must fail.
        let mut j2_opts =
            ShareJoinOptions::new(Some(invite_link), ContentTarget::Dir(j2_dir.clone()));
        j2_opts.name = Some("joiner-2".into());
        j2_opts.state_dir = Some(j2_state.clone());
        j2_opts.discovery = discovery.clone();
        j2_opts.iroh_net = Some(iroh_net.clone());

        let err = ShareJoinSession::redeem_invite(&j2_opts, |_| {})
            .await
            .expect_err("second joiner must be rejected on single-use invite");
        assert!(
            matches!(err, ShareJoinError::Denied(_) | ShareJoinError::Expired),
            "expected Denied or Expired for exhausted single-use invite, got {err:?}"
        );

        j1.shutdown().await;
        host.shutdown().await;
        drop(pkarr);
        relay.shutdown().await.ok();
    })
    .await
    .expect("test timed out");
}

/// Test 4: `--mode drop` fails closed on invalid options (single-file target or `max_uses != 1`)
/// before touching state on disk.
#[tokio::test]
async fn drop_mode_invalid_options_fail_closed() {
    let env = IsolatedEnv::new("drop-invalid-options").await;
    let host_dir = env.path("host_dir");
    let host_file = env.path("host_file.txt");
    let state_dir = env.path("state_dir");
    std::fs::create_dir_all(&host_dir).unwrap();
    std::fs::write(&host_file, b"hello").unwrap();

    // File target rejected
    let mut file_opts = ShareHostOptions::new(ContentTarget::File(host_file.clone()));
    file_opts.mode = ShareMode::Drop;
    file_opts.state_dir = Some(state_dir.clone());
    let err = ShareHostSession::start(file_opts)
        .await
        .err()
        .expect("file target must fail closed for drop mode");
    assert!(err.contains("directory"), "unexpected err: {err}");

    // max_uses != Some(1) rejected
    for bad_uses in [Some(2), None] {
        let mut opts = ShareHostOptions::new(ContentTarget::Dir(host_dir.clone()));
        opts.mode = ShareMode::Drop;
        opts.max_uses = bad_uses;
        opts.state_dir = Some(state_dir.clone());
        let err = ShareHostSession::start(opts)
            .await
            .err()
            .expect("multi-use drop invite must fail closed");
        assert!(err.contains("max-uses 1"), "unexpected err: {err}");

        let mut prep_opts = ShareHostOptions::new(ContentTarget::Dir(host_dir.clone()));
        prep_opts.mode = ShareMode::Drop;
        prep_opts.max_uses = bad_uses;
        prep_opts.state_dir = Some(state_dir.clone());
        assert!(
            ShareHostSession::prepare_for_service(prep_opts)
                .await
                .is_err(),
            "prepare_for_service must also fail closed for max_uses={bad_uses:?}"
        );
    }

    assert!(
        !state_dir.exists(),
        "fail-closed mode check must not create state_dir"
    );
}

/// Test 5: Live peer revocation rotates epoch and blocks subsequent host writes from syncing to the revoked joiner.
#[tokio::test]
async fn live_revoke_share_peer_rotates_epoch_and_blocks_further_sync() {
    let env = IsolatedEnv::new("live-revoke").await;
    let host_dir = env.path("host_dir");
    let host_state = env.path("host_state");
    let join_dir = env.path("join_dir");
    let join_state = env.path("join_state");
    std::fs::create_dir_all(&host_dir).unwrap();
    std::fs::create_dir_all(&join_dir).unwrap();
    std::fs::write(host_dir.join("before.txt"), "synced-before-revoke\n").unwrap();

    tokio::time::timeout(Duration::from_secs(60), async {
        let (relay, relay_url) = local_relay().await;
        let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn local pkarr");
        let (discovery, iroh_net) = hermetic_net(&relay_url, pkarr.url());

        let mut host_opts = ShareHostOptions::new(ContentTarget::Dir(host_dir.clone()));
        host_opts.name = Some("live-revoke-share".into());
        host_opts.state_dir = Some(host_state.clone());
        host_opts.discovery = discovery.clone();
        host_opts.iroh_net = Some(iroh_net.clone());
        host_opts.max_uses = Some(1);
        host_opts.auto_approve = true;

        let host = ShareHostSession::start(host_opts)
            .await
            .expect("start host");
        let invite_link = host.info().invite_link.clone();

        let mut join_opts = ShareJoinOptions::new(Some(invite_link), ContentTarget::Dir(join_dir.clone()));
        join_opts.name = Some("revokable-joiner".into());
        join_opts.state_dir = Some(join_state.clone());
        join_opts.discovery = discovery.clone();
        join_opts.iroh_net = Some(iroh_net.clone());

        let joiner = ShareJoinSession::join_and_sync(join_opts, |_| {})
            .await
            .expect("joiner should connect");
        wait_for_file_eq(
            &join_dir.join("before.txt"),
            "synced-before-revoke\n",
            Duration::from_secs(15),
        )
        .await;

        // Find the connected joiner's device ID from the live host peer list.
        let wait_start = Instant::now();
        let member_id = loop {
            if let Ok(snap) = list_share_peers(None, Some(&host_state), None) {
                if let Some(m) = snap.members.iter().find(|m| !m.founder) {
                    break m.device_id.clone();
                }
            }
            assert!(
                wait_start.elapsed() < Duration::from_secs(10),
                "joiner never appeared in live host peer list"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        };

        let outcome = revoke_share_peer(
            &member_id,
            None,
            Some(&host_state),
            None,
            Duration::from_secs(10),
        )
        .await
        .expect("live revoke_share_peer should succeed");
        assert!(outcome.live, "revocation should be live");
        assert_eq!(outcome.device_id, member_id);
        assert_eq!(outcome.new_epoch, outcome.old_epoch + 1);

        // Write a new file on the host after revocation and confirm it does NOT reach the joiner.
        std::fs::write(host_dir.join("after_revoke.txt"), "must-not-sync\n").unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(
            !join_dir.join("after_revoke.txt").exists(),
            "post-revocation host write must not arrive in revoked joiner directory"
        );

        joiner.shutdown().await;
        host.shutdown().await;
        drop(pkarr);
        relay.shutdown().await.ok();
    })
    .await
    .expect("live revoke test timed out");
}
