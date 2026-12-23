//! Tiny standalone in-memory pkarr relay for hermetic CI and local tests
//! (`deploy/ci/hermetic-net.sh`).

use riftpipe::net::pkarr_relay::{is_loopback_bind, LocalPkarrRelay, MAX_ENTRIES};

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let port = flag_value(&args, "--port").and_then(|v| v.parse().ok()).unwrap_or(0u16);
    let bind = flag_value(&args, "--bind").unwrap_or_else(|| "127.0.0.1".into());
    let addr = format!("{bind}:{port}");
    if !is_loopback_bind(&addr) {
        eprintln!(
            "[pkarr-relay] warning: binding {addr} beyond loopback — this is an in-memory test/self-hosting \
             relay (no auth, no persistence; anyone who can reach it can store up to {MAX_ENTRIES} records and \
             sees the IPs of peers that use it)"
        );
    }
    match LocalPkarrRelay::spawn(&addr) {
        Ok(r) => {
            println!("{}", r.url());
            eprintln!("[pkarr-relay] listening on {} (in-memory, no DHT) — ^C to stop", r.url());
            let _ = tokio::signal::ctrl_c().await;
        }
        Err(e) => {
            eprintln!("[pkarr-relay] failed: {e}");
            std::process::exit(1);
        }
    }
}
