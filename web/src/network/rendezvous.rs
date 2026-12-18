//! Browser driver for the board rendezvous record — the wasm twin of the native
//! `net::rendezvous` (same names, same log lines). `riftpipe_core::network::rendezvous`
//! holds the record format, crypto and pacing policy.
//!
//! In `setDiscovery("dht" | "both", …)` mode every page peer resolves the board's
//! sealed record at session start and on total neighbour loss (seeding the
//! listed addresses into the endpoint's `MemoryLookup` and joining them), and
//! publishes itself into the record every ~5 min or when its address changes.
//! Browsers can't speak UDP, so they reach the BitTorrent DHT only through pkarr
//! relays (HTTP GET/PUT, CORS).

use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::Future;

use futures_util::future::Either;
use futures_util::{FutureExt, StreamExt};
use iroh::address_lookup::{MemoryLookup, PkarrPublisher, PkarrRelayClient, PkarrResolver};
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey, TransportAddr};
use iroh_dns::pkarr::{SignedPacket, Timestamp};
use iroh_gossip::GossipSender;
use wasm_bindgen::prelude::*;

pub use riftpipe_core::network::rendezvous::DiscoveryMode;
use riftpipe_core::security::crypto::BoardSecret;
use riftpipe_core::network::rendezvous::{
    bep44_signable, merge_resolved_txt, open_txt_for, parse_relays, prepare_publish_txt, publish_seq_us,
    relays_or_default, resolve_reusable, signing_seed_for, Entry, LocalAddr, LookupPurpose, PublishFailure,
    PublishPutOutcome, PublishSettled, Record, RecordKind, RendezvousConfig, RendezvousEffect, RendezvousMachine,
    ResolvedRecord, BACKEND_TIMEOUT_MS, MAX_ENTRY_ADDR_LEN, RECORD_TTL_S, TICK_MS, TXT_NAME,
};

/// How this page's endpoint finds its peers (set by [`set_discovery`]).
#[derive(Clone, Debug, Default)]
pub struct WebDiscovery {
    pub mode: DiscoveryMode,
    /// `None` = `DEFAULT_PKARR_RELAYS`; `Some(vec![])` = no relays.
    pub pkarr_relays: Option<Vec<String>>,
    /// The only iroh relay the page's endpoint uses (`setIrohNet`); `None` = n0's relays.
    pub iroh_relay: Option<iroh::RelayUrl>,
    /// The pkarr relay the endpoint publishes and resolves EndpointIds at in `n0`/`both` mode, in place of
    /// n0's DNS (`setIrohNet`).
    pub iroh_pkarr: Option<url::Url>,
}

impl WebDiscovery {
    pub fn relay_urls(&self) -> Vec<String> {
        relays_or_default(&self.pkarr_relays)
    }

    /// Where invite channel records live (`crate::security::invite`), whatever the discovery mode: the
    /// `setDiscovery` pkarr relays when given, else the `setIrohNet` pkarr relay (a hermetic
    /// page has no other), else the defaults.
    pub fn channel_relay_urls(&self) -> Vec<String> {
        match (&self.pkarr_relays, &self.iroh_pkarr) {
            (None, Some(pkarr)) => vec![pkarr.as_str().trim_end_matches('/').to_string()],
            _ => self.relay_urls(),
        }
    }
}

thread_local! {
    static CONFIG: RefCell<WebDiscovery> = RefCell::new(WebDiscovery::default());
}

/// The page's current discovery settings.
pub fn current() -> WebDiscovery {
    CONFIG.with(|c| c.borrow().clone())
}

/// Choose how peers find each other: `mode` = `n0` (default) | `dht` | `both`;
/// `relays` = comma-separated pkarr relay URLs, `""` for the defaults, `none`
/// for no relays. Call before `irohConnect`: the page's endpoint is bound once,
/// so a later call doesn't affect it.
#[wasm_bindgen(js_name = setDiscovery)]
pub fn set_discovery(mode: &str, relays: &str) -> Result<(), JsValue> {
    let mode = DiscoveryMode::parse(mode)
        .ok_or_else(|| JsValue::from_str(&format!("unknown discovery mode {mode} (expected n0|dht|both)")))?;
    let pkarr_relays = parse_relays(relays).map_err(|p| JsValue::from_str(&format!("bad pkarr relay {p}")))?;
    CONFIG.with(|c| {
        let mut c = c.borrow_mut();
        c.mode = mode;
        c.pkarr_relays = pkarr_relays;
    });
    Ok(())
}

