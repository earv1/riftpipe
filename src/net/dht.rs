//! Direct BitTorrent-DHT backend for the board record (native only; browsers
//! can't speak UDP and reach the DHT through pkarr relays instead).
//!
//! A pkarr `SignedPacket` is already a valid BEP-44 mutable item: the signature
//! covers `3:seqi<timestamp µs>e1:v<len>:<dns packet>`, so it goes into the DHT
//! as-is (key = the packet's public key, seq = its timestamp, value = the
//! encoded DNS packet, no salt) and comes back out as the same packet. That is
//! also what pkarr relays store, so a record put here is readable through any
//! DHT-backed relay, and vice versa.

use std::sync::Arc;

use iroh::PublicKey;
use iroh_dns::pkarr::{SignedPacket, Timestamp};
use mainline::async_dht::AsyncDht;
use mainline::{Dht, MutableItem};

use super::{anyerr, Result};

/// A BitTorrent-DHT client node (bootstraps off the public DHT's default nodes).
pub struct DirectDht(AsyncDht);

impl DirectDht {
    /// Start a DHT client, or `None` (logged) if its UDP socket can't be bound.
    pub fn start() -> Option<Arc<DirectDht>> {
        Self::from_build(Dht::client())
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

    /// Store `p` as a BEP-44 mutable item under its public key.
    pub async fn put(&self, p: &SignedPacket) -> Result<()> {
        let item = MutableItem::new_signed_unchecked(
            *p.public_key().as_bytes(),
            p.signature().to_bytes(),
            p.encoded_packet(),
            p.timestamp().as_micros() as i64,
            None,
        );
        self.0.put_mutable(item, None).await.map(|_| ()).map_err(anyerr)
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
        let client = || {
            DirectDht::from_build(
                Dht::builder().bootstrap(&testnet.bootstrap).bind_address(Ipv4Addr::LOCALHOST).build(),
            )
            .expect("client")
        };
        let (a, b) = (client(), client());
        let sk = iroh::SecretKey::generate();
        let p = SignedPacket::from_txt_strings(&sk, "_rp", ["0hello"], 30).unwrap();
        a.put(&p).await.expect("put");
        let got = b.get(&sk.public()).await.expect("get");
        assert_eq!(got.as_bytes(), p.as_bytes());
        assert_eq!(got.txt_records("_rp"), vec!["0hello".to_string()]);
    }
}
