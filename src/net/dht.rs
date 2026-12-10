//! Direct BitTorrent-DHT backend for the board record (native only; browsers
//! can't speak UDP and reach the DHT through pkarr relays instead).
//!
//! A pkarr `SignedPacket` is already a valid BEP-44 mutable item: the signature
//! covers `3:seqi<timestamp µs>e1:v<len>:<dns packet>`, so it goes into the DHT
//! as-is (key = the packet's public key, seq = its timestamp, value = the
//! encoded DNS packet, no salt) and comes back out as the same packet. That is
//! also what pkarr relays store, so a record put here is readable through any
//! DHT-backed relay, and vice versa.
//!
//! **Client-only.** The node binds a random UDP port on 0.0.0.0, resolves the
//! crate's public bootstrap hosts (`router.bittorrent.com`,
//! `dht.transmissionbt.com`, `dht.libtorrent.org`, `relay.pkarr.org`), and only
//! sends queries: a deny-all request filter means it never answers, routes or
//! stores anything for strangers, even after the crate's adaptive mode decides
//! the node is reachable and promotes it to server mode.

use std::sync::Arc;

use iroh::PublicKey;
use iroh_dns::pkarr::{SignedPacket, Timestamp};
use std::net::SocketAddrV4;

use mainline::async_dht::AsyncDht;
use mainline::{Dht, DhtBuilder, MutableItem, RequestFilter, RequestSpecific, ServerSettings};

use super::{anyerr, Result};

/// Refuses every incoming request: we use the DHT, we don't serve it.
#[derive(Clone, Debug)]
struct DenyAll;

impl RequestFilter for DenyAll {
    fn allow_request(&self, _request: &RequestSpecific, _from: SocketAddrV4) -> bool {
        false
    }
}

/// A builder for a client-only node (default bootstrap, deny-all server filter).
fn client_builder() -> DhtBuilder {
    let mut b = Dht::builder();
    b.server_settings(ServerSettings { filter: Box::new(DenyAll), ..Default::default() });
    b
}

/// A client-only BitTorrent-DHT node (bootstraps off the public DHT's default nodes).
pub struct DirectDht(AsyncDht);

impl DirectDht {
    /// Start a client-only DHT node, or `None` (logged) if its UDP socket can't
    /// be bound. Blocking: it resolves the bootstrap hosts — call it from
    /// `spawn_blocking`.
    pub fn start() -> Option<Arc<DirectDht>> {
        Self::from_build(client_builder().build())
    }

    fn from_build(built: std::io::Result<Dht>) -> Option<Arc<DirectDht>> {
        match built {
            Ok(dht) => Some(Arc::new(DirectDht(dht.as_async()))),
            Err(e) => {
                eprintln!("[rendezvous] BitTorrent DHT unavailable: {e}");
                None
            }
        }
    }

    #[cfg(test)]
    pub(super) fn on_testnet(bootstrap: &[String]) -> Arc<Self> {
        let built = client_builder().bootstrap(bootstrap).bind_address(std::net::Ipv4Addr::LOCALHOST).build();
        Self::from_build(built).expect("testnet client")
    }

    /// Store `p` as a BEP-44 mutable item; return the number of nodes that acknowledged it.
    pub async fn put(&self, p: &SignedPacket) -> Result<u32> {
        let item = MutableItem::new_signed_unchecked(
            *p.public_key().as_bytes(),
            p.signature().to_bytes(),
            p.encoded_packet(),
            p.timestamp().as_micros() as i64,
            None,
        );
        match self.0.put_mutable(item, None).await {
            Ok(outcome) => {
                eprintln!("[rendezvous] BitTorrent DHT publish: stored_at={}", outcome.stored_at);
                Ok(outcome.stored_at)
            }
            Err(e) => {
                // Query errors had no acknowledgments; a rejected concurrent
                // write may have reached some nodes before it was rejected.
                let stored_at = if matches!(&e, mainline::errors::PutMutableError::Query(_)) { "0" } else { "unknown" };
                eprintln!("[rendezvous] BitTorrent DHT publish: stored_at={stored_at} ({e})");
                Err(anyerr(e))
            }
        }
    }

    /// The most recent packet stored under `key` (signature-checked), if any.
    pub async fn get(&self, key: &PublicKey) -> Option<SignedPacket> {
        let item = self.0.get_mutable_most_recent(key.as_bytes(), None).await?;
        let p = SignedPacket::from_parts_unchecked(
            key.as_bytes(),
            item.signature(),
            Timestamp::from_micros(item.seq() as u64),
            item.value(),
        )
        .ok()?;
        SignedPacket::from_bytes(p.as_bytes()).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    /// A local in-process DHT testnet (no public network): a packet put through
    /// one client comes back, verified, through another.
    #[tokio::test(flavor = "multi_thread")]
    async fn packet_round_trips_through_a_local_testnet() {
        let testnet = tokio::task::spawn_blocking(|| mainline::Testnet::builder(5).build().expect("testnet"))
            .await
            .unwrap();
        let client = || DirectDht::on_testnet(&testnet.bootstrap);
        let (a, b) = (client(), client());
        let sk = iroh::SecretKey::generate();
        let p = SignedPacket::from_txt_strings(&sk, "_rp", ["0hello"], 30).unwrap();
        assert!(a.put(&p).await.expect("put") >= 3);
        let got = b.get(&sk.public()).await.expect("get");
        assert_eq!(got.as_bytes(), p.as_bytes());
        assert_eq!(got.txt_records("_rp"), vec!["0hello".to_string()]);
    }

    /// Does a node answer a raw KRPC ping on its UDP port within 1 s?
    async fn answers_ping(builder: &mut DhtBuilder) -> bool {
        let dht = builder.server_mode().no_bootstrap().bind_address(Ipv4Addr::LOCALHOST).build().unwrap().as_async();
        let to = dht.info().await.local_addr();
        let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut ping = b"d1:ad2:id20:".to_vec();
        ping.extend_from_slice(&[7u8; 20]);
        ping.extend_from_slice(b"e1:q4:ping1:t4:aaaa1:y1:qe");
        sock.send_to(&ping, to).await.unwrap();
        let mut buf = [0u8; 1500];
        tokio::time::timeout(std::time::Duration::from_secs(1), sock.recv_from(&mut buf)).await.is_ok()
    }

    /// Even promoted to server mode (what the crate's adaptive mode does once it
    /// thinks we're reachable), our node answers no stranger's request.
    #[tokio::test(flavor = "multi_thread")]
    async fn client_node_never_answers_requests() {
        assert!(answers_ping(&mut Dht::builder()).await, "control: a default server node answers");
        assert!(!answers_ping(&mut client_builder()).await, "our node stays silent");
    }
}