/// Point the page's endpoint at an iroh relay and a pkarr relay instead of n0's relays and DNS (the
/// e2e harness does, for a hermetic gate: docs/ci.md → Hermetic network). Each is an `http(s)://` URL,
/// or `""` for n0's. Call before `irohConnect`, like `setDiscovery`. The rules are the native
/// `net::transport::IrohNet`'s: a relay without a pkarr URL means no EndpointId lookup at all.
#[wasm_bindgen(js_name = setIrohNet)]
pub fn set_iroh_net(relay: &str, pkarr: &str) -> Result<(), JsValue> {
    let relay = http_url(relay).map_err(|v| JsValue::from_str(&format!("bad iroh relay {v}")))?;
    let pkarr = http_url(pkarr).map_err(|v| JsValue::from_str(&format!("bad pkarr url {v}")))?;
    CONFIG.with(|c| {
        let mut c = c.borrow_mut();
        c.iroh_relay = relay.map(iroh::RelayUrl::from);
        c.iroh_pkarr = pkarr;
    });
    Ok(())
}

/// `""` (or blank) = `None`; an `http(s)://` URL; anything else = `Err(the value)`.
fn http_url(v: &str) -> Result<Option<url::Url>, String> {
    let v = v.trim();
    if v.is_empty() {
        return Ok(None);
    }
    match url::Url::parse(v) {
        Ok(u) if matches!(u.scheme(), "http" | "https") => Ok(Some(u)),
        _ => Err(v.to_string()),
    }
}

/// The endpoint builder for `cfg`, by the native `net::transport::IrohNet` rules. Nothing from
/// `setIrohNet`: `n0`/`both` = `presets::N0`, `dht` = no address lookup + n0's relays. Otherwise
/// relays: `iroh_relay` only (or n0's), and `n0`/`both` publish + resolve at `iroh_pkarr` (none
/// without it).
pub fn endpoint_builder(cfg: &WebDiscovery) -> iroh::endpoint::Builder {
    let lookup = cfg.mode.uses_n0();
    if cfg.iroh_relay.is_none() && cfg.iroh_pkarr.is_none() {
        return if lookup {
            Endpoint::builder(presets::N0)
        } else {
            Endpoint::builder(presets::Minimal).relay_mode(iroh::endpoint::default_relay_mode())
        };
    }
    let relays = match &cfg.iroh_relay {
        Some(url) => iroh::RelayMode::Custom(iroh::RelayMap::from(iroh::RelayConfig::new(url.clone(), None))),
        None => iroh::endpoint::default_relay_mode(),
    };
    let mut b = Endpoint::builder(presets::Minimal).relay_mode(relays);
    if let (true, Some(pkarr)) = (lookup, &cfg.iroh_pkarr) {
        b = b
            .address_lookup(PkarrPublisher::builder(pkarr.clone()))
            .address_lookup(PkarrResolver::builder(pkarr.clone()));
    }
    b
}

/// The key the board record is signed and stored under (shared by every link holder).
pub fn board_key(board: &BoardSecret) -> SecretKey {
    SecretKey::from_bytes(&signing_seed_for(board))
}

/// Our record entry: the first relay URL, then up to 3 IP addresses, trimmed
/// from the end until the encoding fits `MAX_ENTRY_ADDR_LEN`.
pub fn entry_of(addr: &EndpointAddr, now_ms: u64) -> Entry {
    let relay = addr.addrs.iter().filter(|a| a.is_relay()).take(1);
    let ips = addr.addrs.iter().filter(|a| a.is_ip()).take(3);
    let mut addrs: Vec<TransportAddr> = relay.chain(ips).cloned().collect();
    let mut bytes = postcard::to_allocvec(&addrs).unwrap_or_default();
    while bytes.len() > MAX_ENTRY_ADDR_LEN {
        addrs.pop();
        bytes = postcard::to_allocvec(&addrs).unwrap_or_default();
    }
    Entry { id: *addr.id.as_bytes(), addr: bytes, seen_ms: now_ms }
}

/// The dialable address an entry describes (`None` if malformed).
pub fn addr_of(e: &Entry) -> Option<EndpointAddr> {
    let id = EndpointId::from_bytes(&e.id).ok()?;
    let addrs: Vec<TransportAddr> = postcard::from_bytes(&e.addr).ok()?;
    Some(EndpointAddr::from_parts(id, addrs))
}

/// Open the record inside a signed packet (`None` if absent or not sealed with `board`).
pub fn open_packet(board: &BoardSecret, p: &SignedPacket) -> Option<Record> {
    open_txt_for(board, &p.txt_records(TXT_NAME))
}

/// `f`, or `None` if it takes longer than `ms`.
async fn timeout<F: Future>(ms: u32, f: F) -> Option<F::Output> {
    match futures_util::future::select(Box::pin(f), gloo_timers::future::TimeoutFuture::new(ms)).await {
        Either::Left((v, _)) => Some(v),
        Either::Right(_) => None,
    }
}

/// One pkarr relay, and the host its timing log lines name it by.
pub struct RelayBackend {
    client: PkarrRelayClient,
    host: String,
}

