//! Investigation only (tk_e60a9fab): why does the reader in dht_real never
//! resolve in ~45% of runs? One trial per run; prints a `DIAG` summary line.
//! `cargo test --test dht_diag -- --ignored --nocapture`.

use std::collections::HashMap;
use std::net::SocketAddrV4;
use std::time::{Duration, Instant};

use iroh::endpoint::presets;
use iroh::Endpoint;
use mainline::{Dht, Id, MutableItem};
use riftpipe::net::dht::DirectDht;
use riftpipe::net::rendezvous::{board_key, publish_once, resolve_once, Backend};
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::prelude::*;

fn start_dht() -> std::sync::Arc<DirectDht> {
    DirectDht::start().expect("DHT starts")
}

/// Raw KRPC `get` of `target` at each node; which answer with a stored value (`3:sig64:`)?
async fn probe(nodes: &[SocketAddrV4], target: &Id) -> (usize, usize, Vec<SocketAddrV4>) {
    let sock = tokio::net::UdpSocket::bind("0.0.0.0:0").await.unwrap();
    let mut msg = b"d1:ad2:id20:".to_vec();
    msg.extend_from_slice(Id::random().as_bytes());
    msg.extend_from_slice(b"6:target20:");
    msg.extend_from_slice(target.as_bytes());
    msg.extend_from_slice(b"e1:q3:get1:t2:dg1:y1:qe");
    let mut answered: HashMap<SocketAddrV4, bool> = HashMap::new();
    for _round in 0..3 {
        for n in nodes {
            if !answered.contains_key(n) {
                let _ = sock.send_to(&msg, *n).await;
            }
        }
        let deadline = Instant::now() + Duration::from_millis(1500);
        let mut buf = [0u8; 2048];
        while let Ok(Ok((len, from))) =
            tokio::time::timeout(deadline.saturating_duration_since(Instant::now()), sock.recv_from(&mut buf)).await
        {
            if let std::net::SocketAddr::V4(from) = from {
                let has = buf[..len].windows(8).any(|w| w == b"3:sig64:");
                answered.insert(from, has);
            }
        }
    }
    let holders: Vec<_> = answered.iter().filter(|(_, h)| **h).map(|(a, _)| *a).collect();
    (answered.len(), holders.len(), holders)
}

async fn resolves(d: &std::sync::Arc<DirectDht>, secret: &[u8; 32], id: &[u8; 32]) -> (bool, Duration) {
    let t = Instant::now();
    let rec = resolve_once(&[Backend::Dht(d.clone())], secret).await;
    (rec.entries.iter().any(|e| e.id == *id), t.elapsed())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "real network: BitTorrent DHT (investigation)"]
async fn dht_resolve_diagnostics() {
    let _ = tracing_subscriber::registry()
        .with(tracing_subscriber::fmt::layer().with_thread_ids(true).with_ansi(false))
        .with(Targets::new().with_target("mainline", LevelFilter::DEBUG))
        .try_init();
    let ep = Endpoint::builder(presets::Minimal).bind().await.expect("bind");
    let me = *ep.id().as_bytes();
    let secret = riftpipe_core::crypto::generate_secret();
    let key = board_key(&secret).public();
    let target = MutableItem::target_from_key(key.as_bytes(), None);
    println!("DIAGSTEP target {target}");

    println!("DIAGSTEP start publisher");
    let p = tokio::task::spawn_blocking(start_dht).await.unwrap();
    println!("DIAGSTEP start reader");
    let r = tokio::task::spawn_blocking(start_dht).await.unwrap();

    let t = Instant::now();
    let mut pub_attempts = 0;
    let mut backoff = Duration::from_secs(1);
    loop {
        pub_attempts += 1;
        println!("DIAGSTEP publish attempt {pub_attempts}");
        match publish_once(&[Backend::Dht(p.clone())], &secret, &ep.addr()).await {
            Ok(_) => break,
            Err(e) if t.elapsed() < Duration::from_secs(60) => {
                println!("DIAGSTEP publish failed: {e}");
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(10));
            }
            Err(e) => panic!("publish never succeeded: {e}"),
        }
    }
    let pub_time = t.elapsed();

    println!("DIAGSTEP reader resolve 1");
    let (r1, r1_t) = resolves(&r, &secret, &me).await;

    // Where does a third, independent client think the record should live, and is it there?
    println!("DIAGSTEP closest nodes via fresh mainline client");
    let x = tokio::task::spawn_blocking(|| Dht::client().unwrap().as_async()).await.unwrap();
    let closest = x.get_closest_nodes(target).await;
    let addrs: Vec<_> = closest.iter().map(|n| n.address()).collect();
    let dists: Vec<u8> = closest.iter().take(8).map(|n| n.id().xor(&target).leading_zeros()).collect();
    for n in closest.iter().take(20) {
        println!("DIAGSTEP closest {} lz={} secure={}", n.address(), n.id().xor(&target).leading_zeros(), n.is_secure());
    }
    let (answered, holders, holder_addrs) = probe(&addrs, &target).await;
    println!("DIAGSTEP holders {holder_addrs:?}");

    println!("DIAGSTEP publisher self-resolve");
    let (p_self, _) = resolves(&p, &secret, &me).await;
    println!("DIAGSTEP fresh reader resolve");
    let f = tokio::task::spawn_blocking(start_dht).await.unwrap();
    let (fresh, fresh_t) = resolves(&f, &secret, &me).await;

    // Keep retrying the original reader and a brand-new reader per attempt.
    let mut r_later = String::new();
    for i in 0..4 {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let (ro, _) = resolves(&r, &secret, &me).await;
        let g = tokio::task::spawn_blocking(start_dht).await.unwrap();
        let (go, _) = resolves(&g, &secret, &me).await;
        println!("DIAGSTEP retry {i}: reader={ro} new_client={go}");
        r_later.push_str(&format!("{}{} ", u8::from(ro), u8::from(go)));
    }

    println!(
        "DIAG publish_attempts={pub_attempts} publish_time={pub_time:.1?} reader1={r1} ({r1_t:.1?}) \
         closest={} top_lz={dists:?} probed_answered={answered} holders_in_closest={holders} \
         publisher_self={p_self} fresh_reader={fresh} ({fresh_t:.1?}) retries(reader,new)=[{}]",
        closest.len(),
        r_later.trim_end()
    );
}
