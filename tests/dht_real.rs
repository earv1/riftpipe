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

    // Each client's routing table bootstraps off the public DHT in the
    // background, and `DirectDht` only exposes put/get (not mainline's own
    // `bootstrapped()` — its client is private), so the equivalent wait here
    // is retrying the operation itself with backoff: hal's UDP to the public
    // DHT is lossy on a single try, not blocked, so a later retry gets a
    // bootstrapped client where an early one didn't (see the card). The
    // read-back gets a longer budget than the publish: it's the side that's
    // bimodal in practice (either resolves in a few seconds, or needs the
    // reader's routing table a lot more time to fill in).
    let publish_budget = Duration::from_secs(60);
    let resolve_budget = Duration::from_secs(120);

    let t = Instant::now();
    let mut backoff = Duration::from_secs(1);
    let mut attempt = 1u32;
    let (accepted, listed) = loop {
        match publish_once(&publisher, &secret, &ep.addr()).await {
            Ok(out) => break out,
            Err(e) if t.elapsed() + backoff < publish_budget => {
                println!("publish attempt {attempt} failed ({e}), retrying in {backoff:?}");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(10));
                attempt += 1;
            }
            Err(e) => {
                panic!("publish to the DHT: {e} (gave up after {attempt} attempts over {:?})", t.elapsed())
            }
        }
    };
    println!("published ({listed} listed, {accepted} backend) in {:?} over {attempt} attempt(s)", t.elapsed());

    let t = Instant::now();
    let mut backoff = Duration::from_secs(1);
    let mut attempt = 1u32;
    loop {
        let rec = resolve_once(&reader, &secret).await;
        if rec.entries.iter().any(|e| e.id == *ep.id().as_bytes()) {
            println!("resolved by an independent client in {:?} over {attempt} attempt(s)", t.elapsed());
            break;
        }
        if t.elapsed() + backoff >= resolve_budget {
            panic!("the record never resolved from the DHT (gave up after {attempt} attempts over {:?})", t.elapsed());
        }
        println!("resolve attempt {attempt} found no record yet, retrying in {backoff:?}");
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(10));
        attempt += 1;
    }
}