/// One backend per parseable relay URL (bad URLs are skipped with a warning).
pub fn relay_backends(urls: &[String]) -> Vec<RelayBackend> {
    let mut out = Vec::new();
    for u in urls {
        match url::Url::parse(u) {
            Ok(url) => {
                let host = url.host_str().unwrap_or(u).to_string();
                out.push(RelayBackend { client: PkarrRelayClient::new(url), host });
            }
            Err(e) => warn(&format!("[rendezvous] skipping pkarr relay {u}: {e}")),
        }
    }
    out
}

/// One relay call of a publish, for its timing log line.
#[derive(Clone, Debug, PartialEq)]
pub struct RelayCall {
    pub host: String,
    pub ms: u64,
    /// `found` (a resolve), `ok` (a put), `failed` (an error, or a relay's 404: it has no packet
    /// under the key), `timeout`.
    pub outcome: &'static str,
}

/// `host ms outcome` per call, comma-separated, after the slowest call's time: the calls run
/// at once, so that is how long they took together.
pub fn calls_summary(calls: &[RelayCall]) -> String {
    let total = calls.iter().map(|c| c.ms).max().unwrap_or(0);
    let each: Vec<String> = calls.iter().map(|c| format!("{} {} ms {}", c.host, c.ms, c.outcome)).collect();
    format!("{total} ms ({})", each.join(", "))
}

/// What a resolve found: the union of the fresh entries in every relay's record, and the
/// newest packet timestamp (µs) stored under the board key (the next publish beats it).
pub type Resolved = ResolvedRecord;

/// Resolve the record at every relay at once (a relay that has no packet under the key can
/// take seconds to say so), and what each relay call took.
async fn resolve_record(backends: &[RelayBackend], board: &BoardSecret) -> (ResolvedRecord, Vec<RelayCall>) {
    let key = board_key(board).public();
    let now = now_ms();
    let answers = futures_util::future::join_all(backends.iter().map(|b| async move {
        let got = timeout(BACKEND_TIMEOUT_MS as u32, b.client.resolve(key)).await;
        (b, got, now_ms().saturating_sub(now))
    }))
    .await;
    let mut packets = Vec::new();
    let mut calls = Vec::new();
    for (b, got, ms) in answers {
        let outcome = match &got {
            Some(Ok(_)) => "found",
            Some(Err(_)) => "failed",
            None => "timeout",
        };
        calls.push(RelayCall { host: b.host.clone(), ms, outcome });
        if let Some(Ok(p)) = got {
            packets.push((p.timestamp().as_micros(), p.txt_records(TXT_NAME)));
        }
    }
    let out = merge_resolved_txt(board, packets.iter().map(|(ts, txt)| (*ts, txt.as_slice())), now);
    (out, calls)
}

/// The union of the fresh entries in every relay's record (empty if none has one).
pub async fn resolve_once(backends: &[RelayBackend], board: &BoardSecret) -> Record {
    resolve_record(backends, board).await.0.record
}

/// Sign the sealed `txt` under the board key with sequence number
/// `publish_seq_us(now, newest_seen_us)` — never below a stored packet, even
/// one from a peer whose clock runs ahead of ours.
pub fn sign_record(board: &BoardSecret, txt: &[String], newest_seen_us: Option<u64>) -> Result<SignedPacket, String> {
    let key = board_key(board);
    let draft = SignedPacket::from_txt_strings(&key, TXT_NAME, txt, RECORD_TTL_S).map_err(|e| e.to_string())?;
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
    .map_err(|e| e.to_string())?;
    SignedPacket::from_bytes(p.as_bytes()).map_err(|e| e.to_string())
}

/// What one publish did: the relays that accepted it, the peers it listed, and its
/// relay calls with their times.
#[derive(Clone, Debug, Default)]
pub struct PublishReport {
    pub accepted: usize,
    pub listed: usize,
    /// How old the resolve it merged was, when it reused one instead of resolving first.
    pub reused_resolve_ms: Option<u64>,
    pub resolve: Vec<RelayCall>,
    pub put: Vec<RelayCall>,
    /// When (`now_ms`) the first relay accepted the packet: a resolver can find it from then.
    pub first_accepted_at: Option<u64>,
    /// The verifying resolve's time, `VERIFY_DELAY_MS` not counted.
    pub verify_ms: Option<u64>,
}

impl PublishReport {
    /// `resolve …; put …[; verify … ms]` for the timing log line.
    pub fn timing(&self) -> String {
        let resolve = match self.reused_resolve_ms {
            Some(age) => format!("reused one {age} ms old"),
            None => calls_summary(&self.resolve),
        };
        let mut out = format!("resolve {resolve}; put {}", calls_summary(&self.put));
        if let Some(ms) = self.verify_ms {
            out.push_str(&format!("; verify {ms} ms"));
        }
        out
    }
}

