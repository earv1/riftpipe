//! Native driver for the board rendezvous record (`riftpipe_core::network::rendezvous`
//! holds the record format, crypto and pacing policy; this module does the I/O).
//!
//! In `--discovery dht|both`, every mesh peer:
//!   * resolves the board's sealed record from each backend at session start,
//!     whenever its mesh has lost all neighbours ([`Rendezvous::want_peers`]),
//!     and 2, 5 and 10 s after a resolve that found no peer with a relay URL,
//!     seeds the listed addresses into the endpoint's [`MeshAddressLookup`] and asks
//!     gossip to join them. The lookup feeds a newly learned relay to a pending dial;
//!   * publishes itself into the record (resolve → merge self first → seal →
//!     PUT everywhere), re-checks ~3 s later that a concurrent publisher didn't
//!     overwrite it, and repeats every ~5 min, when its address changes, and at
//!     once when it first gets a relay URL (its first record may list only LAN
//!     addresses).
//!
//! The record lives under a key derived from the board secret, never under an
//! EndpointId, so in `dht` mode nothing about this endpoint reaches n0's DNS.
//! Backends are pkarr relays (HTTP GET/PUT of a signed packet; the default) and,
//! opt-in with `--direct-dht`, a client-only BitTorrent-DHT node (`net::dht`),
//! started on a blocking thread so a slow bootstrap never stalls the mesh.
//! Direct DHT is best-effort: keep using the relays while retrying sparse puts.

use std::collections::VecDeque;
#[cfg(feature = "dht")]
use std::sync::Arc;
use std::time::Duration;

use iroh::address_lookup::PkarrRelayClient;
use iroh::{Endpoint, EndpointAddr, EndpointId, PublicKey, SecretKey, TransportAddr};
use iroh_dns::pkarr::{SignedPacket, Timestamp};
use iroh_gossip::GossipSender;
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};
use tokio::time::{interval, MissedTickBehavior};

use riftpipe_core::security::crypto::BoardSecret;
pub use riftpipe_core::network::rendezvous::DiscoveryMode;
use riftpipe_core::network::rendezvous::{
    bep44_signable, merge_resolved_txt, open_txt_for, prepare_publish_txt, publish_seq_us, relays_or_default,
    signing_seed_for, Entry, LocalAddr, LookupPurpose, PublishFailure, PublishPutOutcome, PublishSettled, Record,
    RendezvousConfig, RendezvousEffect, RendezvousMachine, ResolvedRecord, BACKEND_TIMEOUT_MS, MAX_ENTRY_ADDR_LEN,
    RECORD_TTL_S, TICK_MS, TXT_NAME,
};

#[cfg(feature = "dht")]
use super::dht::DirectDht;
use super::mesh_address_lookup::MeshAddressLookup;
use super::{anyerr, Result};

/// A DHT get/put walks the network (tens of hops), so it gets longer than a relay.
#[cfg(feature = "dht")]
const DHT_TIMEOUT_MS: u64 = 30_000;
/// Fewer acknowledgments leave the record too easy for a reader to miss.
const DHT_MIN_REPLICAS: u32 = 3;
/// Starting the DHT resolves its bootstrap hosts synchronously; give up after this.
#[cfg(feature = "dht")]
const DHT_START_TIMEOUT_MS: u64 = 20_000;

/// How a mesh endpoint finds its peers (`connect --discovery/--pkarr-relay`).
#[derive(Clone, Debug, Default)]
pub struct DiscoveryConfig {
    pub mode: DiscoveryMode,
    /// `None` = `DEFAULT_PKARR_RELAYS`; `Some(vec![])` = no relays.
    pub pkarr_relays: Option<Vec<String>>,
    /// Also put/get the record on the BitTorrent DHT directly (native only,
    /// opt-in: `--direct-dht`). The node is client-only (see `net::dht`).
    pub direct_dht: bool,
}

impl DiscoveryConfig {
    pub fn relay_urls(&self) -> Vec<String> {
        relays_or_default(&self.pkarr_relays)
    }
}

/// The endpoint builder for `cfg.mode`: `n0`/`both` publish and resolve EndpointIds (at n0's DNS, or
/// at `RIFTPIPE_IROH_PKARR`); `dht` has no address lookup service. Relays: n0's, or
/// `RIFTPIPE_IROH_RELAY` ([`super::transport::IrohNet`]).
/// `RIFTPIPE_PORTMAPPER=off` turns iroh's portmapper off ([`super::transport::portmapper_config`]).
pub fn endpoint_builder(cfg: &DiscoveryConfig) -> iroh::endpoint::Builder {
    super::transport::IrohNet::from_env()
        .builder(cfg.mode.uses_n0())
        .portmapper_config(super::transport::portmapper_config())
        .transport_config(super::transport::mesh_quic_config())
}

/// The key the board record is signed and stored under (derived from `board`).
pub fn board_key_for(board: &BoardSecret) -> SecretKey {
    SecretKey::from_bytes(&signing_seed_for(board))
}

/// Legacy v1 wrapper around [`board_key_for`].
pub fn board_key(secret: &[u8; 32]) -> SecretKey {
    board_key_for(&BoardSecret::Legacy(*secret))
}

/// Our record entry: `addr`'s addresses as [`encode_addrs`] trims them.
pub fn entry_of(addr: &EndpointAddr, now_ms: u64) -> Entry {
    Entry { id: *addr.id.as_bytes(), addr: encode_addrs(addr.addrs.iter()), seen_ms: now_ms }
}

/// postcard of the first relay URL and the first 3 IP addresses in `addrs` (custom
/// transports are left out), trimmed from the end (IPs first, then the relay) until the
/// encoding fits `MAX_ENTRY_ADDR_LEN`. The board record's entries and the peer book
/// (`PeerBook::addr`) both store this.
pub fn encode_addrs<'a>(addrs: impl Iterator<Item = &'a TransportAddr> + Clone) -> Vec<u8> {
    let relay = addrs.clone().filter(|a| a.is_relay()).take(1);
    let ips = addrs.filter(|a| a.is_ip()).take(3);
    let mut addrs: Vec<TransportAddr> = relay.chain(ips).cloned().collect();
    let mut bytes = postcard::to_allocvec(&addrs).unwrap_or_default();
    while bytes.len() > MAX_ENTRY_ADDR_LEN {
        addrs.pop();
        bytes = postcard::to_allocvec(&addrs).unwrap_or_default();
    }
    bytes
}

