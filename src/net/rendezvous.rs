//! Native driver for the board rendezvous record (`riftpipe_core::rendezvous`
//! holds the record format, crypto and pacing policy; this module does the I/O).
//!
//! In `--discovery dht|both`, every mesh peer:
//!   * resolves the board's sealed record from each backend at session start and
//!     whenever its mesh has lost all neighbours ([`Rendezvous::want_peers`]),
//!     seeds the listed addresses into the endpoint's `MemoryLookup` and asks
//!     gossip to join them;
//!   * publishes itself into the record (resolve → merge self first → seal →
//!     PUT everywhere), re-checks ~3 s later that a concurrent publisher didn't
//!     overwrite it, and repeats every ~5 min or when its address changes.
//!
//! The record lives under a key derived from the board secret, never under an
//! EndpointId, so in `dht` mode nothing about this endpoint reaches n0's DNS.
//! Backends are pkarr relays (HTTP GET/PUT of a signed packet) and, unless
//! `--no-direct-dht`, a direct BitTorrent-DHT client (`net::dht`).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use iroh::address_lookup::{MemoryLookup, PkarrRelayClient};
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, EndpointId, PublicKey, SecretKey, TransportAddr};
use iroh_dns::pkarr::SignedPacket;
use iroh_gossip::GossipSender;
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use tokio::time::{interval, MissedTickBehavior};

pub use riftpipe_core::rendezvous::DiscoveryMode;
use riftpipe_core::rendezvous::{
    fingerprint, open_txt, relays_or_default, seal_txt, signing_seed, Entry, PublishSchedule, Record,
    ResolveGate, BACKEND_TIMEOUT_MS, RECORD_TTL_S, TICK_MS, TXT_NAME, VERIFY_DELAY_MS,
};

use super::dht::DirectDht;
use super::{anyerr, Result};

/// A DHT get/put walks the network (tens of hops), so it gets longer than a relay.
const DHT_TIMEOUT_MS: u64 = 30_000;

/// How a mesh endpoint finds its peers (`connect --discovery/--pkarr-relay`).
#[derive(Clone, Debug, Default)]
pub struct DiscoveryConfig {
    pub mode: DiscoveryMode,
    /// `None` = `DEFAULT_PKARR_RELAYS`; `Some(vec![])` = no relays.
    pub pkarr_relays: Option<Vec<String>>,
    /// Also put/get the record on the BitTorrent DHT directly (native only).
    pub direct_dht: bool,
}

impl DiscoveryConfig {
    pub fn relay_urls(&self) -> Vec<String> {
        relays_or_default(&self.pkarr_relays)
    }
}

/// The endpoint builder for `cfg.mode`: `n0`/`both` = `presets::N0` (publish +
/// resolve via n0 DNS); `dht` = no address lookup service at all, but still the
/// default (n0) relays for NAT traversal.
pub fn endpoint_builder(cfg: &DiscoveryConfig) -> iroh::endpoint::Builder {
    if cfg.mode.uses_n0() {
        Endpoint::builder(presets::N0)
    } else {
        Endpoint::builder(presets::Minimal).relay_mode(iroh::endpoint::default_relay_mode())
    }
}

/// The key the board record is signed and stored under (derived from the board
/// secret; shared by every link holder).
pub fn board_key(secret: &[u8; 32]) -> SecretKey {
    SecretKey::from_bytes(&signing_seed(secret))
}

/// Our record entry: the first relay URL, then up to 3 IP addresses (custom
/// transports never enter the record).
pub fn entry_of(addr: &EndpointAddr, now_ms: u64) -> Entry {
    let relay = addr.addrs.iter().filter(|a| a.is_relay()).take(1);
    let ips = addr.addrs.iter().filter(|a| a.is_ip()).take(3);
    let addrs: Vec<TransportAddr> = relay.chain(ips).cloned().collect();
    Entry { id: *addr.id.as_bytes(), addr: postcard::to_allocvec(&addrs).unwrap_or_default(), seen_ms: now_ms }
}

/// The dialable address an entry describes (`None` if malformed).
pub fn addr_of(e: &Entry) -> Option<EndpointAddr> {
    let id = EndpointId::from_bytes(&e.id).ok()?;
    let addrs: Vec<TransportAddr> = postcard::from_bytes(&e.addr).ok()?;
    Some(EndpointAddr::from_parts(id, addrs))
}