async fn put_txt(
    backends: &[RelayBackend],
    board: &BoardSecret,
    txt: &[String],
    newest_seen_us: Option<u64>,
    report: &mut PublishReport,
) -> Result<(), String> {
    let packet = sign_record(board, txt, newest_seen_us)?;
    let t = now_ms();
    let puts = futures_util::future::join_all(backends.iter().map(|b| {
        let packet = &packet;
        async move {
            let got = timeout(BACKEND_TIMEOUT_MS as u32, b.client.publish(packet)).await;
            (b, got, now_ms())
        }
    }))
    .await;
    let mut last_err = String::from("no backends");
    for (b, got, done_at) in puts {
        let outcome = match got {
            Some(Ok(())) => {
                report.accepted += 1;
                report.first_accepted_at = Some(report.first_accepted_at.map_or(done_at, |f| f.min(done_at)));
                "ok"
            }
            Some(Err(e)) => {
                last_err = e.to_string();
                "failed"
            }
            None => {
                last_err = "pkarr relay timed out".into();
                "timeout"
            }
        };
        report.put.push(RelayCall { host: b.host.clone(), ms: done_at.saturating_sub(t), outcome });
    }
    if report.accepted == 0 {
        return Err(format!("{last_err} ({})", report.timing()));
    }
    Ok(())
}

/// Resolve (or merge `fresh`, a resolve made at the given time that is still
/// [`resolve_reusable`]), put `me` first, seal, sign, and PUT to every relay at once.
/// `Err` (with the timing so far) if none accepted.
pub async fn publish_once(
    backends: &[RelayBackend],
    board: &BoardSecret,
    me: &EndpointAddr,
    fresh: Option<(u64, Resolved)>,
) -> Result<PublishReport, String> {
    let mut report = PublishReport::default();
    let resolved = match fresh.filter(|(at, _)| resolve_reusable(*at, now_ms())) {
        Some((at, resolved)) => {
            report.reused_resolve_ms = Some(now_ms().saturating_sub(at));
            resolved
        }
        None => {
            let (resolved, calls) = resolve_record(backends, board).await;
            report.resolve = calls;
            resolved
        }
    };
    let now = now_ms();
    let prepared = prepare_publish_txt(board, resolved, entry_of(me, now), now).map_err(|e| e.to_string())?;
    report.listed = prepared.listed;
    put_txt(backends, board, &prepared.txt, prepared.newest_seen_us, &mut report).await?;
    Ok(report)
}

fn now_ms() -> u64 {
    js_sys::Date::now() as u64
}

/// `page +12.3 s`: how long since the page's navigation began (`performance.now()`), so a
/// log line lines up with when the page was opened.
pub(crate) fn page_time() -> String {
    match crate::perf::page_ms() {
        Some(ms) => format!("page +{:.1} s", ms / 1000.0),
        None => "page time unknown".into(),
    }
}

/// The timing log line for a record task's first publish: when the endpoint had an address
/// and the publish began (ms after the task `started`), when the first relay accepted it, and
/// each relay call. A failed publish logs its timing with its warning instead.
fn first_publish_timing(record: &str, started: u64, addressed_at: u64, publish_at: u64, report: Option<&PublishReport>) -> String {
    let mut out = format!(
        "[rendezvous] {record} first publish ({}): address after {} ms, publish began after {} ms",
        page_time(),
        addressed_at.saturating_sub(started),
        publish_at.saturating_sub(started),
    );
    if let Some(r) = report {
        if let Some(at) = r.first_accepted_at {
            out.push_str(&format!(", first relay accepted after {} ms", at.saturating_sub(started)));
        }
        out.push_str(&format!("; {}", r.timing()));
    } else {
        out.push_str("; it failed (the warning has its timing)");
    }
    out
}

fn info(s: &str) {
    web_sys::console::info_1(&s.into());
}

fn warn(s: &str) {
    web_sys::console::warn_1(&s.into());
}

fn local_addr_of(addr: &EndpointAddr) -> Option<LocalAddr> {
    (!addr.addrs.is_empty()).then(|| LocalAddr {
        addr: entry_of(addr, 0).addr,
        has_relay: addr.addrs.iter().any(TransportAddr::is_relay),
    })
}

struct WebTelemetry {
    started: u64,
    addressed_at: Option<u64>,
    first_publish: bool,
    first_resolve: bool,
    last_resolve_calls: Vec<RelayCall>,
    publish_at: u64,
    publish_report: PublishReport,
}

impl WebTelemetry {
    fn new(started: u64) -> Self {
        Self {
            started,
            addressed_at: None,
            first_publish: true,
            first_resolve: true,
            last_resolve_calls: Vec::new(),
            publish_at: started,
            publish_report: PublishReport::default(),
        }
    }

    fn note_addr(&mut self, local: &Option<LocalAddr>, now: u64) {
        if local.is_some() && self.addressed_at.is_none() {
            self.addressed_at = Some(now);
        }
    }
}