/// The dialable address of `id` at [`encode_addrs`] bytes (`None` if malformed or empty).
pub fn decode_addrs(id: &[u8; 32], bytes: &[u8]) -> Option<EndpointAddr> {
    let id = EndpointId::from_bytes(id).ok()?;
    let addrs: Vec<TransportAddr> = postcard::from_bytes(bytes).ok()?;
    (!addrs.is_empty()).then(|| EndpointAddr::from_parts(id, addrs))
}

/// The dialable address an entry describes (`None` if malformed).
pub fn addr_of(e: &Entry) -> Option<EndpointAddr> {
    let id = EndpointId::from_bytes(&e.id).ok()?;
    let addrs: Vec<TransportAddr> = postcard::from_bytes(&e.addr).ok()?;
    Some(EndpointAddr::from_parts(id, addrs))
}

/// Open the record inside a signed packet (`None` if absent or not sealed with `board`).
pub fn open_packet_for(board: &BoardSecret, p: &SignedPacket) -> Option<Record> {
    open_txt_for(board, &p.txt_records(TXT_NAME))
}

/// Legacy v1 wrapper around [`open_packet_for`].
pub fn open_packet(secret: &[u8; 32], p: &SignedPacket) -> Option<Record> {
    open_packet_for(&BoardSecret::Legacy(*secret), p)
}