/// Open the record inside a signed packet (`None` if absent or not sealed with `secret`).
pub fn open_packet(secret: &[u8; 32], p: &SignedPacket) -> Option<Record> {
    open_txt(secret, &p.txt_records(TXT_NAME))
}

/// Where the record is stored.
#[derive(Clone)]
pub enum Backend {
    /// A pkarr relay (HTTP GET/PUT `{url}/{z32 key}`).
    Relay(PkarrRelayClient),
    /// A direct BitTorrent-DHT client (BEP-44 mutable item under the board key).
    Dht(Arc<DirectDht>),
}

impl Backend {
    /// The stored packet; `None` on a miss (404), an error, or a timeout.
    pub async fn get(&self, key: PublicKey) -> Option<SignedPacket> {
        match self {
            Backend::Relay(c) => tokio::time::timeout(Duration::from_millis(BACKEND_TIMEOUT_MS), c.resolve(key))
                .await
                .ok()?
                .ok(),
            Backend::Dht(d) => tokio::time::timeout(Duration::from_millis(DHT_TIMEOUT_MS), d.get(&key)).await.ok()?,
        }
    }

    pub async fn put(&self, p: &SignedPacket) -> Result<()> {
        match self {
            Backend::Relay(c) => tokio::time::timeout(Duration::from_millis(BACKEND_TIMEOUT_MS), c.publish(p))
                .await
                .map_err(|_| anyerr("pkarr relay timed out"))?
                .map_err(anyerr),
            Backend::Dht(d) => tokio::time::timeout(Duration::from_millis(DHT_TIMEOUT_MS), d.put(p))
                .await
                .map_err(|_| anyerr("BitTorrent DHT timed out"))?,
        }
    }
}

/// One relay backend per parseable URL; bad URLs (or a closed endpoint) are
/// skipped with a log line.
pub fn relay_backends(ep: &Endpoint, urls: &[String]) -> Vec<Backend> {
    let mut out = Vec::new();
    for u in urls {
        let url = match url::Url::parse(u) {
            Ok(url) => url,
            Err(e) => {
                eprintln!("[rendezvous] skipping pkarr relay {u}: {e}");
                continue;
            }
        };
        let dns = match ep.dns_resolver() {
            Ok(dns) => dns.clone(),
            Err(e) => {
                eprintln!("[rendezvous] skipping pkarr relay {u}: {e}");
                continue;
            }
        };
        out.push(Backend::Relay(PkarrRelayClient::new(url, ep.tls_config().clone(), dns)));
    }
    out
}

/// The union of the records every backend holds (empty if none does).
pub async fn resolve_once(backends: &[Backend], secret: &[u8; 32]) -> Record {
    let key = board_key(secret).public();
    let mut rec = Record::default();
    for b in backends {
        if let Some(r) = b.get(key).await.and_then(|p| open_packet(secret, &p)) {
            rec.union(r);
        }
    }
    rec
}

/// Resolve, put `me` first, seal, sign, and PUT to every backend. Returns
/// `(backends that accepted, peers listed)`; `Err` if none accepted.
pub async fn publish_once(backends: &[Backend], secret: &[u8; 32], me: &EndpointAddr) -> Result<(usize, usize)> {
    let mut rec = resolve_once(backends, secret).await;
    let now = now_ms();
    rec.upsert(entry_of(me, now), now);
    let txt = seal_txt(secret, &rec);
    let packet = SignedPacket::from_txt_strings(&board_key(secret), TXT_NAME, &txt, RECORD_TTL_S).map_err(anyerr)?;
    let mut accepted = 0;
    let mut last_err = None;
    for b in backends {
        match b.put(&packet).await {
            Ok(()) => accepted += 1,
            Err(e) => last_err = Some(e),
        }
    }
    if accepted == 0 {
        return Err(last_err.unwrap_or_else(|| anyerr("no backends")));
    }
    Ok((accepted, rec.entries.len()))
}