async fn drive_effects(
    machine: &mut RendezvousMachine,
    initial: Vec<RendezvousEffect>,
    clients: &[RelayBackend],
    lookup: &MemoryLookup,
    sender: &GossipSender,
    telemetry: &mut WebTelemetry,
) {
    let record = machine.kind().label();
    let total = clients.len();
    let mut queue = VecDeque::from(initial);
    while let Some(effect) = queue.pop_front() {
        match effect {
            RendezvousEffect::LookupTxt { purpose: LookupPurpose::Resolve } => {
                let (resolved, calls) = resolve_record(clients, machine.board()).await;
                if std::mem::take(&mut telemetry.first_resolve) {
                    info(&format!("[rendezvous] {record} first resolve ({}): {}", page_time(), calls_summary(&calls)));
                }
                telemetry.last_resolve_calls = calls;
                queue.extend(machine.on_resolve_complete(
                    resolved,
                    |e| addr_of(e).map(|a| a.relay_urls().next().is_some()),
                    now_ms(),
                ));
            }
            RendezvousEffect::LookupTxt { purpose: LookupPurpose::PrePublish } => {
                telemetry.publish_at = now_ms();
                telemetry.publish_report = PublishReport::default();
                let (resolved, calls) = resolve_record(clients, machine.board()).await;
                telemetry.publish_report.resolve = calls;
                queue.extend(machine.on_pre_publish_lookup_complete(resolved, now_ms()));
            }
            RendezvousEffect::PublishTxt { txt, newest_seen_us, listed, reused_resolve_ms } => {
                if reused_resolve_ms.is_some() {
                    telemetry.publish_at = now_ms();
                    telemetry.publish_report = PublishReport { reused_resolve_ms, ..PublishReport::default() };
                }
                telemetry.publish_report.listed = listed;
                let put_res = put_txt(clients, machine.board(), &txt, newest_seen_us, &mut telemetry.publish_report).await;
                // Logged before the verify: a requester can find us from the first accept on.
                if std::mem::take(&mut telemetry.first_publish) {
                    info(&first_publish_timing(
                        record,
                        telemetry.started,
                        telemetry.addressed_at.unwrap_or(telemetry.publish_at),
                        telemetry.publish_at,
                        put_res.is_ok().then_some(&telemetry.publish_report),
                    ));
                }
                let outcome = match put_res {
                    Ok(()) => PublishPutOutcome::Accepted { accepted: telemetry.publish_report.accepted, retry_dht: false },
                    Err(err) => PublishPutOutcome::Failed(err),
                };
                queue.extend(machine.on_publish_put_complete(outcome, now_ms()));
            }
            RendezvousEffect::ScheduleTick { delay_ms } => {
                gloo_timers::future::TimeoutFuture::new(delay_ms as u32).await;
                queue.extend(machine.on_scheduled_tick(now_ms()));
            }
            RendezvousEffect::LookupTxt { purpose: LookupPurpose::VerifyPublish } => {
                let t = now_ms();
                let (resolved, _) = resolve_record(clients, machine.board()).await;
                telemetry.publish_report.verify_ms = Some(now_ms().saturating_sub(t));
                queue.extend(machine.on_verify_lookup_complete(resolved, now_ms()));
            }
            RendezvousEffect::SeedPeers(entries) => {
                let mut ids = Vec::new();
                for entry in &entries {
                    if let Some(addr) = addr_of(entry) {
                        ids.push(addr.id);
                        lookup.add_endpoint_info(addr);
                    }
                }
                if !ids.is_empty() {
                    info(&format!(
                        "[rendezvous] found {} peer(s) in the {record} ({}; resolve {})",
                        ids.len(),
                        page_time(),
                        calls_summary(&telemetry.last_resolve_calls)
                    ));
                    if let Err(e) = sender.join_peers(ids).await {
                        warn(&format!("[rendezvous] join_peers failed: {e}"));
                    }
                }
            }
            RendezvousEffect::SetRelayUpdates(_) => {}
            RendezvousEffect::PublishSettled(settled) => match settled {
                PublishSettled::Ok { accepted, listed, should_log, .. } => {
                    if should_log {
                        info(&format!(
                            "[rendezvous] published {record} ({listed} peer(s) listed) to {accepted}/{total} backend(s)"
                        ));
                    }
                }
                PublishSettled::Failed { reason, retry_in_ms, should_log } => {
                    if should_log {
                        let msg = match reason {
                            PublishFailure::RecordTooLarge => {
                                format!("record too large ({})", telemetry.publish_report.timing())
                            }
                            PublishFailure::Transport(e) => e,
                            PublishFailure::Clobbered => {
                                format!("clobbered by a concurrent publish ({})", telemetry.publish_report.timing())
                            }
                        };
                        warn(&format!("[rendezvous] publish failed: {msg} — retrying in {}s", retry_in_ms / 1000));
                    }
                }
            },
        }
    }
}

