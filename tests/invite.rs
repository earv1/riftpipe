//! Hermetic end-to-end tests for native [`InviteHost`] <-> [`InviteJoiner`] over an in-process
//! plain-HTTP `iroh_relay::server::Server` and [`LocalPkarrRelay`]. Nothing leaves 127.0.0.1.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::time::Duration;

use iroh::RelayUrl;
use iroh_relay::server::{RelayConfig, Server, ServerConfig};
use riftpipe::net::pkarr_relay::LocalPkarrRelay;
use riftpipe::net::rendezvous::DiscoveryConfig;
use riftpipe::net::transport::IrohNet;
use riftpipe::security::auth_store;
use riftpipe::security::invite::{
    create_invite_on_disk, load_auth_session, now_ms, revoke_invite_on_disk, InviteHost, InviteHostConfig,
    InviteJoinConfig, InviteJoiner,
};
use riftpipe::sync::mesh::decode_ticket;
use riftpipe_core::security::auth_session::{AuthConfig, AuthSession};
use riftpipe_core::security::crypto::BoardSecret;
use riftpipe_core::security::epoch::AccessMode;
use riftpipe_core::security::identity::{BoardBinding, DeviceKey, Role};
use riftpipe_core::security::invite::{InviteOutcome, INVITE_TTL_MS};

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

fn temp_board_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("riftpipe-invite-e2e-{tag}-{}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn init_restricted_board(dir: &std::path::Path) -> (BoardSecret, DeviceKey, AuthSession) {
    let founder = DeviceKey::generate();
    let board = BoardSecret::generate_bound(founder.id());
    let mut auth = AuthSession::new(AuthConfig::native());
    auth.set_identity(clone_key(&founder), true, None);
    let _ = auth.set_board(BoardBinding::from_secret(&board));
    auth.claim_self().expect("claim_self as founder");
    let topic = board.topic();
    let path = auth_store::auth_path(dir, &topic);
    let announces = auth.epochs().map(|b| b.announces()).unwrap_or(&[]);
    auth_store::save(&path, &topic, &founder, auth.trust_entries(), announces).expect("save auth.state");
    (board, founder, auth)
}

