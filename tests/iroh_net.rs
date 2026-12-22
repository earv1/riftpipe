//! `net::transport::IrohNet` with a local iroh relay and a local pkarr relay in place of n0's: an endpoint
//! homes on the local relay, publishes its address at the local pkarr relay, and a second endpoint dials
//! it by EndpointId alone. Hermetic: nothing leaves 127.0.0.1 (docs/ci.md → Hermetic network).

use std::net::Ipv4Addr;
use std::time::Duration;

use iroh::address_lookup::EndpointInfo;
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
        // `PkarrPublisher` uses `AddrFilter::relay_only()` by default, so an initial publish before
        // `server.online()` learns its home relay can store a valid signed packet with `addrs: []`.
        // Wait until the published record actually carries the local relay URL before dialing.
        while !pkarr
            .get(&server.id())
            .and_then(|pkt| EndpointInfo::from_pkarr_signed_packet(&pkt).ok())
            .is_some_and(|info| info.data.relay_urls().any(|u| u == &relay_url))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let accept = async {
            let incoming = server.accept().await.ok_or_else(|| "endpoint closed".to_string())?;
            incoming.await.map_err(|e| format!("accept: {e:#}"))
        };
        let dial = async {
            client
                .connect(EndpointAddr::new(server.id()), ALPN)
                .await
                .map_err(|e| format!("dial by id alone, resolved at the local pkarr relay: {e:#}"))
        };
        let (_conn, _dialed) = tokio::try_join!(accept, dial).expect("dial and accept");
    })
    .await
    .expect("within 30 s");
}
