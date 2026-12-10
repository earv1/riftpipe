//! `net::transport::IrohNet` with a local iroh relay and a local pkarr relay in place of n0's: an endpoint
//! homes on the local relay, publishes its address at the local pkarr relay, and a second endpoint dials
//! it by EndpointId alone. Hermetic: nothing leaves 127.0.0.1 (docs/ci.md → Hermetic network).

use std::net::Ipv4Addr;
use std::time::Duration;

use iroh::{EndpointAddr, RelayUrl};
use iroh_relay::server::{RelayConfig, Server, ServerConfig};
use riftpipe::net::pkarr_relay::LocalPkarrRelay;
use riftpipe::net::transport::{IrohNet, ALPN};

/// A plain-HTTP iroh relay on 127.0.0.1 (no TLS, no QUIC), like `iroh-relay --dev`.
async fn local_relay() -> (Server, RelayUrl) {
    let mut config = ServerConfig::default();
    config.relay = Some(RelayConfig::new((Ipv4Addr::LOCALHOST, 0)));
    let server = Server::spawn(config).await.expect("spawn relay");
    let url = format!("http://{}", server.http_addr().expect("http addr")).parse().expect("relay url");
    (server, url)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn iroh_net_dials_by_id_over_a_local_relay_and_pkarr() {
    let (_relay, relay_url) = local_relay().await;
    let pkarr = LocalPkarrRelay::spawn("127.0.0.1:0").expect("pkarr relay");
    let net = IrohNet { relay: Some(relay_url.clone()), pkarr: Some(pkarr.url().parse().expect("pkarr url")) };
    tokio::time::timeout(Duration::from_secs(30), async {
        let server = net.builder(true).alpns(vec![ALPN.to_vec()]).bind().await.expect("bind server");
        let client = net.builder(true).bind().await.expect("bind client");
        server.online().await;
        assert_eq!(server.addr().relay_urls().next(), Some(&relay_url), "homes on the local relay");
        while pkarr.get(&server.id()).is_none() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let accept = async {
            let incoming = server.accept().await.expect("incoming");
            incoming.await.expect("accept")
        };
        let dial = client.connect(EndpointAddr::new(server.id()), ALPN);
        let (_conn, dialed) = tokio::join!(accept, dial);
        dialed.expect("dial by id alone, resolved at the local pkarr relay");
    })
    .await
    .expect("within 30 s");
}