/// The running publish/resolve task for one joined board; dropping it stops the task.
pub struct Rendezvous {
    want: futures_channel::mpsc::UnboundedSender<()>,
    _stop: futures_channel::oneshot::Sender<()>,
}

impl Rendezvous {
    /// Start the board-record task, or `None` when `cfg.mode` doesn't use the
    /// record or no relay is usable. Resolves once immediately.
    pub fn spawn(
        endpoint: Endpoint,
        lookup: MemoryLookup,
        sender: GossipSender,
        board: BoardSecret,
        cfg: &WebDiscovery,
    ) -> Option<Rendezvous> {
        if !cfg.mode.uses_rendezvous() {
            return None;
        }
        let clients = relay_backends(&cfg.relay_urls());
        if clients.is_empty() {
            warn("[rendezvous] no usable backends (no pkarr relays; browsers have no direct DHT) — board record disabled");
            return None;
        }
        info(&format!("[discovery] mode={} — board record via {} pkarr relay(s)", cfg.mode.as_str(), clients.len()));
        Some(Self::start(endpoint, lookup, sender, board, clients, true, RecordKind::Board))
    }

    /// Start the channel-record task for invite channel `secret` (`crate::security::invite`), in any
    /// discovery mode: a requester has nothing else to find the board's owner devices by.
    /// An owner device `publish`es itself at once, then resolves; a requester only resolves.
    /// Resolves are paced by [`ResolveGate::channel`]: 2, 5, 10 s apart while the record is
    /// empty or undialable, then [`CHANNEL_RESOLVE_FAST_GAP_MS`] for the first
    /// [`CHANNEL_RESOLVE_FAST_WINDOW_MS`], [`CHANNEL_RESOLVE_GAP_MS`] up to
    /// [`CHANNEL_RESOLVE_LONG_WAIT_MS`], and [`CHANNEL_RESOLVE_LONG_GAP_MS`] thereafter when
    /// asked ([`Rendezvous::want_peers`]). `None` if no relay is usable.
    pub fn spawn_channel(
        endpoint: Endpoint,
        lookup: MemoryLookup,
        sender: GossipSender,
        secret: [u8; 32],
        cfg: &WebDiscovery,
        publish: bool,
    ) -> Option<Rendezvous> {
        let clients = relay_backends(&cfg.channel_relay_urls());
        if clients.is_empty() {
            warn("[rendezvous] no usable pkarr relays — invite channel record disabled");
            return None;
        }
        Some(Self::start(
            endpoint,
            lookup,
            sender,
            BoardSecret::Legacy(secret),
            clients,
            publish,
            RecordKind::InviteChannel,
        ))
    }

    fn start(
        endpoint: Endpoint,
        lookup: MemoryLookup,
        sender: GossipSender,
        board: BoardSecret,
        clients: Vec<RelayBackend>,
        publish: bool,
        kind: RecordKind,
    ) -> Rendezvous {
        let (want, mut want_rx) = futures_channel::mpsc::unbounded::<()>();
        let (stop_tx, stop_rx) = futures_channel::oneshot::channel::<()>();
        wasm_bindgen_futures::spawn_local(async move {
            let me = endpoint.id();
            let started = now_ms();
            let config = match kind {
                RecordKind::Board => RendezvousConfig::web_board(board, *me.as_bytes()),
                RecordKind::InviteChannel => RendezvousConfig::web_channel(board, *me.as_bytes(), publish),
            };
            let seed = (js_sys::Math::random() * 9_007_199_254_740_992.0) as u64;
            let mut machine = RendezvousMachine::new(config, started, seed);
            let mut telemetry = WebTelemetry::new(started);
            let mut ticks = gloo_timers::future::IntervalStream::new(TICK_MS as u32).fuse();
            let mut stop = stop_rx.fuse();
            let mut init = true;
            enum Wake {
                Start,
                Stop,
                Want,
                Tick,
            }
            loop {
                // Biased, want before tick: the first resolve never waits behind a publish
                // (except an owner's first channel publish, handled in RendezvousMachine::on_start).
                let wake = if std::mem::take(&mut init) {
                    Wake::Start
                } else {
                    futures_util::select_biased! {
                        _ = stop => Wake::Stop,
                        w = want_rx.next() => if w.is_some() { Wake::Want } else { Wake::Stop },
                        _ = ticks.next() => Wake::Tick,
                    }
                };
                match wake {
                    Wake::Stop => break,
                    Wake::Start => {
                        let now = now_ms();
                        let local = local_addr_of(&endpoint.addr());
                        telemetry.note_addr(&local, now);
                        let fx = machine.on_start(now, local);
                        drive_effects(&mut machine, fx, &clients, &lookup, &sender, &mut telemetry).await;
                    }
                    Wake::Want => {
                        while want_rx.try_recv().is_ok() {}
                        let fx = machine.on_want_peers(now_ms());
                        drive_effects(&mut machine, fx, &clients, &lookup, &sender, &mut telemetry).await;
                    }
                    Wake::Tick => {
                        let now = now_ms();
                        let local = local_addr_of(&endpoint.addr());
                        telemetry.note_addr(&local, now);
                        let fx = machine.on_tick(now, local);
                        drive_effects(&mut machine, fx, &clients, &lookup, &sender, &mut telemetry).await;
                    }
                }
            }
        });
        Rendezvous { want, _stop: stop_tx }
    }