/// Where the record is stored.
#[derive(Clone)]
pub enum Backend {
    /// A pkarr relay (HTTP GET/PUT `{url}/{z32 key}`).
    Relay(PkarrRelayClient),
    /// A direct BitTorrent-DHT client (BEP-44 mutable item under the board key).
    #[cfg(feature = "dht")]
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
            #[cfg(feature = "dht")]
            Backend::Dht(d) => tokio::time::timeout(Duration::from_millis(DHT_TIMEOUT_MS), d.get(&key)).await.ok()?,
        }
    }

    /// Store the packet, discarding the acknowledged replica count for a DHT put.
    pub async fn put(&self, p: &SignedPacket) -> Result<()> {
        self.put_with_count(p).await.map(|_| ())
    }

    /// Return the acknowledged replica count for a DHT put, or `None` for a relay.
    async fn put_with_count(&self, p: &SignedPacket) -> Result<Option<u32>> {
        match self {
            Backend::Relay(c) => tokio::time::timeout(Duration::from_millis(BACKEND_TIMEOUT_MS), c.publish(p))
                .await
                .map_err(|_| anyerr("pkarr relay timed out"))?
                .map(|()| None)
                .map_err(anyerr),
            #[cfg(feature = "dht")]
            Backend::Dht(d) => match tokio::time::timeout(Duration::from_millis(DHT_TIMEOUT_MS), d.put(p)).await {
                Ok(result) => result.map(Some),
                Err(_) => {
                    eprintln!("[rendezvous] BitTorrent DHT publish: stored_at=unknown (timed out)");
                    Err(anyerr("BitTorrent DHT timed out"))
                }
            },
        }
    }

    fn is_dht(&self) -> bool {
        #[cfg(feature = "dht")]
        {
            matches!(self, Backend::Dht(_))
        }
        #[cfg(not(feature = "dht"))]
        {
            false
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

/// The union of the fresh entries ([`Record::retain_fresh`]) in every backend's
/// record, plus the newest packet timestamp (µs) seen under the board key —
/// sealed by us or not — which the next publish must beat.
async fn resolve_with_seq_for(backends: &[Backend], board: &BoardSecret) -> ResolvedRecord {
    let key = board_key_for(board).public();
    let now = now_ms();
    let mut raw = Vec::new();
    for b in backends {
        if let Some(p) = b.get(key).await {
            raw.push((p.timestamp().as_micros(), p.txt_records(TXT_NAME)));
        }
    }
    merge_resolved_txt(board, raw.iter().map(|(ts, txt)| (*ts, txt.as_slice())), now)
}

/// The union of the fresh entries in every backend's record for `board` (empty if none has one).
pub async fn resolve_once_for(backends: &[Backend], board: &BoardSecret) -> Record {
    resolve_with_seq_for(backends, board).await.record
}

/// Legacy v1 wrapper around [`resolve_once_for`].
pub async fn resolve_once(backends: &[Backend], secret: &[u8; 32]) -> Record {
    resolve_once_for(backends, &BoardSecret::Legacy(*secret)).await
}

/// Sign the sealed `txt` under `board`'s key with sequence number `publish_seq_us(now, newest_seen_us)`.
pub fn sign_record_for(board: &BoardSecret, txt: &[String], newest_seen_us: Option<u64>) -> Result<SignedPacket> {
    let key = board_key_for(board);
    let draft = SignedPacket::from_txt_strings(&key, TXT_NAME, txt, RECORD_TTL_S).map_err(anyerr)?;
    let now_us = draft.timestamp().as_micros();
    let seq = publish_seq_us(now_us, newest_seen_us);
    if seq == now_us {
        return Ok(draft);
    }
    let sig = key.sign(&bep44_signable(seq, draft.encoded_packet()));
    let p = SignedPacket::from_parts_unchecked(
        key.public().as_bytes(),
        &sig.to_bytes(),
        Timestamp::from_micros(seq),
        draft.encoded_packet(),
    )
    .map_err(anyerr)?;
    SignedPacket::from_bytes(p.as_bytes()).map_err(anyerr)
}

/// Legacy v1 wrapper around [`sign_record_for`].
pub fn sign_record(secret: &[u8; 32], txt: &[String], newest_seen_us: Option<u64>) -> Result<SignedPacket> {
    sign_record_for(&BoardSecret::Legacy(*secret), txt, newest_seen_us)
}

/// Resolve, put `me` first, seal, sign (beating the newest stored packet), and PUT to every backend.
pub async fn publish_once_for(backends: &[Backend], board: &BoardSecret, me: &EndpointAddr) -> Result<(usize, usize)> {
    let out = publish_for(backends, board, me).await?;
    Ok((out.accepted, out.listed))
}

/// Legacy v1 wrapper around [`publish_once_for`].
pub async fn publish_once(backends: &[Backend], secret: &[u8; 32], me: &EndpointAddr) -> Result<(usize, usize)> {
    publish_once_for(backends, &BoardSecret::Legacy(*secret), me).await
}

struct PublishOutcome {
    accepted: usize,
    listed: usize,
    #[cfg(all(test, feature = "dht", feature = "http-server"))]
    retry_dht: bool,
}

async fn put_txt_for(
    backends: &[Backend],
    board: &BoardSecret,
    txt: &[String],
    newest_seen_us: Option<u64>,
) -> PublishPutOutcome {
    let packet = match sign_record_for(board, txt, newest_seen_us) {
        Ok(p) => p,
        Err(e) => return PublishPutOutcome::Failed(e.to_string()),
    };
    let mut accepted = 0;
    let mut last_err = None;
    let mut retry_dht = false;
    for b in backends {
        match b.put_with_count(&packet).await {
            Ok(stored_at) => {
                accepted += 1;
                retry_dht |= stored_at.is_some_and(|count| count < DHT_MIN_REPLICAS);
            }
            Err(e) => {
                retry_dht |= b.is_dht();
                last_err = Some(e);
            }
        }
    }
    if accepted == 0 {
        return PublishPutOutcome::Failed(
            last_err.map(|e| e.to_string()).unwrap_or_else(|| "no backends".to_string()),
        );
    }
    PublishPutOutcome::Accepted { accepted, retry_dht }
}

async fn publish_for(backends: &[Backend], board: &BoardSecret, me: &EndpointAddr) -> Result<PublishOutcome> {
    let resolved = resolve_with_seq_for(backends, board).await;
    let now = now_ms();
    let prepared = prepare_publish_txt(board, resolved, entry_of(me, now), now).map_err(anyerr)?;
    match put_txt_for(backends, board, &prepared.txt, prepared.newest_seen_us).await {
        PublishPutOutcome::Accepted { accepted, retry_dht } => {
            let _ = retry_dht;
            Ok(PublishOutcome {
                accepted,
                listed: prepared.listed,
                #[cfg(all(test, feature = "dht", feature = "http-server"))]
                retry_dht,
            })
        }
        PublishPutOutcome::Failed(err) => Err(anyerr(err)),
    }
}

#[cfg(all(test, feature = "dht", feature = "http-server"))]
async fn publish_and_verify_for(backends: &[Backend], board: &BoardSecret, me: &EndpointAddr) -> Result<PublishOutcome> {
    let out = publish_for(backends, board, me).await?;
    tokio::time::sleep(Duration::from_millis(riftpipe_core::network::rendezvous::VERIFY_DELAY_MS)).await;
    let rec = resolve_once_for(backends, board).await;
    if !rec.contains(me.id.as_bytes()) {
        return Err(anyerr("clobbered by a concurrent publish"));
    }
    Ok(out)
}

#[cfg(all(test, feature = "dht", feature = "http-server"))]
fn schedule_publish_result(
    sched: &mut riftpipe_core::network::rendezvous::PublishSchedule,
    now: u64,
    fp: Option<u64>,
    result: &Result<PublishOutcome>,
) {
    match result {
        Ok(out) if out.retry_dht => sched.on_partial_success(now, fp),
        _ => sched.on_result(now, fp, result.is_ok()),
    }
}

fn local_addr_of(addr: &EndpointAddr) -> Option<LocalAddr> {
    (!addr.addrs.is_empty()).then(|| LocalAddr {
        addr: encode_addrs(addr.addrs.iter()),
        has_relay: addr.addrs.iter().any(TransportAddr::is_relay),
    })
}

async fn drive_effects(
    machine: &mut RendezvousMachine,
    initial: Vec<RendezvousEffect>,
    backends: &[Backend],
    lookup: &MeshAddressLookup,
    sender: &GossipSender,
    relay_updates: &mut Option<Box<dyn Send>>,
) {
    let mut queue = VecDeque::from(initial);
    while let Some(effect) = queue.pop_front() {
        match effect {
            RendezvousEffect::LookupTxt { purpose } => {
                let resolved = resolve_with_seq_for(backends, machine.board()).await;
                let next = match purpose {
                    LookupPurpose::Resolve => machine.on_resolve_complete(
                        resolved,
                        |e| addr_of(e).map(|a| a.relay_urls().next().is_some()),
                        now_ms(),
                    ),
                    LookupPurpose::PrePublish => machine.on_pre_publish_lookup_complete(resolved, now_ms()),
                    LookupPurpose::VerifyPublish => machine.on_verify_lookup_complete(resolved, now_ms()),
                };
                queue.extend(next);
            }
            RendezvousEffect::PublishTxt { txt, newest_seen_us, .. } => {
                let outcome = put_txt_for(backends, machine.board(), &txt, newest_seen_us).await;
                queue.extend(machine.on_publish_put_complete(outcome, now_ms()));
            }
            RendezvousEffect::ScheduleTick { delay_ms } => {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                queue.extend(machine.on_scheduled_tick(now_ms()));
            }
            RendezvousEffect::SetRelayUpdates(active) => {
                if active {
                    relay_updates.get_or_insert_with(|| Box::new(lookup.start_relay_updates()));
                } else {
                    *relay_updates = None;
                }
            }
            RendezvousEffect::SeedPeers(entries) => {
                let ids: Vec<_> = entries
                    .iter()
                    .filter_map(addr_of)
                    .map(|addr| {
                        let id = addr.id;
                        lookup.add_endpoint_addr(addr);
                        id
                    })
                    .collect();
                // Deliver any relay from the final resolve before ending the phase.
                if matches!(queue.front(), Some(RendezvousEffect::SetRelayUpdates(false))) {
                    queue.pop_front();
                    *relay_updates = None;
                }
                if !ids.is_empty() {
                    eprintln!("[rendezvous] found {} peer(s) in the board record", ids.len());
                    if let Err(e) = sender.join_peers(ids).await {
                        eprintln!("[rendezvous] join_peers failed: {e}");
                    }
                }
            }
            RendezvousEffect::PublishSettled(settled) => match settled {
                PublishSettled::Ok { accepted, listed, retry_dht, retry_in_ms, should_log } => {
                    if retry_dht {
                        eprintln!(
                            "[rendezvous] BitTorrent DHT publish not sufficiently replicated — retrying in {}s",
                            retry_in_ms / 1000
                        );
                    }
                    if should_log {
                        eprintln!(
                            "[rendezvous] published board record ({listed} peer(s) listed) to {accepted}/{} backend(s)",
                            backends.len()
                        );
                    }
                }
                PublishSettled::Failed { reason, retry_in_ms, should_log } => {
                    if should_log {
                        let msg = match reason {
                            PublishFailure::RecordTooLarge => "record too large".to_string(),
                            PublishFailure::Transport(e) => e,
                            PublishFailure::Clobbered => "clobbered by a concurrent publish".to_string(),
                        };
                        eprintln!("[rendezvous] publish failed: {msg} — retrying in {}s", retry_in_ms / 1000);
                    }
                }
            },
        }
    }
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
    /// Start the board-record task for `board`, or `None` when `cfg.mode` doesn't use the
    /// record or no backend is usable. Resolves once immediately.
    pub fn spawn_for(
        endpoint: Endpoint,
        lookup: MeshAddressLookup,
        sender: GossipSender,
        board: BoardSecret,
        cfg: &DiscoveryConfig,
    ) -> Option<Rendezvous> {
        if !cfg.mode.uses_rendezvous() {
            return None;
        }
        let backends = relay_backends(&endpoint, &cfg.relay_urls());
        let direct_dht = {
            #[cfg(feature = "dht")]
            {
                cfg.direct_dht
            }
            #[cfg(not(feature = "dht"))]
            {
                if cfg.direct_dht {
                    eprintln!("[rendezvous] --direct-dht requested, but riftpipe was compiled without the `dht` feature");
                }
                false
            }
        };
        if backends.is_empty() && !direct_dht {
            eprintln!("[rendezvous] no usable backends (no pkarr relays, BitTorrent DHT off) — board record disabled");
            return None;
        }
        eprintln!(
            "[discovery] mode={} — board record via {} pkarr relay(s){}",
            cfg.mode.as_str(),
            backends.len(),
            if direct_dht { " + the BitTorrent DHT (client-only, starting)" } else { "" }
        );
        let me = endpoint.id();
        let config = RendezvousConfig::native_board(board, *me.as_bytes());
        Some(Self::spawn_with_backends(endpoint, lookup, sender, config, backends, direct_dht))
    }

    /// Legacy v1 wrapper around [`Rendezvous::spawn_for`].
    pub fn spawn(
        endpoint: Endpoint,
        lookup: MeshAddressLookup,
        sender: GossipSender,
        secret: [u8; 32],
        cfg: &DiscoveryConfig,
    ) -> Option<Rendezvous> {
        Self::spawn_for(endpoint, lookup, sender, BoardSecret::Legacy(secret), cfg)
    }

    /// Start the channel-record task for invite channel `secret`
    /// (`riftpipe_core::security::invite::InviteLink::channel_secret`), in any discovery mode:
    /// a requester has nothing else to find the board's owner devices by.
    /// An owner device (`publish == true`) publishes itself immediately; a requester
    /// (`publish == false`) only resolves. Returns `None` if no pkarr relay is usable.
    pub fn spawn_channel(
        endpoint: Endpoint,
        lookup: MeshAddressLookup,
        sender: GossipSender,
        secret: [u8; 32],
        cfg: &DiscoveryConfig,
        publish: bool,
    ) -> Option<Rendezvous> {
        let backends = relay_backends(&endpoint, &cfg.relay_urls());
        if backends.is_empty() {
            eprintln!("[rendezvous] no usable pkarr relays — invite channel record disabled");
            return None;
        }
        let me = endpoint.id();
        let config = RendezvousConfig::native_channel(BoardSecret::Legacy(secret), *me.as_bytes(), publish);
        Some(Self::spawn_with_backends(endpoint, lookup, sender, config, backends, false))
    }

    fn spawn_with_backends(
        endpoint: Endpoint,
        lookup: MeshAddressLookup,
        sender: GossipSender,
        config: RendezvousConfig,
        backends: Vec<Backend>,
        start_dht: bool,
    ) -> Rendezvous {
        #[cfg(feature = "dht")]
        let mut backends = backends;
        let mut relay_updates: Option<Box<dyn Send>> =
            (!backends.is_empty()).then(|| Box::new(lookup.start_relay_updates()) as Box<dyn Send>);
        let (want, mut want_rx) = unbounded_channel::<()>();
        // On an invite channel the owner publishes immediately on the first tick before resolving;
        // board peers and invite requesters resolve immediately.
        if !(config.kind == riftpipe_core::network::rendezvous::RecordKind::InviteChannel && config.publish) {
            let _ = want.send(());
        }
        #[cfg(feature = "dht")]
        let rewant = want.clone();
        #[cfg(not(feature = "dht"))]
        let _ = start_dht;
        // Off the async workers: `Dht::client()` resolves its bootstrap hosts synchronously.
        #[cfg(feature = "dht")]
        let mut dht_start = start_dht.then(|| {
            Box::pin(async {
                let start = tokio::task::spawn_blocking(DirectDht::start);
                match tokio::time::timeout(Duration::from_millis(DHT_START_TIMEOUT_MS), start).await {
                    Ok(Ok(dht)) => dht,
                    Ok(Err(_)) => None,
                    Err(_) => {
                        eprintln!("[rendezvous] BitTorrent DHT start timed out");
                        None
                    }
                }
            })
        });
        let task = tokio::spawn(async move {
            let mut machine = RendezvousMachine::new(
                config,
                now_ms(),
                rand::random::<u64>(),
            );
            let mut tick = interval(Duration::from_millis(TICK_MS));
            tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                #[cfg(feature = "dht")]
                tokio::select! {
                    // A want (resolve) beats a due publish: the first resolve must not
                    // wait behind a whole publish-and-verify (a joiner whose ticket
                    // host is gone has no other way to find peers).
                    biased;
                    w = want_rx.recv() => {
                        if w.is_none() {
                            break;
                        }
                        while want_rx.try_recv().is_ok() {}
                        // Nothing to ask yet (the DHT is still starting): it re-wants when up.
                        if backends.is_empty() {
                            continue;
                        }
                        let fx = machine.on_want_peers(now_ms());
                        drive_effects(&mut machine, fx, &backends, &lookup, &sender, &mut relay_updates).await;
                    }
                    dht = async { dht_start.as_mut().expect("guarded").await }, if dht_start.is_some() => {
                        dht_start = None;
                        match dht {
                            Some(dht) => {
                                if backends.is_empty() {
                                    relay_updates = Some(Box::new(lookup.start_relay_updates()));
                                }
                                backends.push(Backend::Dht(dht));
                                eprintln!("[rendezvous] BitTorrent DHT ready (client-only)");
                                let _ = rewant.send(());
                            }
                            None if backends.is_empty() => {
                                eprintln!(
                                    "[rendezvous] no usable backends (no pkarr relays, BitTorrent DHT failed to start) — board record disabled"
                                );
                                break;
                            }
                            None => {}
                        }
                    }
                    _ = tick.tick() => {
                        if backends.is_empty() {
                            continue;
                        }
                        let fx = machine.on_tick(now_ms(), local_addr_of(&endpoint.addr()));
                        drive_effects(&mut machine, fx, &backends, &lookup, &sender, &mut relay_updates).await;
                    }
                }
                #[cfg(not(feature = "dht"))]
                tokio::select! {
                    biased;
                    w = want_rx.recv() => {
                        if w.is_none() {
                            break;
                        }
                        while want_rx.try_recv().is_ok() {}
                        if backends.is_empty() {
                            continue;
                        }
                        let fx = machine.on_want_peers(now_ms());
                        drive_effects(&mut machine, fx, &backends, &lookup, &sender, &mut relay_updates).await;
                    }
                    _ = tick.tick() => {
                        if backends.is_empty() {
                            continue;
                        }
                        let fx = machine.on_tick(now_ms(), local_addr_of(&endpoint.addr()));
                        drive_effects(&mut machine, fx, &backends, &lookup, &sender, &mut relay_updates).await;
                    }
                }
            }
        });
        Rendezvous { want, task }
    }

    /// Ask for a resolve (paced by `ResolveGate`): the mesh lost every neighbour.
    pub fn want_peers(&self) {
        let _ = self.want.send(());
    }
}

#[cfg(all(test, feature = "dht", feature = "http-server"))]
mod tests {
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use super::*;
    use futures_util::{FutureExt, StreamExt};
    use iroh::address_lookup::AddressLookup;
    use iroh::endpoint::presets;
    use riftpipe_core::network::rendezvous::{
        seal_txt, PublishSchedule, ENTRY_MAX_AGE_MS, PUBLISH_EVERY_MS, PUBLISH_MIN_GAP_MS, PUBLISH_RETRY_MIN_MS,
        VERIFY_DELAY_MS,
    };
    use tokio::{net::UdpSocket, task::JoinSet};

    use crate::net::pkarr_relay::LocalPkarrRelay;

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

    struct DhtWithPutLoss {
        _nodes: [mainline::Testnet; 3],
        _proxies: JoinSet<()>,
        client: Arc<DirectDht>,
        drop_puts: Arc<AtomicBool>,
        dropped: Arc<AtomicUsize>,
    }

    impl DhtWithPutLoss {
        async fn spawn() -> Self {
            // Use independent one-node testnets so their replies never advertise an
            // unproxied address for another node. Two proxies drop only KRPC puts;
            // both nodes are still visible during discovery and reads.
            let nodes: [mainline::Testnet; 3] = tokio::task::spawn_blocking(|| {
                std::array::from_fn(|_| mainline::Testnet::builder(1).build().expect("testnet node"))
            })
            .await
            .unwrap();
            let mut bootstrap = nodes[0].bootstrap.clone();
            let drop_puts = Arc::new(AtomicBool::new(true));
            let dropped = Arc::new(AtomicUsize::new(0));
            let mut proxies = JoinSet::new();
            for node in &nodes[1..] {
                let upstream: SocketAddr = node.bootstrap[0].parse().unwrap();
                let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
                bootstrap.push(socket.local_addr().unwrap().to_string());
                let (drop_puts, dropped) = (drop_puts.clone(), dropped.clone());
                proxies.spawn(async move {
                    let mut buf = [0; 1500];
                    let mut client = None;
                    while let Ok((len, from)) = socket.recv_from(&mut buf).await {
                        let packet = &buf[..len];
                        if from == upstream {
                            if let Some(to) = client {
                                socket.send_to(packet, to).await.unwrap();
                            }
                        } else if drop_puts.load(Ordering::Relaxed) && packet.windows(8).any(|w| w == b"1:q3:put") {
                            dropped.fetch_add(1, Ordering::Relaxed);
                        } else {
                            client = Some(from);
                            socket.send_to(packet, upstream).await.unwrap();
                        }
                    }
                });
            }
            let client = DirectDht::on_testnet(&bootstrap);
            Self { _nodes: nodes, _proxies: proxies, client, drop_puts, dropped }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn under_replicated_dht_publish_backs_off_while_the_relay_serves_the_record() {
        let dht = DhtWithPutLoss::spawn().await;
        let relay = LocalPkarrRelay::spawn("127.0.0.1:0").unwrap();
        let ep = local_endpoint().await;
        let mut backends = relay_backends(&ep, &[relay.url().to_string()]);
        backends.push(Backend::Dht(dht.client.clone()));
        let (s, me) = (secret(), ep.addr());
        let fp = Some(1);
        let mut sched = PublishSchedule::new(0, 1);
        let mut now = 0;
        for delay in [PUBLISH_RETRY_MIN_MS, PUBLISH_RETRY_MIN_MS * 2] {
            let result = publish_and_verify_for(&backends, &BoardSecret::Legacy(s), &me).await;
            let out = result.as_ref().expect("one DHT node and the relay still accept the packet");
            assert_eq!((out.accepted, out.listed), (2, 1));
            assert!(out.retry_dht, "one acknowledgment is not enough");
            let rec = resolve_once(&backends[..1], &s).await;
            assert_eq!(rec.entries[0].id, *me.id.as_bytes(), "the relay alone serves the record");
            schedule_publish_result(&mut sched, now, fp, &result);
            assert_eq!(sched.retry_in_ms(now), delay);
            assert!(!sched.due(now + delay - 1, fp));
            let mut relay_arrival = sched.clone();
            relay_arrival.on_relay(now + 1, true);
            assert!(relay_arrival.due(now + 1, fp), "the first relay address still publishes immediately");
            now += delay;
            assert!(sched.due(now, fp));
        }
        assert_eq!(dht.dropped.load(Ordering::Relaxed), 4, "two nodes dropped each of two puts");

        dht.drop_puts.store(false, Ordering::Relaxed);
        let result = publish_and_verify_for(&backends, &BoardSecret::Legacy(s), &me).await;
        let out = result.as_ref().expect("publish after loss recovers");
        assert_eq!(out.accepted, 2);
        assert!(!out.retry_dht, "three acknowledgments are enough");
        schedule_publish_result(&mut sched, now, fp, &result);
        assert!(sched.retry_in_ms(now) >= PUBLISH_EVERY_MS * 8 / 10, "back to the periodic schedule");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rendezvous_republishes_to_the_relay_after_a_sparse_dht_put() {
        let dht = DhtWithPutLoss::spawn().await;
        let relay = LocalPkarrRelay::spawn("127.0.0.1:0").unwrap();
        let ep = local_endpoint().await;
        let mut backends = relay_backends(&ep, &[relay.url().to_string()]);
        backends.push(Backend::Dht(dht.client.clone()));
        let gossip = iroh_gossip::Gossip::builder().spawn(ep.clone());
        let (sender, _receiver) =
            gossip.subscribe(iroh_gossip::TopicId::from_bytes([9; 32]), vec![]).await.unwrap().split();
        let s = secret();
        let key = board_key(&s).public();
        let lookup = MeshAddressLookup::default();
        let cfg = RendezvousConfig::native_board(BoardSecret::Legacy(s), *ep.id().as_bytes());
        let _rendezvous = Rendezvous::spawn_with_backends(ep.clone(), lookup, sender, cfg, backends, false);

        let relay = &relay;
        let wait_for_put = |after: Option<u64>| async move {
            loop {
                if let Some(packet) = relay.get(&key) {
                    if after.is_none_or(|seq| packet.timestamp().as_micros() > seq) {
                        break packet;
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let first = tokio::time::timeout(Duration::from_millis(DHT_TIMEOUT_MS), wait_for_put(None))
            .await
            .expect("the task should publish to the relay");
        // No relay address (Minimal endpoint), and the deadline is shorter than
        // both an address-change publish and the earliest periodic refresh.
        let retry_window = Duration::from_millis(PUBLISH_MIN_GAP_MS.min(PUBLISH_EVERY_MS / 10));
        let second = tokio::time::timeout(retry_window, wait_for_put(Some(first.timestamp().as_micros())))
            .await
            .expect("the task should publish to the relay again after the sparse DHT put");
        assert!(dht.dropped.load(Ordering::Relaxed) >= 2, "the first DHT PUT was dropped at two nodes");
        let record = open_packet(&s, &second).expect("the second relay PUT contains the board record");
        assert_eq!(record.entries[0].id, *ep.id().as_bytes());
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
        let txt = seal_txt(&s, &Record { entries: vec![stale] }).unwrap();
        let p = SignedPacket::from_txt_strings(&board_key(&s), TXT_NAME, &txt, RECORD_TTL_S).unwrap();
        backends[0].put(&p).await.unwrap();
        let stored = relay.get(&board_key(&s).public()).and_then(|p| open_packet(&s, &p)).unwrap();
        assert_eq!(stored.entries.len(), 1, "the relay still holds the stale entry");
        assert!(resolve_once(&backends, &s).await.entries.is_empty(), "resolve drops it");
        tokio::time::sleep(Duration::from_millis(2)).await;
        let (_, listed) = publish_once(&backends, &s, &ep.addr()).await.unwrap();
        assert_eq!(listed, 1);
        let rec = resolve_once(&backends, &s).await;
        assert_eq!(rec.entries.iter().map(|e| e.id).collect::<Vec<_>>(), vec![*ep.id().as_bytes()]);
    }

    /// Store `entries` sealed under `s`'s board key, signed with sequence `seq_us`.
    async fn store(backends: &[Backend], s: &[u8; 32], entries: Vec<Entry>, seq_us: Option<u64>) {
        let txt = seal_txt(s, &Record { entries }).unwrap();
        backends[0].put(&sign_record(s, &txt, seq_us).unwrap()).await.unwrap();
    }

    /// A peer whose clock runs an hour fast stored the newest packet: our
    /// publish must still be accepted (sequence = its timestamp + 1), not
    /// refused as older until our clock catches up.
    #[tokio::test(flavor = "multi_thread")]
    async fn publish_beats_a_packet_from_a_fast_clock() {
        let relay = LocalPkarrRelay::spawn("127.0.0.1:0").unwrap();
        let (ep, fast) = (local_endpoint().await, local_endpoint().await);
        let backends = relay_backends(&ep, &[relay.url().to_string()]);
        let s = secret();
        let hour_ahead_us = (now_ms() + 3_600_000) * 1_000;
        store(&backends, &s, vec![entry_of(&fast.addr(), now_ms())], Some(hour_ahead_us)).await;
        publish_once(&backends, &s, &ep.addr()).await.expect("publish despite the fast clock");
        let p = relay.get(&board_key(&s).public()).unwrap();
        assert!(p.timestamp().as_micros() > hour_ahead_us);
        let ids: Vec<_> = open_packet(&s, &p).unwrap().entries.iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![*ep.id().as_bytes(), *fast.id().as_bytes()]);
    }

    /// A replayed old record, or one stamped far in the future, seeds no peers.
    #[tokio::test(flavor = "multi_thread")]
    async fn resolve_drops_stale_and_future_entries() {
        let relay = LocalPkarrRelay::spawn("127.0.0.1:0").unwrap();
        let (ep, a, b, c) = (local_endpoint().await, local_endpoint().await, local_endpoint().await, local_endpoint().await);
        let backends = relay_backends(&ep, &[relay.url().to_string()]);
        let s = secret();
        let now = now_ms();
        let entries = vec![
            entry_of(&a.addr(), now + 3_600_000),
            entry_of(&b.addr(), now - riftpipe_core::network::rendezvous::ENTRY_MAX_AGE_MS - 1_000),
            entry_of(&c.addr(), now - 1_000),
        ];
        store(&backends, &s, entries, None).await;
        let ids: Vec<_> = resolve_once(&backends, &s).await.entries.iter().map(|e| e.id).collect();
        assert_eq!(ids, vec![*c.id().as_bytes()]);
    }

    #[test]
    fn entry_of_caps_a_huge_relay_url() {
        let id = SecretKey::generate().public();
        let relay: iroh::RelayUrl = format!("https://{}.example.com/", "r".repeat(1_000)).parse().unwrap();
        let ip = TransportAddr::Ip("10.0.0.1:1234".parse().unwrap());
        let e = entry_of(&EndpointAddr::from_parts(id, [TransportAddr::Relay(relay.clone()), ip.clone()]), 1);
        assert!(e.addr.len() <= MAX_ENTRY_ADDR_LEN, "{} bytes", e.addr.len());
        assert!(seal_txt(&[1; 32], &Record { entries: vec![e] }).is_ok());
        // A normal address is kept whole.
        let short: iroh::RelayUrl = "https://euw1-1.relay.n0.iroh-canary.iroh.link./".parse().unwrap();
        let addr = EndpointAddr::from_parts(id, [TransportAddr::Relay(short), ip]);
        assert_eq!(addr_of(&entry_of(&addr, 1)), Some(addr));
    }

    /// `encode_addrs` keeps the first relay and the first 3 IPs in the order given (the peer
    /// book passes the addresses in active use first), and `decode_addrs` reads them back.
    #[test]
    fn encode_addrs_keeps_one_relay_and_the_first_three_ips() {
        let id = SecretKey::generate().public();
        let relays: Vec<TransportAddr> = ["https://a.example.com/", "https://b.example.com/"]
            .iter()
            .map(|u| TransportAddr::Relay(u.parse().unwrap()))
            .collect();
        let ips: Vec<TransportAddr> =
            (1..=5).map(|i| TransportAddr::Ip(format!("10.0.0.{i}:1000").parse().unwrap())).collect();
        let given: Vec<TransportAddr> = [ips[4].clone(), relays[1].clone()]
            .into_iter()
            .chain(relays[..1].iter().cloned())
            .chain(ips[..4].iter().cloned())
            .collect();
        let back = decode_addrs(id.as_bytes(), &encode_addrs(given.iter())).expect("decodes");
        let want = [relays[1].clone(), ips[4].clone(), ips[0].clone(), ips[1].clone()];
        assert_eq!(back, EndpointAddr::from_parts(id, want));
        assert_eq!(decode_addrs(id.as_bytes(), &encode_addrs([].iter())), None, "no addresses");
        assert_eq!(decode_addrs(id.as_bytes(), &[0xff, 0xff]), None, "malformed");
    }

    /// A full record (6 members, realistic relay + 3 IPv4/IPv6 addresses each)
    /// still signs into a pkarr packet under the 1000-byte DNS limit.
    #[test]
    fn a_full_record_fits_a_signed_packet() {
        let relay: iroh::RelayUrl = "https://euw1-1.relay.n0.iroh-canary.iroh.link./".parse().unwrap();
        let entries: Vec<Entry> = (0..6u16)
            .map(|i| {
                let addrs = [
                    TransportAddr::Relay(relay.clone()),
                    TransportAddr::Ip(format!("192.168.1.{i}:5{i}000").parse().unwrap()),
                    TransportAddr::Ip(format!("[2001:db8::{i}:1]:5{i}001").parse().unwrap()),
                    TransportAddr::Ip(format!("[fe80::{i}:2]:5{i}002").parse().unwrap()),
                ];
                entry_of(&EndpointAddr::from_parts(SecretKey::generate().public(), addrs), 1_000 + i as u64)
            })
            .collect();
        let s = secret();
        let p = sign_record(&s, &seal_txt(&s, &Record { entries }).unwrap(), None).expect("fits");
        assert!(p.encoded_packet().len() <= 1000, "{} bytes", p.encoded_packet().len());
        assert!(!open_packet(&s, &p).unwrap().entries.is_empty());
    }

    /// At spawn both the initial want and the first publish tick are ready; the
    /// resolve must run first, so a listed peer is seeded well before a
    /// publish-and-verify (≥ VERIFY_DELAY_MS) could finish.
    #[tokio::test(flavor = "multi_thread")]
    async fn first_resolve_runs_before_the_first_publish() {
        let relay = LocalPkarrRelay::spawn("127.0.0.1:0").unwrap();
        let (ep, peer) = (local_endpoint().await, local_endpoint().await);
        let backends = relay_backends(&ep, &[relay.url().to_string()]);
        let s = secret();
        store(&backends, &s, vec![entry_of(&peer.addr(), now_ms())], None).await;
        let gossip = iroh_gossip::Gossip::builder().spawn(ep.clone());
        let (sender, _receiver) =
            gossip.subscribe(iroh_gossip::TopicId::from_bytes([8; 32]), vec![]).await.unwrap().split();
        // Our address is known, so the first tick has a publish due.
        while ep.addr().addrs.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let lookup = MeshAddressLookup::default();
        let cfg = DiscoveryConfig { mode: DiscoveryMode::Dht, pkarr_relays: Some(vec![relay.url().into()]), ..Default::default() };
        let _r = Rendezvous::spawn(ep.clone(), lookup.clone(), sender, s, &cfg).expect("spawns");
        let deadline = std::time::Instant::now() + Duration::from_millis(VERIFY_DELAY_MS / 2);
        while lookup.resolve(peer.id()).is_none() {
            assert!(std::time::Instant::now() < deadline, "the first resolve waited behind a publish");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn third_quick_resolve_delivers_a_relay_after_slow_publish_verification() {
        use crate::net::mesh_address_lookup::RELAY_UPDATE_HARD_CAP;
        use riftpipe_core::network::rendezvous::RESOLVE_UNDIALABLE_GAPS_MS;
        use tiny_http::{Method, Response, Server};
        use tokio::time::{sleep, timeout, Instant};

        let ep = Endpoint::builder(presets::Minimal)
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let gossip = iroh_gossip::Gossip::builder().spawn(ep.clone());
        let (sender, _receiver) = gossip.subscribe(iroh_gossip::TopicId::from_bytes([8; 32]), vec![]).await.unwrap().split();
        timeout(Duration::from_secs(5), async {
            while ep.addr().ip_addrs().next().is_none() {
                sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("the first tick can publish");

        let s = secret();
        let lan = EndpointAddr::new(SecretKey::generate().public()).with_ip_addr("192.0.2.1:4242".parse().unwrap());
        let other = EndpointAddr::new(SecretKey::generate().public()).with_ip_addr("192.0.2.2:4242".parse().unwrap());
        let relayed = lan.clone().with_relay_url("https://relay.example/".parse().unwrap());
        let packet = |addr: &EndpointAddr| {
            let now = now_ms();
            let rec = Record { entries: vec![entry_of(addr, now), entry_of(&other, now)] };
            sign_record(&s, &seal_txt(&s, &rec).unwrap(), None).unwrap().to_relay_payload().to_vec()
        };
        let (lan_record, relay_record) = (packet(&lan), packet(&relayed));
        let server = Server::http("127.0.0.1:0").unwrap();
        let cfg = DiscoveryConfig {
            mode: DiscoveryMode::Dht,
            pkarr_relays: Some(vec![format!("http://{}", server.server_addr().to_ip().unwrap())]),
            ..Default::default()
        };
        let backend = tokio::task::spawn_blocking(move || {
            let next = |method: Method| {
                let req = server.recv_timeout(Duration::from_secs(14)).unwrap().expect("next board-record request");
                assert_eq!(*req.method(), method);
                req
            };
            next(Method::Get).respond(Response::from_data(lan_record.clone())).unwrap(); // Initial resolve.
            next(Method::Get).respond(Response::from_data(lan_record.clone())).unwrap(); // Publish pre-read.
            let mut put = next(Method::Put);
            let mut published = Vec::new();
            put.as_reader().read_to_end(&mut published).unwrap();
            put.respond(Response::empty(204)).unwrap();
            let verify = next(Method::Get);
            // The verification GET follows VERIFY_DELAY_MS. Its own delay pushes
            // the first quick resolve well past the nominal 2 s gap.
            std::thread::sleep(Duration::from_secs(3));
            verify.respond(Response::from_data(published)).unwrap();
            for payload in [lan_record.clone(), lan_record, relay_record] {
                next(Method::Get).respond(Response::from_data(payload)).unwrap();
            }
        });

        let lookup = MeshAddressLookup::default();
        let _rendezvous = Rendezvous::spawn(ep, lookup.clone(), sender, s, &cfg).expect("board-record producer");
        let mut watch = timeout(Duration::from_secs(5), async {
            loop {
                if let Some(watch) = lookup.resolve(lan.id) {
                    break watch;
                }
                sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("initial resolve seeds the LAN address");
        let opened = Instant::now();
        assert_eq!(watch.next().await.unwrap().unwrap().into_endpoint_addr(), lan);
        let mut other_watch = lookup.resolve(other.id).unwrap();
        assert!(other_watch.next().await.is_some());
        assert!(other_watch.next().now_or_never().is_none());

        let relay = timeout(Duration::from_secs(30), watch.next()).await.unwrap();
        assert_eq!(relay.expect("the original watch did not close before the third quick resolve").unwrap().into_endpoint_addr(), relayed);
        let former_deadline = Duration::from_millis(RESOLVE_UNDIALABLE_GAPS_MS.iter().sum::<u64>() + TICK_MS);
        let took = opened.elapsed();
        assert!(took > former_deadline, "the third retry arrived after the former deadline");
        assert!(took < RELAY_UPDATE_HARD_CAP, "the relay arrived within the dial's lookup cap");
        eprintln!("the original lookup received the third-retry relay after {took:?}");
        assert!(timeout(Duration::from_secs(1), other_watch.next()).await.unwrap().is_none(), "the other watch ends when the quick-resolve phase ends");
        assert_eq!(lookup.resolve(other.id).unwrap().count().now_or_never(), Some(1));
        backend.await.unwrap();
    }

    /// `dht` mode's endpoint has exactly one address-lookup service — our
    /// MeshAddressLookup — so nothing publishes to or resolves via n0 DNS; `n0`
    /// mode adds n0's pkarr publisher and DNS resolver on top.
    #[tokio::test(flavor = "multi_thread")]
    async fn dht_mode_binds_no_n0_lookup_services() {
        let services = |mode| async move {
            let cfg = DiscoveryConfig { mode, ..Default::default() };
            let ep = endpoint_builder(&cfg)
                .relay_mode(iroh::RelayMode::Disabled)
                .address_lookup(MeshAddressLookup::default())
                .bind()
                .await
                .expect("bind");
            let n = ep.address_lookup().expect("open").len();
            ep.close().await;
            n
        };
        assert_eq!(services(DiscoveryMode::Dht).await, 1, "only the mesh address lookup");
        assert!(services(DiscoveryMode::N0).await > 1, "n0 mode adds n0's lookup services");
    }

    /// A backend that accepts the connection and never answers costs one
    /// BACKEND_TIMEOUT_MS, and the other backends' records still come through.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unresponsive_backend_times_out() {
        let blackhole = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let hole = format!("http://{}", blackhole.local_addr().unwrap());
        let relay = LocalPkarrRelay::spawn("127.0.0.1:0").unwrap();
        let (ep, peer) = (local_endpoint().await, local_endpoint().await);
        let s = secret();
        store(&relay_backends(&ep, &[relay.url().to_string()]), &s, vec![entry_of(&peer.addr(), now_ms())], None).await;
        let backends = relay_backends(&ep, &[hole, relay.url().to_string()]);
        let started = std::time::Instant::now();
        let rec = resolve_once(&backends, &s).await;
        let took = started.elapsed();
        assert_eq!(rec.entries.len(), 1, "the working relay's record still resolves");
        assert!(took >= Duration::from_millis(BACKEND_TIMEOUT_MS), "waited on the black hole: {took:?}");
        assert!(took < Duration::from_millis(BACKEND_TIMEOUT_MS + 5_000), "bounded by the timeout: {took:?}");
        drop(blackhole);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_relay_wait_in_n0_mode_or_without_a_board_backend() {
        let ep = local_endpoint().await;
        let gossip = iroh_gossip::Gossip::builder().spawn(ep.clone());
        let topic = gossip.subscribe(iroh_gossip::TopicId::from_bytes([7; 32]), vec![]).await.unwrap();
        let (sender, _receiver) = topic.split();
        let n0 = DiscoveryConfig::default();
        assert!(Rendezvous::spawn(ep.clone(), MeshAddressLookup::default(), sender.clone(), secret(), &n0).is_none());
        let none = DiscoveryConfig { mode: DiscoveryMode::Dht, pkarr_relays: Some(vec![]), ..Default::default() };
        let lookup = MeshAddressLookup::default();
        let lan = EndpointAddr::new(SecretKey::generate().public()).with_ip_addr("192.168.1.2:4242".parse().unwrap());
        lookup.add_endpoint_addr(lan.clone());
        assert!(Rendezvous::spawn(ep.clone(), lookup.clone(), sender, secret(), &none).is_none());
        assert_eq!(lookup.resolve(lan.id).unwrap().count().now_or_never(), Some(1), "no producer: do not wait");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn creator_bound_rendezvous_roundtrip_and_v1_isolation() {
        let relay = LocalPkarrRelay::spawn("127.0.0.1:0").unwrap();
        let ep = local_endpoint().await;
        let backends = relay_backends(&ep, &[relay.url().to_string()]);
        let nonce = [0x21u8; 32];
        let creator = [0x42u8; 32];
        let bound = BoardSecret::CreatorBound { nonce, creator };
        let (accepted, listed) = publish_once_for(&backends, &bound, &ep.addr()).await.unwrap();
        assert_eq!((accepted, listed), (1, 1));
        let rec = resolve_once_for(&backends, &bound).await;
        assert_eq!(rec.entries.len(), 1);
        assert_eq!(rec.entries[0].id, *ep.id().as_bytes());
        let pkt = relay.get(&board_key_for(&bound).public()).expect("packet stored");
        assert!(open_packet_for(&bound, &pkt).is_some());
        let base = blake3::derive_key("riftpipe creator secret v1", &[nonce, creator].concat());
        assert!(open_packet_for(&BoardSecret::Legacy(base), &pkt).is_none());
        assert!(open_packet(&base, &pkt).is_none());
    }
}
