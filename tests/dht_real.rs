//! REAL-NETWORK check of the direct BitTorrent-DHT backend: one DHT client
//! publishes a board record, a second, independent client resolves it. Ignored
//! by default — the default suite never touches the public DHT (the local
//! testnet round-trip lives in `net::dht`'s unit tests). Run with
//! `cargo test --test dht_real -- --ignored --nocapture`.

use std::time::{Duration, Instant};

use iroh::endpoint::presets;
use iroh::Endpoint;
use riftpipe::net::dht::DirectDht;
use riftpipe::net::rendezvous::{publish_once, resolve_once, Backend};

#[tokio::test(flavor = "multi_thread")]
#[ignore = "real network: BitTorrent DHT"]
async fn direct_dht_round_trips_a_board_record() {
    let ep = Endpoint::builder(presets::Minimal).bind().await.expect("bind");
    let secret = riftpipe_core::crypto::generate_secret();
    // `start` blocks on bootstrap DNS lookups: keep it off the async workers.
    let start = || async { tokio::task::spawn_blocking(DirectDht::start).await.unwrap().expect("DHT starts") };
    let publisher = [Backend::Dht(start().await)];
    let reader = [Backend::Dht(start().await)];

    let t = Instant::now();
    let (accepted, listed) = publish_once(&publisher, &secret, &ep.addr()).await.expect("publish to the DHT");
    println!("published ({listed} listed, {accepted} backend) in {:?}", t.elapsed());

    let t = Instant::now();
    loop {
        let rec = resolve_once(&reader, &secret).await;
        if rec.entries.iter().any(|e| e.id == *ep.id().as_bytes()) {
            println!("resolved by an independent client in {:?}", t.elapsed());
            break;
        }
        assert!(t.elapsed() < Duration::from_secs(120), "the record never resolved from the DHT");
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}