    /// Ask for a resolve (paced by `ResolveGate`): the mesh lost every neighbour, or an
    /// invite requester has reached no owner device yet.
    pub fn want_peers(&self) {
        let _ = self.want.unbounded_send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use riftpipe_core::network::rendezvous::seal_txt_for;
    use wasm_bindgen_test::*;

    #[wasm_bindgen_test]
    fn rendezvous_packet_round_trips() {
        let board = BoardSecret::Legacy(riftpipe_core::security::crypto::generate_secret());
        let me = EndpointAddr::from_parts(SecretKey::generate().public(), []);
        let mut rec = Record::default();
        rec.upsert(entry_of(&me, 42), 42);
        let txt = seal_txt_for(&board, &rec).expect("seal");
        let p = SignedPacket::from_txt_strings(&board_key(&board), TXT_NAME, &txt, RECORD_TTL_S).expect("sign");
        let p = SignedPacket::from_bytes(p.as_bytes()).expect("verifies");
        assert_eq!(p.public_key(), board_key(&board).public());
        assert_eq!(open_packet(&board, &p), Some(rec.clone()));
        assert_eq!(addr_of(&rec.entries[0]).map(|a| a.id), Some(me.id));
    }

    /// A stored packet from a peer whose clock runs an hour fast: our next
    /// packet is still signed newer, and it verifies.
    #[wasm_bindgen_test]
    fn sign_record_outruns_a_fast_clock() {
        let board = BoardSecret::Legacy(riftpipe_core::security::crypto::generate_secret());
        let txt = seal_txt_for(&board, &Record::default()).expect("seal");
        let ahead_us = (now_ms() + 3_600_000) * 1_000;
        let p = sign_record(&board, &txt, Some(ahead_us)).expect("sign");
        assert_eq!(p.timestamp().as_micros(), ahead_us + 1);
        assert!(SignedPacket::from_bytes(p.as_bytes()).is_ok());
        assert_eq!(open_packet(&board, &p), Some(Record::default()));
    }

    /// A requester with no peers resolves the invite channel record in three phases after
    /// the quick 2, 5, 10 s retries on an empty record: `CHANNEL_RESOLVE_FAST_GAP_MS` up to
    /// `CHANNEL_RESOLVE_FAST_WINDOW_MS`, `CHANNEL_RESOLVE_GAP_MS` up to
    /// `CHANNEL_RESOLVE_LONG_WAIT_MS`, then `CHANNEL_RESOLVE_LONG_GAP_MS`; the board record
    /// still keeps its doubling backoff.
    #[wasm_bindgen_test]
    fn invite_channel_record_speeds_up_then_backs_off_in_three_phases() {
        use riftpipe_core::network::rendezvous::{
            CHANNEL_RESOLVE_FAST_GAP_MS, CHANNEL_RESOLVE_FAST_WINDOW_MS, CHANNEL_RESOLVE_GAP_MS,
            CHANNEL_RESOLVE_LONG_GAP_MS, CHANNEL_RESOLVE_LONG_WAIT_MS, RESOLVE_UNDIALABLE_GAPS_MS,
        };
        let mut channel = RecordKind::InviteChannel.gate();
        let mut t = 0;
        assert!(channel.allow(t));
        channel.on_found(t, 0);
        channel.on_record_dialable(false);
        for gap in RESOLVE_UNDIALABLE_GAPS_MS {
            assert!(!channel.allow(t + gap - 1), "not before {gap} ms");
            t += gap;
            assert!(channel.allow(t), "resolves after {gap} ms");
            channel.on_found(t, 0);
            channel.on_record_dialable(false);
        }
        while t < CHANNEL_RESOLVE_FAST_WINDOW_MS {
            assert!(!channel.allow(t + CHANNEL_RESOLVE_FAST_GAP_MS - 1), "not before fast gap");
            t += CHANNEL_RESOLVE_FAST_GAP_MS;
            assert!(channel.allow(t), "resolves at fast gap");
            channel.on_found(t, 0);
            channel.on_record_dialable(false);
        }
        while t < CHANNEL_RESOLVE_LONG_WAIT_MS {
            assert!(!channel.allow(t + CHANNEL_RESOLVE_GAP_MS - 1), "not before mid gap");
            t += CHANNEL_RESOLVE_GAP_MS;
            assert!(channel.allow(t), "resolves at mid gap");
            channel.on_found(t, 0);
            channel.on_record_dialable(false);
        }
        for _ in 0..5 {
            assert!(!channel.allow(t + CHANNEL_RESOLVE_LONG_GAP_MS - 1), "not before long gap");
            t += CHANNEL_RESOLVE_LONG_GAP_MS;
            assert!(channel.allow(t), "resolves at long gap");
            channel.on_found(t, 0);
            channel.on_record_dialable(false);
        }
        let mut board = RecordKind::Board.gate();
        assert!(board.allow(0));
        board.on_found(0, 0);
        assert!(!board.allow(CHANNEL_RESOLVE_GAP_MS), "the board record keeps its backoff");
    }

    fn call(host: &str, ms: u64, outcome: &'static str) -> RelayCall {
        RelayCall { host: host.into(), ms, outcome }
    }

    /// The first publish's timing line splits resolve from put, per relay, with times from the task's start;
    /// calls run at once, so each phase takes as long as its slowest call.
    #[wasm_bindgen_test]
    fn first_publish_timing_splits_resolve_from_put() {
        let report = PublishReport {
            accepted: 1,
            listed: 1,
            resolve: vec![call("pkarr.pubky.app", 1800, "failed"), call("relay.pkarr.org", 600, "timeout")],
            put: vec![call("pkarr.pubky.app", 7000, "ok"), call("relay.pkarr.org", 400, "failed")],
            first_accepted_at: Some(1_000 + 11_400),
            verify_ms: Some(900),
            ..PublishReport::default()
        };
        let line = first_publish_timing("invite channel record", 1_000, 1_000 + 2_000, 1_000 + 2_600, Some(&report));
        assert!(line.starts_with("[rendezvous] invite channel record first publish (page +"), "{line}");
        assert!(line.contains("address after 2000 ms, publish began after 2600 ms, first relay accepted after 11400 ms"), "{line}");
        assert!(
            line.ends_with(
                "resolve 1800 ms (pkarr.pubky.app 1800 ms failed, relay.pkarr.org 600 ms timeout); \
                 put 7000 ms (pkarr.pubky.app 7000 ms ok, relay.pkarr.org 400 ms failed); verify 900 ms"
            ),
            "{line}"
        );
        let failed = first_publish_timing("board record", 0, 0, 5, None);
        assert!(failed.ends_with("publish began after 5 ms; it failed (the warning has its timing)"), "{failed}");
    }

    /// A publish that merged the record task's last resolve says how old it was instead of listing resolve calls.
    #[wasm_bindgen_test]
    fn publish_timing_names_a_reused_resolve() {
        let report = PublishReport {
            accepted: 2,
            reused_resolve_ms: Some(3_200),
            put: vec![call("pkarr.pubky.app", 500, "ok"), call("relay.pkarr.org", 700, "ok")],
            ..PublishReport::default()
        };
        assert_eq!(
            report.timing(),
            "resolve reused one 3200 ms old; put 700 ms (pkarr.pubky.app 500 ms ok, relay.pkarr.org 700 ms ok)"
        );
    }

    #[wasm_bindgen_test]
    fn set_discovery_parses_modes() {
        set_discovery("dht", "none").expect("dht + no relays");
        let c = current();
        assert_eq!(c.mode, DiscoveryMode::Dht);
        assert_eq!(c.pkarr_relays, Some(vec![]));
        set_discovery("both", "http://127.0.0.1:8791/").expect("both + one relay");
        assert_eq!(current().pkarr_relays, Some(vec!["http://127.0.0.1:8791".to_string()]));
        assert!(set_discovery("bogus", "").is_err());
        assert!(set_discovery("dht", "ftp://x").is_err());
        set_discovery("", "").expect("reset");
        assert_eq!(current().mode, DiscoveryMode::N0);
        assert_eq!(current().pkarr_relays, None);
    }

    #[wasm_bindgen_test]
    fn set_iroh_net_parses_and_keeps_discovery() {
        set_discovery("dht", "none").expect("dht");
        set_iroh_net("http://127.0.0.1:3340", "http://127.0.0.1:8791/").expect("relay + pkarr");
        let c = current();
        assert_eq!(c.iroh_relay.as_ref().map(|u| u.to_string()).as_deref(), Some("http://127.0.0.1:3340/"));
        assert_eq!(c.iroh_pkarr.as_ref().map(|u| u.as_str()), Some("http://127.0.0.1:8791/"));
        assert_eq!(c.mode, DiscoveryMode::Dht, "setIrohNet leaves the discovery mode");
        set_discovery("", "").expect("reset discovery");
        assert!(current().iroh_relay.is_some(), "setDiscovery leaves the iroh relay");
        assert!(set_iroh_net("ftp://x", "").is_err());
        assert!(set_iroh_net("", "not a url").is_err());
        assert!(current().iroh_relay.is_some(), "a bad call changes nothing");
        set_iroh_net("", "").expect("reset");
        assert!(current().iroh_relay.is_none() && current().iroh_pkarr.is_none());
    }
}