fn hermetic_net(relay_url: &RelayUrl, pkarr_url: &str) -> (DiscoveryConfig, IrohNet) {
    let mut discovery = DiscoveryConfig::default();
    discovery.pkarr_relays = Some(vec![pkarr_url.to_string()]);
    let iroh_net = IrohNet {
        relay: Some(relay_url.clone()),
        pkarr: Some(pkarr_url.parse().expect("pkarr url")),
    };
    (discovery, iroh_net)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invite_host_and_joiner_approve_restricted_board() {
    let (_relay, relay_url) = local_relay().await;
    let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn local pkarr relay");
    let dir = temp_board_dir("approve");
    let (board, founder, auth) = init_restricted_board(&dir);
    let (discovery, iroh_net) = hermetic_net(&relay_url, &pkarr.url());

    let (link, _rec) = create_invite_on_disk(
        &dir,
        &board,
        &auth,
        &founder,
        INVITE_TTL_MS,
        Some("bob"),
        Some("project board"),
        Some("founder"),
        now_ms(),
    )
    .expect("create invite");
    let encoded_link = link.encode();

    tokio::time::timeout(Duration::from_secs(30), async {
        let host = InviteHost::start(InviteHostConfig {
            dir: dir.clone(),
            board: board.clone(),
            exts: Vec::new(),
            discovery: discovery.clone(),
            iroh_net: Some(iroh_net.clone()),
            endpoint_key: None,
            device_key: Some(clone_key(&founder)),
            by_name: "founder".into(),
            grant_notify: None,
        })
        .await
        .expect("start InviteHost");

        let mut req_rx = host.subscribe_requests();

        let joiner_key = DeviceKey::generate();
        let joiner_id = joiner_key.id();
        let joiner = InviteJoiner::start(InviteJoinConfig {
            link: encoded_link,
            name: "bob".into(),
            device_key: joiner_key,
            discovery,
            iroh_net: Some(iroh_net),
        })
        .await
        .expect("start InviteJoiner");

        let joiner_code = joiner.safety_code().to_string();
        assert!(!joiner_code.is_empty(), "safety_code is surfaced immediately");

        let wait_handle = tokio::spawn(async move { joiner.wait().await });

        // Wait until the host receives bob's pending request.
        let pending = loop {
            if let Some(p) = req_rx.borrow().iter().find(|r| r.device == joiner_id).cloned() {
                break p;
            }
            req_rx.changed().await.expect("req_rx open");
        };
        assert_eq!(pending.name, "bob");
        assert_eq!(
            pending.safety_code, joiner_code,
            "host and joiner must display the exact same safety code"
        );

        let approved = host
            .approve(joiner_id, Some("founder"))
            .await
            .expect("approve joiner");
        assert!(approved, "pending request should be approved");

        let outcome = wait_handle.await.expect("joiner task");
        match outcome {
            InviteOutcome::Approved { link, by_name } => {
                assert_eq!(by_name, "founder");
                let decoded = decode_ticket(&link).expect("approved link decodes as TicketV2");
                assert_eq!(decoded.board, board, "sealed board ticket matches board secret");
                assert_eq!(decoded.addr.id, host.endpoint_addr().id);
            }
            other => panic!("expected Approved, got {other:?}"),
        }

        // Verify TrustLog grant persisted on disk in auth.state.
        let reloaded = load_auth_session(&dir, &board, &founder).expect("reload auth.state");
        assert_eq!(reloaded.mode(), AccessMode::Restricted);
        assert_eq!(
            reloaded.trust().role(&joiner_id),
            Some(Role::Member),
            "approved device must be persisted as Role::Member in TrustLog"
        );

        host.shutdown().await;
    })
    .await
    .expect("approve flow within 30s");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invite_host_and_joiner_deny() {
    let (_relay, relay_url) = local_relay().await;
    let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn local pkarr relay");
    let dir = temp_board_dir("deny");
    let (board, founder, auth) = init_restricted_board(&dir);
    let (discovery, iroh_net) = hermetic_net(&relay_url, &pkarr.url());

    let (link, _rec) = create_invite_on_disk(
        &dir,
        &board,
        &auth,
        &founder,
        INVITE_TTL_MS,
        None,
        None,
        Some("founder"),
        now_ms(),
    )
    .expect("create invite");

    tokio::time::timeout(Duration::from_secs(30), async {
        let host = InviteHost::start(InviteHostConfig {
            dir: dir.clone(),
            board: board.clone(),
            exts: Vec::new(),
            discovery: discovery.clone(),
            iroh_net: Some(iroh_net.clone()),
            endpoint_key: None,
            device_key: Some(clone_key(&founder)),
            by_name: "founder".into(),
            grant_notify: None,
        })
        .await
        .expect("start InviteHost");

        let mut req_rx = host.subscribe_requests();

        let joiner_key = DeviceKey::generate();
        let joiner_id = joiner_key.id();
        let joiner = InviteJoiner::start(InviteJoinConfig {
            link: link.encode(),
            name: "mallory".into(),
            device_key: joiner_key,
            discovery,
            iroh_net: Some(iroh_net),
        })
        .await
        .expect("start InviteJoiner");

        let wait_handle = tokio::spawn(async move { joiner.wait().await });

        loop {
            if req_rx.borrow().iter().any(|r| r.device == joiner_id) {
                break;
            }
            req_rx.changed().await.expect("req_rx open");
        }

        let denied = host.deny(joiner_id, Some("founder")).await.expect("deny joiner");
        assert!(denied);

        let outcome = wait_handle.await.expect("joiner task");
        assert_eq!(
            outcome,
            InviteOutcome::Denied {
                by_name: "founder".into()
            }
        );

        let reloaded = load_auth_session(&dir, &board, &founder).expect("reload auth.state");
        assert_eq!(
            reloaded.trust().role(&joiner_id),
            None,
            "denied device must not be granted in TrustLog"
        );

        host.shutdown().await;
    })
    .await
    .expect("deny flow within 30s");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invite_host_and_joiner_revoke() {
    let (_relay, relay_url) = local_relay().await;
    let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("spawn local pkarr relay");
    let dir = temp_board_dir("revoke");
    let (board, founder, auth) = init_restricted_board(&dir);
    let (discovery, iroh_net) = hermetic_net(&relay_url, &pkarr.url());

    let (link, _rec) = create_invite_on_disk(
        &dir,
        &board,
        &auth,
        &founder,
        INVITE_TTL_MS,
        None,
        None,
        Some("founder"),
        now_ms(),
    )
    .expect("create invite");

    tokio::time::timeout(Duration::from_secs(30), async {
        let host = InviteHost::start(InviteHostConfig {
            dir: dir.clone(),
            board: board.clone(),
            exts: Vec::new(),
            discovery: discovery.clone(),
            iroh_net: Some(iroh_net.clone()),
            endpoint_key: None,
            device_key: Some(clone_key(&founder)),
            by_name: "founder".into(),
            grant_notify: None,
        })
        .await
        .expect("start InviteHost");

        let mut req_rx = host.subscribe_requests();

        let joiner_key = DeviceKey::generate();
        let joiner_id = joiner_key.id();
        let joiner = InviteJoiner::start(InviteJoinConfig {
            link: link.encode(),
            name: "carol".into(),
            device_key: joiner_key,
            discovery,
            iroh_net: Some(iroh_net),
        })
        .await
        .expect("start InviteJoiner");

        let wait_handle = tokio::spawn(async move { joiner.wait().await });

        loop {
            if req_rx.borrow().iter().any(|r| r.device == joiner_id) {
                break;
            }
            req_rx.changed().await.expect("req_rx open");
        }

        // Revoke on disk and wake the host so it broadcasts Revoked and closes the channel.
        let revoked = revoke_invite_on_disk(&dir, &board, &auth, &founder, &link.id(), now_ms()).expect("revoke on disk");
        assert!(revoked);
        host.wake();

        let outcome = wait_handle.await.expect("joiner task");
        assert_eq!(outcome, InviteOutcome::Revoked);

        host.shutdown().await;
    })
    .await
    .expect("revoke flow within 30s");

    let _ = std::fs::remove_dir_all(&dir);
}