/// [`publish_once`], then resolve again after `VERIFY_DELAY_MS`: our entry
/// missing means a concurrent publisher overwrote us (the key is shared), which
/// counts as a failure so the schedule retries.
async fn publish_and_verify(backends: &[Backend], secret: &[u8; 32], me: &EndpointAddr) -> Result<(usize, usize)> {
    let out = publish_once(backends, secret, me).await?;
    tokio::time::sleep(Duration::from_millis(VERIFY_DELAY_MS)).await;
    let rec = resolve_once(backends, secret).await;
    if !rec.entries.iter().any(|e| e.id == *me.id.as_bytes()) {
        return Err(anyerr("clobbered by a concurrent publish"));
    }
    Ok(out)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The running publish/resolve task for one joined board; dropping it stops the task.
pub struct Rendezvous {
    want: UnboundedSender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Rendezvous {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Rendezvous {
    /// Start the board-record task, or `None` when `cfg.mode` doesn't use the
    /// record or no backend is usable. Resolves once immediately.
    pub fn spawn(
        endpoint: Endpoint,
        lookup: MemoryLookup,
        sender: GossipSender,
        secret: [u8; 32],
        cfg: &DiscoveryConfig,
    ) -> Option<Rendezvous> {
        if !cfg.mode.uses_rendezvous() {
            return None;
        }
        let mut backends = relay_backends(&endpoint, &cfg.relay_urls());
        if cfg.direct_dht {
            backends.extend(DirectDht::start().map(Backend::Dht));
        }
        if backends.is_empty() {
            eprintln!("[rendezvous] no pkarr relays configured — board record disabled");
            return None;
        }
        eprintln!("[discovery] mode={} — board record via {} backend(s)", cfg.mode.as_str(), backends.len());
        let (want, mut want_rx) = unbounded_channel::<()>();
        let _ = want.send(());
        let task = tokio::spawn(async move {
            let me = endpoint.id();
            let total = backends.len();
            let mut sched = PublishSchedule::new(now_ms(), rand::random::<u64>());
            let mut gate = ResolveGate::new();
            let mut known: BTreeSet<[u8; 32]> = BTreeSet::new();
            let mut last: Option<(bool, usize)> = None;
            let mut tick = interval(Duration::from_millis(TICK_MS));
            tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    w = want_rx.recv() => {
                        if w.is_none() {
                            break;
                        }
                        while want_rx.try_recv().is_ok() {}
                        if !gate.allow(now_ms()) {
                            continue;
                        }
                        let rec = resolve_once(&backends, &secret).await;
                        let mut ids = Vec::new();
                        let mut new = 0;
                        for e in rec.entries.iter().filter(|e| e.id != *me.as_bytes()) {
                            if let Some(addr) = addr_of(e) {
                                ids.push(addr.id);
                                lookup.add_endpoint_info(addr);
                                if known.insert(e.id) {
                                    new += 1;
                                }
                            }
                        }
                        gate.on_found(new);
                        if !ids.is_empty() {
                            eprintln!("[rendezvous] found {} peer(s) in the board record", ids.len());
                            if let Err(e) = sender.join_peers(ids).await {
                                eprintln!("[rendezvous] join_peers failed: {e}");
                            }
                        }
                    }
                    _ = tick.tick() => {
                        let addr = endpoint.addr();
                        let fp = (!addr.addrs.is_empty()).then(|| fingerprint(&entry_of(&addr, 0).addr));
                        if !sched.due(now_ms(), fp) {
                            continue;
                        }
                        let result = publish_and_verify(&backends, &secret, &addr).await;
                        let now = now_ms();
                        sched.on_result(now, fp, result.is_ok());
                        match result {
                            Ok((accepted, listed)) => {
                                if last != Some((true, listed)) {
                                    eprintln!(
                                        "[rendezvous] published board record ({listed} peer(s) listed) to {accepted}/{total} backend(s)"
                                    );
                                }
                                last = Some((true, listed));
                            }
                            Err(e) => {
                                if !matches!(last, Some((false, _))) {
                                    eprintln!(
                                        "[rendezvous] publish failed: {e} — retrying in {}s",
                                        sched.retry_in_ms(now) / 1000
                                    );
                                }
                                last = Some((false, 0));
                            }
                        }
                    }
                }
            }
        });
        Some(Rendezvous { want, task })
    }

    /// Ask for a resolve (paced by `ResolveGate`): the mesh lost every neighbour.
    pub fn want_peers(&self) {
        let _ = self.want.send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::pkarr_relay::LocalPkarrRelay;
    use riftpipe_core::rendezvous::ENTRY_MAX_AGE_MS;

    async fn local_endpoint() -> Endpoint {
        Endpoint::builder(presets::Minimal).bind().await.expect("bind")
    }

    fn secret() -> [u8; 32] {
        rand::random()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn publish_then_resolve_round_trips() {
        let relay = LocalPkarrRelay::spawn("127.0.0.1:0").unwrap();
        let ep = local_endpoint().await;
        let backends = relay_backends(&ep, &[relay.url().to_string()]);
        let s = secret();
        let (accepted, listed) = publish_once(&backends, &s, &ep.addr()).await.unwrap();
        assert_eq!((accepted, listed), (1, 1));
        let rec = resolve_once(&backends, &s).await;
        assert_eq!(rec.entries.len(), 1);
        assert_eq!(rec.entries[0].id, *ep.id().as_bytes());
        let addr = addr_of(&rec.entries[0]).expect("decodes");
        assert_eq!(addr.id, ep.id());
        assert_eq!(relay.len(), 1);
        assert!(relay.get(&board_key(&s).public()).and_then(|p| open_packet(&s, &p)).is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn two_publishers_merge() {
        let relay = LocalPkarrRelay::spawn("127.0.0.1:0").unwrap();
        let (a, b) = (local_endpoint().await, local_endpoint().await);
        let backends = relay_backends(&a, &[relay.url().to_string()]);
        let s = secret();
        publish_once(&backends, &s, &a.addr()).await.unwrap();
        // pkarr packets are timestamped in µs; a later publish must be strictly newer.
        tokio::time::sleep(Duration::from_millis(2)).await;
        let (_, listed) = publish_once(&backends, &s, &b.addr()).await.unwrap();
        assert_eq!(listed, 2);
        let rec = resolve_once(&backends, &s).await;
        let ids: Vec<_> = rec.entries.iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![*b.id().as_bytes(), *a.id().as_bytes()]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn wrong_secret_resolves_nothing() {
        let relay = LocalPkarrRelay::spawn("127.0.0.1:0").unwrap();
        let ep = local_endpoint().await;
        let backends = relay_backends(&ep, &[relay.url().to_string()]);
        publish_once(&backends, &secret(), &ep.addr()).await.unwrap();
        assert!(resolve_once(&backends, &secret()).await.entries.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn resolve_on_empty_relay_is_empty() {
        let relay = LocalPkarrRelay::spawn("127.0.0.1:0").unwrap();
        let ep = local_endpoint().await;
        let backends = relay_backends(&ep, &[relay.url().to_string()]);
        assert!(resolve_once(&backends, &secret()).await.entries.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stale_entries_drop_out() {
        let relay = LocalPkarrRelay::spawn("127.0.0.1:0").unwrap();
        let ep = local_endpoint().await;
        let backends = relay_backends(&ep, &[relay.url().to_string()]);
        let s = secret();
        // An older publish by someone else, last seen 31 minutes ago.
        let old = local_endpoint().await;
        let stale = Entry { seen_ms: now_ms() - ENTRY_MAX_AGE_MS - 60_000, ..entry_of(&old.addr(), 0) };
        let txt = seal_txt(&s, &Record { entries: vec![stale] });
        let p = SignedPacket::from_txt_strings(&board_key(&s), TXT_NAME, &txt, RECORD_TTL_S).unwrap();
        backends[0].put(&p).await.unwrap();
        assert_eq!(resolve_once(&backends, &s).await.entries.len(), 1);
        tokio::time::sleep(Duration::from_millis(2)).await;
        let (_, listed) = publish_once(&backends, &s, &ep.addr()).await.unwrap();
        assert_eq!(listed, 1);
        let rec = resolve_once(&backends, &s).await;
        assert_eq!(rec.entries.iter().map(|e| e.id).collect::<Vec<_>>(), vec![*ep.id().as_bytes()]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn spawn_is_none_in_n0_mode_or_without_relays() {
        let ep = local_endpoint().await;
        let gossip = iroh_gossip::Gossip::builder().spawn(ep.clone());
        let topic = gossip.subscribe(iroh_gossip::TopicId::from_bytes([7; 32]), vec![]).await.unwrap();
        let (sender, _receiver) = topic.split();
        let n0 = DiscoveryConfig::default();
        assert!(Rendezvous::spawn(ep.clone(), MemoryLookup::new(), sender.clone(), secret(), &n0).is_none());
        let none = DiscoveryConfig { mode: DiscoveryMode::Dht, pkarr_relays: Some(vec![]), ..Default::default() };
        assert!(Rendezvous::spawn(ep.clone(), MemoryLookup::new(), sender, secret(), &none).is_none());
    }
}
