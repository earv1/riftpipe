//! REAL-NETWORK check of the default public pkarr relays
//! (`riftpipe_core::network::rendezvous::DEFAULT_PKARR_RELAYS`): publish a board record to
//! each relay alone, then resolve it back. Ignored by default — the default test
//! suite never depends on public infrastructure. Run with
//! `cargo test --test rendezvous_real -- --ignored --nocapture`.

use std::time::Duration;

use iroh::endpoint::presets;
use iroh::Endpoint;
use riftpipe::net::rendezvous::{publish_once, relay_backends, resolve_once};
use riftpipe_core::network::rendezvous::DEFAULT_PKARR_RELAYS;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "real network: public pkarr relays"]
async fn public_relays_round_trip_a_board_record() {
    let ep = Endpoint::builder(presets::Minimal).bind().await.expect("bind");
    let secret = riftpipe_core::security::crypto::generate_secret();
    let mut ok = 0;
    for url in DEFAULT_PKARR_RELAYS {
        let backends = relay_backends(&ep, &[url.to_string()]);
        let result = async {
            publish_once(&backends, &secret, &ep.addr()).await.map_err(|e| format!("publish: {e}"))?;
            tokio::time::sleep(Duration::from_secs(2)).await;
            let rec = resolve_once(&backends, &secret).await;
            if rec.entries.iter().any(|e| e.id == *ep.id().as_bytes()) {
                Ok(())
            } else {
                Err("resolve: our entry is missing".to_string())
            }
        }
        .await;
        match result {
            Ok(()) => {
                ok += 1;
                println!("relay {url}: ok");
            }
            Err(why) => println!("relay {url}: FAIL {why}"),
        }
    }
    assert!(ok > 0, "no default pkarr relay round-tripped a board record");
}
