//! Board rendezvous record — find peers with no n0-hosted lookup (Decisions 1–4
//! in the plan; see `SECURITY.md` for the threat model).
//!
//!   * **One record per board, not per endpoint** ([`Record`], [`Entry`]). No
//!     record is ever published under an `EndpointId`; the record key is
//!     derived from the board secret ([`signing_seed`]), so only link holders
//!     can work out where to look, and a relay or DHT node that only sees the
//!     key cannot connect it to any particular device.
//!   * **Any link holder can sign**, because the signing key is shared
//!     ([`signing_seed`]). Publishing resolves, merges self in, prunes stale
//!     entries, keeps the newest few, and seals the result
//!     ([`Record::upsert`], [`seal_txt`]). [`PublishSchedule`] paces publishes
//!     (periodic, plus a minimum gap after an address change, but at once when
//!     our address first gets a relay URL) and backs off on failure.
//!   * **Resolving** is paced by [`ResolveGate`]: once at session start, then
//!     whenever the caller has lost its neighbours, backing off while nothing
//!     new turns up; sooner while the record lists no peer with a relay URL. An
//!     invite channel's gate ([`ResolveGate::channel`]) uses
//!     [`CHANNEL_RESOLVE_FAST_GAP_MS`] for the first [`CHANNEL_RESOLVE_FAST_WINDOW_MS`]
//!     of a wait, then [`CHANNEL_RESOLVE_GAP_MS`], then [`CHANNEL_RESOLVE_LONG_GAP_MS`]
//!     past [`CHANNEL_RESOLVE_LONG_WAIT_MS`].
//!   * **Modes** ([`DiscoveryMode`]) select whether a peer talks to n0 DNS,
//!     publishes/resolves the board record, or both — see `net::rendezvous`
//!     (native) and `web::rendezvous` (browser) for the I/O that drives this
//!     module's pure policy and crypto.
//!
//! The record is sealed with [`crate::security::crypto::MeshCipher::from_rendezvous`]
//! (a domain-separated AEAD key derived from the board secret, independent of
//! the mesh-frame key and the gossip topic) and encoded into DNS-TXT-safe
//! chunks ([`seal_txt`] / [`open_txt`]) so it can ride a pkarr record's `_rp`
//! TXT strings or an equivalent BitTorrent-DHT mutable item.

use crate::security::crypto::BoardSecret;
use serde::{Deserialize, Serialize};

/// DNS TXT record name the sealed chunks live under.
pub const TXT_NAME: &str = "_rp";
/// Wire version tag for [`Record`]'s postcard encoding (not `PROTOCOL_VERSION` —
/// the record is out-of-band and has its own version).
pub const RECORD_VERSION: u8 = 1;
/// TTL advertised on the signed packet.
pub const RECORD_TTL_S: u32 = 30;

/// Entries kept per record (newest first; the publisher is always `entries[0]`).
pub const MAX_ENTRIES: usize = 6;
/// Entries older than this are dropped on the next `upsert`.
pub const ENTRY_MAX_AGE_MS: u64 = 1_800_000;
/// Every sealed record is exactly this long: the plaintext is zero-padded to
/// [`PADDED_LEN`] (oldest entries dropped until it fits), so the ciphertext's
/// size never reveals how many members a board has or their address mix.
pub const MAX_SEALED_LEN: usize = 600;
/// AEAD framing around the plaintext: 24-byte XChaCha20 nonce + 16-byte tag.
const SEAL_OVERHEAD: usize = 40;
/// Fixed plaintext size before sealing (see [`MAX_SEALED_LEN`]).
pub const PADDED_LEN: usize = MAX_SEALED_LEN - SEAL_OVERHEAD;
/// Cap on an entry's opaque `addr` bytes; the transport layer drops addresses
/// (IPs first, then the relay) until its encoding fits, so one entry can never
/// outgrow the record on its own.
pub const MAX_ENTRY_ADDR_LEN: usize = 200;
/// An entry stamped further in the future than this (a skewed clock, or a
/// hostile link holder) is dropped rather than sorting first for hours.
pub const ENTRY_MAX_FUTURE_MS: u64 = 60_000;
/// Payload bytes per TXT chunk (the index digit takes one more).
pub const TXT_CHUNK: usize = 250;

/// How often to re-publish when nothing has changed.
pub const PUBLISH_EVERY_MS: u64 = 300_000;
/// Minimum gap between publishes even when our address just changed.
pub const PUBLISH_MIN_GAP_MS: u64 = 30_000;
/// First retry delay after a failed publish (doubles up to `PUBLISH_EVERY_MS`).
pub const PUBLISH_RETRY_MIN_MS: u64 = 5_000;
/// How long after publishing to resolve again and check we weren't clobbered.
pub const VERIFY_DELAY_MS: u64 = 3_000;
/// Rendezvous driver tick interval.
pub const TICK_MS: u64 = 1_000;

/// Minimum gap between resolves.
pub const RESOLVE_MIN_GAP_MS: u64 = 30_000;
/// Resolve gap backs off to this while nothing new turns up.
pub const RESOLVE_MAX_GAP_MS: u64 = 300_000;
/// The gaps before the next resolves while the record lists no peer with a relay URL
/// ([`ResolveGate::on_record_dialable`]); after them, [`RESOLVE_MIN_GAP_MS`] as usual.
pub const RESOLVE_UNDIALABLE_GAPS_MS: [u64; 3] = [2_000, 5_000, 10_000];
/// The longest gap between an invite requester's channel-record resolves while it has no
/// peers ([`ResolveGate::channel`]): its owner may open the board, or publish, at any time.
pub const CHANNEL_RESOLVE_GAP_MS: u64 = 10_000;
/// How often an invite requester resolves the channel record once the initial
/// `RESOLVE_UNDIALABLE_GAPS_MS` quick retries are used up, for the first
/// `CHANNEL_RESOLVE_FAST_WINDOW_MS` of its wait: most requests reach a reopening owner
/// within about a minute, so staying close to real time there is what gets a request
/// under 10 s at the median (tk_1b3ba92e).
pub const CHANNEL_RESOLVE_FAST_GAP_MS: u64 = 3_000;
/// How long a requester's wait keeps the fast `CHANNEL_RESOLVE_FAST_GAP_MS` cadence before
/// backing off to `CHANNEL_RESOLVE_GAP_MS`.
pub const CHANNEL_RESOLVE_FAST_WINDOW_MS: u64 = 60_000;
/// Once a requester's wait passes this, the gap backs off further, to
/// `CHANNEL_RESOLVE_LONG_GAP_MS`: an owner that hasn't reopened its board in 5 minutes
/// isn't about to, so there is no reason to keep polling near `CHANNEL_RESOLVE_GAP_MS`.
pub const CHANNEL_RESOLVE_LONG_WAIT_MS: u64 = 300_000;
/// The channel resolve gap once a requester's wait passes `CHANNEL_RESOLVE_LONG_WAIT_MS`.
pub const CHANNEL_RESOLVE_LONG_GAP_MS: u64 = 30_000;
/// The most resolves `ResolveGate::channel`'s schedule allows a requester in any 60 s
/// window: the fast phase's `CHANNEL_RESOLVE_FAST_GAP_MS` floor, so this is a fixed
/// function of it, not independent state.
pub const CHANNEL_RESOLVE_MAX_PER_MIN: u64 = 60_000 / CHANNEL_RESOLVE_FAST_GAP_MS;
/// Per-backend timeout for a resolve or publish.
pub const BACKEND_TIMEOUT_MS: u64 = 10_000;
/// How old a resolve may be for the next publish to merge it instead of resolving first
/// ([`resolve_reusable`]). A browser record task resolves at start while its endpoint still
/// waits for a relay address, and a resolve of a key the relays don't have takes seconds.
pub const PUBLISH_REUSES_RESOLVE_MS: u64 = 10_000;

/// Default pkarr relays (DHT-backed, not n0-run) used when no `--pkarr-relay` /
/// `pkarr=` is given.
pub const DEFAULT_PKARR_RELAYS: &[&str] = &["https://pkarr.pubky.app", "https://relay.pkarr.org"];

/// AEAD associated data bound into the sealed record (not encrypted, not transmitted).
const AAD: &[u8] = b"riftpipe rendezvous record v1";

/// The record's signing seed for `board`. Only link holders (who know the board secret)
/// can derive this, so the record key never reveals — and is never derived from — any device's identity.
pub fn signing_seed_for(board: &BoardSecret) -> [u8; 32] {
    board.rendezvous_signing_seed()
}

/// Legacy v1 signing seed wrapper; invite channels still use a raw 32-byte secret.
pub fn signing_seed(secret: &[u8; 32]) -> [u8; 32] {
    signing_seed_for(&BoardSecret::Legacy(*secret))
}

/// First 8 bytes of `blake3::hash(bytes)`, read little-endian — a cheap content
/// fingerprint used to detect "did my address change" without storing the address.
pub fn fingerprint(bytes: &[u8]) -> u64 {
    let hash = blake3::hash(bytes);
    u64::from_le_bytes(hash.as_bytes()[..8].try_into().expect("8 bytes"))
}

/// One peer's entry in the board record: its id, an opaque postcard-encoded
/// `Vec<TransportAddr>` (opaque here — the transport layer owns that type),
/// and when it was last seen (publisher-local clock, milliseconds).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: [u8; 32],
    pub addr: Vec<u8>,
    pub seen_ms: u64,
}

/// The board record: up to [`MAX_ENTRIES`] peers, newest/publisher first.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub entries: Vec<Entry>,
}

impl Record {
    /// Merge `other` in: per id, keep whichever entry has the larger `seen_ms`;
    /// ids not already present are appended.
    pub fn union(&mut self, other: Record) {
        for e in other.entries {
            match self.entries.iter_mut().find(|x| x.id == e.id) {
                Some(existing) if e.seen_ms > existing.seen_ms => *existing = e,
                Some(_) => {}
                None => self.entries.push(e),
            }
        }
    }

    /// Keep only entries seen within the last [`ENTRY_MAX_AGE_MS`] and at most
    /// [`ENTRY_MAX_FUTURE_MS`] ahead of `now_ms`; a slightly-future `seen_ms` is
    /// clamped to `now_ms`. Applied to every resolved record (a replayed old
    /// packet then dials no long-gone ids) and before every publish.
    pub fn retain_fresh(&mut self, now_ms: u64) {
        self.entries.retain(|e| {
            e.seen_ms <= now_ms.saturating_add(ENTRY_MAX_FUTURE_MS)
                && now_ms.saturating_sub(e.seen_ms) <= ENTRY_MAX_AGE_MS
        });
        for e in &mut self.entries {
            e.seen_ms = e.seen_ms.min(now_ms);
        }
    }

    /// Insert `me` as the publisher: drop any existing entry for `me.id` and
    /// anything not fresh ([`Record::retain_fresh`]), sort the rest by recency,
    /// put `me` at index 0, and cap at [`MAX_ENTRIES`].
    ///
    /// Invariant: after this call, `entries[0]` is the publisher.
    pub fn upsert(&mut self, me: Entry, now_ms: u64) {
        self.retain_fresh(now_ms);
        self.entries.retain(|e| e.id != me.id);
        self.entries.sort_by(|a, b| b.seen_ms.cmp(&a.seen_ms).then(a.id.cmp(&b.id)));
        self.entries.insert(0, me);
        self.entries.truncate(MAX_ENTRIES);
    }

    /// Every entry's id except `me`.
    pub fn ids_except(&self, me: [u8; 32]) -> Vec<[u8; 32]> {
        self.entries.iter().filter(|e| e.id != me).map(|e| e.id).collect()
    }
}

/// [`seal_txt`] failed: even the publisher's entry alone exceeds [`PADDED_LEN`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordTooLarge;

impl std::fmt::Display for RecordTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("board record entry too large to seal")
    }
}

/// Seal `record` under `board`'s rendezvous AEAD key and split it into DNS-TXT-safe
/// chunks. The plaintext (`postcard((RECORD_VERSION, record))`) is zero-padded
/// to [`PADDED_LEN`], dropping the oldest entries (from the end — `entries[0]`,
/// the publisher, is kept) until it fits, so the sealed record is always
/// exactly [`MAX_SEALED_LEN`] bytes: 4 chunks of at most [`TXT_CHUNK`] chars.
pub fn seal_txt_for(board: &BoardSecret, record: &Record) -> Result<Vec<String>, RecordTooLarge> {
    let mut rec = record.clone();
    let mut plain = loop {
        let plain = postcard::to_allocvec(&(RECORD_VERSION, &rec)).map_err(|_| RecordTooLarge)?;
        if plain.len() <= PADDED_LEN {
            break plain;
        }
        if rec.entries.len() <= 1 {
            return Err(RecordTooLarge);
        }
        rec.entries.pop();
    };
    plain.resize(PADDED_LEN, 0);
    let sealed = board.rendezvous_cipher().seal_aad(&plain, AAD);
    let encoded = data_encoding::BASE64URL_NOPAD.encode(&sealed);
    let pieces: Vec<String> = encoded
        .as_bytes()
        .chunks(TXT_CHUNK - 1)
        .enumerate()
        .map(|(i, chunk)| {
            let mut s = String::with_capacity(1 + chunk.len());
            s.push(char::from(b'0' + i as u8));
            s.push_str(std::str::from_utf8(chunk).expect("base64url is ascii"));
            s
        })
        .collect();
    Ok(pieces)
}

/// Legacy v1 wrapper around [`seal_txt_for`]; invite channels still use a raw 32-byte secret.
pub fn seal_txt(secret: &[u8; 32], record: &Record) -> Result<Vec<String>, RecordTooLarge> {
    seal_txt_for(&BoardSecret::Legacy(*secret), record)
}

/// Inverse of [`seal_txt_for`]: chunks may arrive in any order (`Vec<String>` from
/// DNS TXT records has no guaranteed order), so this sorts by the leading
/// index digit and requires exactly `0..n` with no gap or duplicate before
/// reassembling, decoding, opening, and version-checking.
pub fn open_txt_for(board: &BoardSecret, txt: &[String]) -> Option<Record> {
    let mut parts: Vec<(u8, &str)> = Vec::with_capacity(txt.len());
    for t in txt {
        let d = t.as_bytes().first().copied()?;
        if !d.is_ascii_digit() {
            return None;
        }
        parts.push((d - b'0', &t[1..]));
    }
    parts.sort_by_key(|(d, _)| *d);
    for (i, (d, _)) in parts.iter().enumerate() {
        if *d as usize != i {
            return None;
        }
    }
    let encoded: String = parts.iter().map(|(_, s)| *s).collect();
    let sealed = data_encoding::BASE64URL_NOPAD.decode(encoded.as_bytes()).ok()?;
    let plain = board.rendezvous_cipher().open_aad(&sealed, AAD)?;
    let ((version, record), padding): ((u8, Record), &[u8]) = postcard::take_from_bytes(&plain).ok()?;
    (version == RECORD_VERSION && padding.iter().all(|&b| b == 0)).then_some(record)
}

/// Legacy v1 wrapper around [`open_txt_for`]; invite channels still use a raw 32-byte secret.
pub fn open_txt(secret: &[u8; 32], txt: &[String]) -> Option<Record> {
    open_txt_for(&BoardSecret::Legacy(*secret), txt)
}

/// The BEP-44 / pkarr signed message for a mutable item with sequence `seq`
/// and value `v` (no salt): `3:seqi<seq>e1:v<len>:<v>`.
pub fn bep44_signable(seq: u64, v: &[u8]) -> Vec<u8> {
    let mut out = format!("3:seqi{seq}e1:v{}:", v.len()).into_bytes();
    out.extend_from_slice(v);
    out
}

/// The sequence number (pkarr timestamp, µs) to sign a publish with: our clock,
/// or one past the newest packet we just resolved if that is ahead of us — so a
/// link holder whose clock runs fast can't lock everyone else out of the record
/// (relays and DHT nodes refuse a lower sequence number). Capped at `i64::MAX`
/// (BEP-44 sequence numbers are signed).
pub fn publish_seq_us(now_us: u64, newest_seen_us: Option<u64>) -> u64 {
    let seq = newest_seen_us.map_or(now_us, |n| now_us.max(n.saturating_add(1)));
    seq.min(i64::MAX as u64)
}

/// Which discovery surfaces a peer uses. `N0` is today's behaviour (default,
/// unchanged); `Dht` publishes/resolves only the board record (nothing goes to
/// n0 DNS); `Both` does both, for moving over gradually.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DiscoveryMode {
    #[default]
    N0,
    Dht,
    Both,
}

impl DiscoveryMode {
    /// Trimmed, ASCII-lowercased `"n0" | "dht" | "both"`; `""` means `N0`.
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "n0" => Some(DiscoveryMode::N0),
            "dht" => Some(DiscoveryMode::Dht),
            "both" => Some(DiscoveryMode::Both),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            DiscoveryMode::N0 => "n0",
            DiscoveryMode::Dht => "dht",
            DiscoveryMode::Both => "both",
        }
    }

    /// `true` for `N0` and `Both` — modes that talk to n0 DNS.
    pub fn uses_n0(&self) -> bool {
        matches!(self, DiscoveryMode::N0 | DiscoveryMode::Both)
    }

    /// `true` for `Dht` and `Both` — modes that publish/resolve the board record.
    pub fn uses_rendezvous(&self) -> bool {
        matches!(self, DiscoveryMode::Dht | DiscoveryMode::Both)
    }
}

/// Parse a comma-separated `--pkarr-relay` list. `""` means "use the
/// defaults" (`Ok(None)`); `"none"` means "no relays" (`Ok(Some(vec![]))`);
/// otherwise each piece must start with `http://` or `https://` (trailing `/`
/// stripped), or this returns `Err(piece)`.
pub fn parse_relays(s: &str) -> Result<Option<Vec<String>>, String> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    if s.eq_ignore_ascii_case("none") {
        return Ok(Some(Vec::new()));
    }
    let mut out = Vec::new();
    for piece in s.split(',') {
        let piece = piece.trim();
        if piece.is_empty() {
            continue;
        }
        if !(piece.starts_with("http://") || piece.starts_with("https://")) {
            return Err(piece.to_string());
        }
        out.push(piece.trim_end_matches('/').to_string());
    }
    Ok(Some(out))
}

/// `r.clone()` unless `None`, in which case [`DEFAULT_PKARR_RELAYS`].
pub fn relays_or_default(r: &Option<Vec<String>>) -> Vec<String> {
    match r {
        Some(v) => v.clone(),
        None => DEFAULT_PKARR_RELAYS.iter().map(|s| s.to_string()).collect(),
    }
}

/// Paces publishing the board record: periodic, plus a minimum gap after an
/// address change (none when our address first gets a relay URL), with
/// exponential backoff on failure.
#[derive(Debug, Clone)]
pub struct PublishSchedule {
    next_at: u64,
    last_ok_at: Option<u64>,
    last_fp: Option<u64>,
    retry: u64,
    jitter_retries: bool,
    rng: u64,
    relay_seen: bool,
}

impl PublishSchedule {
    pub fn new(now: u64, seed: u64) -> Self {
        PublishSchedule {
            next_at: now,
            last_ok_at: None,
            last_fp: None,
            retry: PUBLISH_RETRY_MIN_MS,
            jitter_retries: false,
            rng: seed | 1,
            relay_seen: false,
        }
    }

    /// Opt in to seeded retry jitter (±10%, still capped at `PUBLISH_EVERY_MS`).
    pub fn with_retry_jitter(mut self) -> Self {
        self.jitter_retries = true;
        self
    }

    /// Call before [`PublishSchedule::due`] with whether our address has a relay URL.
    /// The first time it does after a successful publish, that publish listed only
    /// direct addresses (often LAN-only, which a joiner on another network can't dial),
    /// so the next publish is due at once instead of after `PUBLISH_MIN_GAP_MS`.
    pub fn on_relay(&mut self, now: u64, has_relay: bool) {
        if has_relay && !self.relay_seen {
            self.relay_seen = true;
            if self.last_ok_at.is_some() {
                self.next_at = self.next_at.min(now);
            }
        }
    }

    /// `fp` is our current address fingerprint, or `None` if we have no
    /// address yet (never due with no address). `true` once `next_at` has
    /// passed, or earlier if the fingerprint changed and at least
    /// `PUBLISH_MIN_GAP_MS` has passed since the last successful publish.
    pub fn due(&self, now: u64, fp: Option<u64>) -> bool {
        let Some(fp) = fp else { return false };
        if now >= self.next_at {
            return true;
        }
        self.last_fp.is_some_and(|l| l != fp)
            && self.last_ok_at.is_none_or(|t| now >= t + PUBLISH_MIN_GAP_MS)
    }

    /// Record the outcome of a publish attempt. Always remembers `fp`; on
    /// success schedules the next periodic publish (jittered 80%-120%) and
    /// resets the retry backoff; on failure schedules a retry with doubling
    /// backoff capped at `PUBLISH_EVERY_MS`.
    pub fn on_result(&mut self, now: u64, fp: Option<u64>, ok: bool) {
        self.last_fp = fp;
        if ok {
            self.last_ok_at = Some(now);
            self.retry = PUBLISH_RETRY_MIN_MS;
            self.next_at = now + jitter(PUBLISH_EVERY_MS, &mut self.rng);
        } else {
            let delay = if self.jitter_retries {
                let spread = self.retry / 10;
                let min = self.retry - spread;
                let max = (self.retry + spread).min(PUBLISH_EVERY_MS);
                min + xorshift64(&mut self.rng) % (max - min + 1)
            } else {
                self.retry
            };
            self.next_at = now + delay;
            self.retry = (self.retry * 2).min(PUBLISH_EVERY_MS);
        }
    }

    /// A verified publish with an under-replicated backend still put our address
    /// in the record. Remember it for address changes, but retry with backoff.
    pub fn on_partial_success(&mut self, now: u64, fp: Option<u64>) {
        self.last_ok_at = Some(now);
        self.on_result(now, fp, false);
    }

    /// For logging: how long until the next scheduled attempt.
    pub fn retry_in_ms(&self, now: u64) -> u64 {
        self.next_at.saturating_sub(now)
    }
}

/// A tiny xorshift64 PRNG (deterministic, no OS entropy needed): one step of
/// the generator, updating `state` and returning the new value.
fn xorshift64(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

/// `base` scaled by a pseudo-random factor in `80%..=120%`, advancing `rng`.
fn jitter(base: u64, rng: &mut u64) -> u64 {
    let pct = 80 + (xorshift64(rng) % 41);
    base * pct / 100
}

/// Paces resolving the board record: once at session start, then backing off
/// while nothing new turns up, resetting to the minimum as soon as something
/// does; sooner while the record lists no peer with a relay URL
/// ([`ResolveGate::on_record_dialable`]).
#[derive(Debug, Clone)]
pub struct ResolveGate {
    last_at: Option<u64>,
    gap: u64,
    /// How many of `RESOLVE_UNDIALABLE_GAPS_MS` the current undialable run has used.
    quick: usize,
    /// The current gap is a quick one: [`ResolveGate::retry_due`] reports when it ends.
    retry: bool,
    /// The gap never grows past this.
    max_gap: u64,
    /// `now` at the gate's first allowed resolve; the invite channel schedule's phases
    /// count a requester's wait from here.
    started: Option<u64>,
    /// `true` for [`ResolveGate::channel`]: selects the elapsed-wait schedule in
    /// [`ResolveGate::on_found`], instead of the doubling backoff [`ResolveGate::new`] uses.
    channel: bool,
}

impl Default for ResolveGate {
    fn default() -> Self {
        Self::new()
    }
}

impl ResolveGate {
    pub fn new() -> Self {
        ResolveGate {
            last_at: None,
            gap: RESOLVE_MIN_GAP_MS,
            quick: 0,
            retry: false,
            max_gap: RESOLVE_MAX_GAP_MS,
            started: None,
            channel: false,
        }
    }

    /// The gate for an invite channel record: the same quick retries while the record is
    /// undialable, then [`CHANNEL_RESOLVE_FAST_GAP_MS`] for the first
    /// [`CHANNEL_RESOLVE_FAST_WINDOW_MS`] of the wait, then [`CHANNEL_RESOLVE_GAP_MS`],
    /// then [`CHANNEL_RESOLVE_LONG_GAP_MS`] past [`CHANNEL_RESOLVE_LONG_WAIT_MS`]. A
    /// requester asks for a resolve only while it has no peers, so it doesn't poll once it
    /// reaches an owner.
    pub fn channel() -> Self {
        ResolveGate { gap: CHANNEL_RESOLVE_FAST_GAP_MS, max_gap: CHANNEL_RESOLVE_LONG_GAP_MS, channel: true, ..Self::new() }
    }

    /// `false` if the last resolve was within the current gap; otherwise
    /// records `now` as the last resolve time and returns `true`.
    pub fn allow(&mut self, now: u64) -> bool {
        if let Some(last) = self.last_at {
            if now < last + self.gap {
                return false;
            }
        }
        self.started.get_or_insert(now);
        self.last_at = Some(now);
        true
    }

    /// The invite channel's resolve gap for a wait that has run `elapsed` ms with no dialable
    /// owner yet: `CHANNEL_RESOLVE_FAST_GAP_MS` for the first `CHANNEL_RESOLVE_FAST_WINDOW_MS`,
    /// then `CHANNEL_RESOLVE_GAP_MS`, then `CHANNEL_RESOLVE_LONG_GAP_MS` past
    /// `CHANNEL_RESOLVE_LONG_WAIT_MS`.
    fn channel_gap(elapsed: u64) -> u64 {
        if elapsed < CHANNEL_RESOLVE_FAST_WINDOW_MS {
            CHANNEL_RESOLVE_FAST_GAP_MS
        } else if elapsed < CHANNEL_RESOLVE_LONG_WAIT_MS {
            CHANNEL_RESOLVE_GAP_MS
        } else {
            CHANNEL_RESOLVE_LONG_GAP_MS
        }
    }

    /// Call after a resolve at `now` with how many *new* peers it found: for a board gate,
    /// resets the gap to the minimum if any, otherwise doubles it (at least the minimum) up
    /// to `max_gap`; for [`ResolveGate::channel`], resets to [`CHANNEL_RESOLVE_FAST_GAP_MS`]
    /// if any, otherwise selects the phase from `now` since the gate's first allowed resolve.
    pub fn on_found(&mut self, now: u64, new_peers: usize) {
        if self.channel {
            let elapsed = now.saturating_sub(self.started.unwrap_or(now));
            self.gap = if new_peers > 0 { CHANNEL_RESOLVE_FAST_GAP_MS } else { Self::channel_gap(elapsed) };
            return;
        }
        let min = RESOLVE_MIN_GAP_MS.min(self.max_gap);
        self.gap = if new_peers > 0 { min } else { (self.gap * 2).clamp(min, self.max_gap) };
    }

    /// Call after [`ResolveGate::on_found`] with whether the record listed another peer
    /// with a relay URL, so dialable from any network. If it didn't (it's empty, or its
    /// host published before it had a relay and lists only LAN addresses), the next
    /// resolves come `RESOLVE_UNDIALABLE_GAPS_MS` apart (2, 5, 10 s, then the usual gap),
    /// and [`ResolveGate::retry_due`] says when each is due. A dialable record ends the
    /// run, so a later undialable one starts it over.
    pub fn on_record_dialable(&mut self, dialable: bool) {
        self.retry = false;
        if dialable {
            self.quick = 0;
        } else if let Some(&gap) = RESOLVE_UNDIALABLE_GAPS_MS.get(self.quick) {
            self.quick += 1;
            self.gap = gap;
            self.retry = true;
        }
    }

    /// Whether a quick resolve is scheduled, including before it becomes due.
    pub fn has_quick_retry(&self) -> bool {
        self.retry
    }

    /// `true` once a quick gap ([`ResolveGate::on_record_dialable`]) has passed: the
    /// driver resolves then without waiting for the caller to ask.
    pub fn retry_due(&self, now: u64) -> bool {
        self.retry && self.last_at.is_some_and(|last| now >= last + self.gap)
    }
}

/// Whether a resolve made at `resolved_at` is fresh enough for a publish at `now` to merge
/// instead of resolving first ([`PUBLISH_REUSES_RESOLVE_MS`]). A clock that stepped back counts
/// as fresh.
pub fn resolve_reusable(resolved_at: u64, now: u64) -> bool {
    now.saturating_sub(resolved_at) <= PUBLISH_REUSES_RESOLVE_MS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::crypto::MeshCipher;

    #[test]
    fn signing_seed_is_deterministic_and_secret_dependent() {
        let s1 = [1u8; 32];
        let s2 = [2u8; 32];
        assert_eq!(signing_seed(&s1), signing_seed(&s1), "deterministic");
        assert_ne!(signing_seed(&s1), signing_seed(&s2), "secret-dependent");
        assert_ne!(signing_seed(&s1), crate::security::crypto::topic_from_secret(&s1), "differs from the topic");
    }

    fn entry(id: u8, seen_ms: u64) -> Entry {
        Entry { id: [id; 32], addr: vec![1, 2, 3], seen_ms }
    }

    /// A publish merges a resolve up to `PUBLISH_REUSES_RESOLVE_MS` old instead of resolving first.
    #[test]
    fn resolve_reusable_up_to_ten_seconds() {
        assert!(resolve_reusable(1_000, 1_000));
        assert!(resolve_reusable(1_000, 1_000 + PUBLISH_REUSES_RESOLVE_MS));
        assert!(!resolve_reusable(1_000, 1_000 + PUBLISH_REUSES_RESOLVE_MS + 1));
        assert!(resolve_reusable(5_000, 1_000), "a clock that stepped back");
    }

    #[test]
    fn seal_then_open_round_trips() {
        let secret = [9u8; 32];
        let record = Record { entries: vec![entry(1, 100), entry(2, 50)] };
        let chunks = seal_txt(&secret, &record).unwrap();
        let opened = open_txt(&secret, &chunks).expect("opens");
        assert_eq!(opened, record);
    }

    #[test]
    fn wrong_secret_cannot_open() {
        let record = Record { entries: vec![entry(1, 100)] };
        let chunks = seal_txt(&[9u8; 32], &record).unwrap();
        assert!(open_txt(&[8u8; 32], &chunks).is_none());
    }

    #[test]
    fn open_accepts_shuffled_chunks() {
        let secret = [3u8; 32];
        let record = Record { entries: vec![entry(1, 100), entry(2, 50), entry(3, 999_999)] };
        let mut chunks = seal_txt(&secret, &record).unwrap();
        chunks.reverse();
        assert_eq!(open_txt(&secret, &chunks), Some(record));
    }

    #[test]
    fn open_rejects_a_missing_chunk() {
        let secret = [4u8; 32];
        let record = Record { entries: vec![entry(1, 100), entry(2, 50), entry(3, 999_999)] };
        let mut chunks = seal_txt(&secret, &record).unwrap();
        assert!(chunks.len() >= 2, "padding always yields several chunks");
        chunks.remove(0);
        assert!(open_txt(&secret, &chunks).is_none());
    }

    #[test]
    fn upsert_puts_me_first_prunes_stale_and_caps() {
        let now = 10_000_000u64;
        let mut entries = Vec::new();
        for i in 0..8u8 {
            let seen = if i < 2 { now - ENTRY_MAX_AGE_MS - 1 - i as u64 } else { now - 1_000 * i as u64 };
            entries.push(entry(i, seen));
        }
        let mut record = Record { entries };
        let me = entry(99, now);
        record.upsert(me.clone(), now);
        assert_eq!(record.entries.len(), MAX_ENTRIES);
        assert_eq!(record.entries[0], me, "me is first");
        assert!(!record.entries.iter().any(|e| e.id == [0u8; 32] || e.id == [1u8; 32]), "stale entries pruned");
    }

    #[test]
    fn union_keeps_the_newest_entry_per_id() {
        let mut a = Record { entries: vec![entry(1, 100)] };
        let b = Record {
            entries: vec![Entry { id: [1; 32], addr: vec![9], seen_ms: 200 }, entry(2, 50)],
        };
        a.union(b);
        assert_eq!(a.entries.len(), 2);
        let e1 = a.entries.iter().find(|e| e.id == [1u8; 32]).unwrap();
        assert_eq!(e1.seen_ms, 200);
        assert_eq!(e1.addr, vec![9]);
        assert!(a.entries.iter().any(|e| e.id == [2u8; 32]));
    }

    #[test]
    fn seal_drops_oldest_entries_to_fit() {
        let secret = [5u8; 32];
        let entries: Vec<Entry> =
            (0..6u8).map(|i| Entry { id: [i; 32], addr: vec![0u8; 120], seen_ms: 1_000 - i as u64 }).collect();
        let record = Record { entries };
        let chunks = seal_txt(&secret, &record).unwrap();
        assert!(chunks.len() <= 4, "expected <= 4 chunks, got {}", chunks.len());
        for c in &chunks {
            assert!(c.len() <= 250, "chunk too long: {}", c.len());
        }
        let opened = open_txt(&secret, &chunks).expect("opens");
        assert_eq!(opened.entries[0].id, [0u8; 32], "the newest (publisher) entry survives");
    }

    #[test]
    fn sealed_size_is_fixed_regardless_of_member_count() {
        let secret = [6u8; 32];
        let sizes: Vec<usize> = (1..=6u8)
            .map(|n| {
                let entries = (0..n).map(|i| entry(i, 1_000 - i as u64)).collect();
                seal_txt(&secret, &Record { entries }).unwrap().iter().map(|c| c.len()).sum()
            })
            .collect();
        assert!(sizes.windows(2).all(|w| w[0] == w[1]), "chunk bytes differ by member count: {sizes:?}");
        assert_eq!(open_txt(&secret, &seal_txt(&secret, &Record::default()).unwrap()), Some(Record::default()));
    }

    #[test]
    fn seal_rejects_an_oversized_entry_without_panicking() {
        let huge = Record { entries: vec![Entry { id: [1; 32], addr: vec![7u8; 2_000], seen_ms: 1 }] };
        assert_eq!(seal_txt(&[1u8; 32], &huge), Err(RecordTooLarge));
        // An oversized OLDER entry is just dropped.
        let mixed = Record { entries: vec![entry(2, 5), Entry { id: [1; 32], addr: vec![7u8; 2_000], seen_ms: 1 }] };
        let opened = open_txt(&[1u8; 32], &seal_txt(&[1u8; 32], &mixed).unwrap()).unwrap();
        assert_eq!(opened.entries, vec![entry(2, 5)]);
    }

    #[test]
    fn open_rejects_nonzero_padding() {
        let secret = [2u8; 32];
        let mut plain = postcard::to_allocvec(&(RECORD_VERSION, &Record { entries: vec![entry(1, 1)] })).unwrap();
        plain.resize(PADDED_LEN, 0);
        *plain.last_mut().unwrap() = 1;
        let sealed = MeshCipher::from_rendezvous(&secret).seal_aad(&plain, AAD);
        let txt = vec![format!("0{}", data_encoding::BASE64URL_NOPAD.encode(&sealed))];
        assert!(open_txt(&secret, &txt).is_none());
    }

    #[test]
    fn retain_fresh_drops_stale_and_future_entries_and_clamps() {
        let now = 10_000_000u64;
        let mut r = Record {
            entries: vec![
                entry(1, now - ENTRY_MAX_AGE_MS - 1),
                entry(2, now + ENTRY_MAX_FUTURE_MS + 1),
                entry(3, now + 5_000),
                entry(4, now - 10),
            ],
        };
        r.retain_fresh(now);
        assert_eq!(r.entries, vec![entry(3, now), entry(4, now - 10)]);
    }

    #[test]
    fn upsert_drops_a_far_future_entry() {
        let now = 10_000_000u64;
        let mut r = Record { entries: vec![entry(1, now + 3_600_000), entry(2, now - 5)] };
        r.upsert(entry(9, now), now);
        assert_eq!(r.entries.iter().map(|e| e.id[0]).collect::<Vec<_>>(), vec![9, 2]);
    }

    #[test]
    fn publish_seq_outruns_a_fast_clock() {
        assert_eq!(publish_seq_us(100, None), 100);
        assert_eq!(publish_seq_us(100, Some(50)), 100);
        assert_eq!(publish_seq_us(100, Some(5_000)), 5_001);
        assert_eq!(publish_seq_us(100, Some(u64::MAX)), i64::MAX as u64);
    }

    #[test]
    fn bep44_signable_layout_is_pinned() {
        assert_eq!(bep44_signable(42, b"abc"), b"3:seqi42e1:v3:abc".to_vec());
    }

    #[test]
    fn record_wire_layout_is_pinned() {
        let bytes =
            postcard::to_allocvec(&(1u8, Record { entries: vec![Entry { id: [1; 32], addr: vec![9, 9], seen_ms: 5 }] }))
                .unwrap();
        let mut expected = vec![1u8, 1];
        expected.extend_from_slice(&[1u8; 32]);
        expected.extend_from_slice(&[2, 9, 9, 5]);
        assert_eq!(bytes, expected);
    }

    #[test]
    fn discovery_mode_parses() {
        assert_eq!(DiscoveryMode::parse(""), Some(DiscoveryMode::N0));
        assert_eq!(DiscoveryMode::parse("n0"), Some(DiscoveryMode::N0));
        assert_eq!(DiscoveryMode::parse("N0"), Some(DiscoveryMode::N0));
        assert_eq!(DiscoveryMode::parse(" dht "), Some(DiscoveryMode::Dht));
        assert_eq!(DiscoveryMode::parse("BOTH"), Some(DiscoveryMode::Both));
        assert_eq!(DiscoveryMode::parse("bogus"), None);
        assert!(DiscoveryMode::N0.uses_n0() && !DiscoveryMode::N0.uses_rendezvous());
        assert!(DiscoveryMode::Dht.uses_rendezvous() && !DiscoveryMode::Dht.uses_n0());
        assert!(DiscoveryMode::Both.uses_n0() && DiscoveryMode::Both.uses_rendezvous());
        assert_eq!(DiscoveryMode::Dht.as_str(), "dht");
    }

    #[test]
    fn parse_relays_rules() {
        assert_eq!(parse_relays(""), Ok(None));
        assert_eq!(parse_relays("none"), Ok(Some(vec![])));
        assert_eq!(parse_relays("NONE"), Ok(Some(vec![])));
        assert_eq!(
            parse_relays("https://a.example/, http://b.example"),
            Ok(Some(vec!["https://a.example".to_string(), "http://b.example".to_string()]))
        );
        assert_eq!(parse_relays("ftp://bad.example"), Err("ftp://bad.example".to_string()));
    }

    #[test]
    fn publish_schedule_first_due_then_periodic() {
        let now = 1_000u64;
        let mut sched = PublishSchedule::new(now, 42);
        assert!(!sched.due(now, None), "no address yet");
        assert!(sched.due(now, Some(1)), "first publish is immediately due");
        sched.on_result(now, Some(1), true);
        assert!(!sched.due(now + 1, Some(1)), "not due again right away");
        let next = sched.next_at;
        assert!(next > now, "scheduled in the future");
        assert!(
            next >= now + PUBLISH_EVERY_MS * 8 / 10 && next <= now + PUBLISH_EVERY_MS * 12 / 10,
            "jittered 80%-120%: {next}"
        );
        assert!(sched.due(next, Some(1)), "due once the period elapses");
    }

    #[test]
    fn publish_schedule_addr_change_respects_min_gap() {
        let now = 1_000u64;
        let mut sched = PublishSchedule::new(now, 7);
        sched.on_result(now, Some(1), true);
        // Address changes (fp differs) immediately, but we're inside the min gap.
        assert!(!sched.due(now + 1, Some(2)), "min gap after a successful publish");
        assert!(sched.due(now + PUBLISH_MIN_GAP_MS, Some(2)), "due once the min gap has passed");
    }

    #[test]
    fn publish_schedule_failure_backs_off() {
        let now = 1_000u64;
        let mut sched = PublishSchedule::new(now, 13);
        sched.on_result(now, Some(1), false);
        let first_retry = sched.next_at - now;
        assert_eq!(first_retry, PUBLISH_RETRY_MIN_MS);
        sched.on_result(sched.next_at, Some(1), false);
        let second_retry = sched.next_at - (now + first_retry);
        assert_eq!(second_retry, PUBLISH_RETRY_MIN_MS * 2);
    }

    #[test]
    fn publish_schedule_retry_jitter_stays_in_bounds_through_the_cap() {
        let initial_delay = |seed| {
            let mut sched = PublishSchedule::new(0, seed).with_retry_jitter();
            sched.on_result(0, Some(1), false);
            sched.retry_in_ms(0)
        };
        assert_ne!(initial_delay(1), initial_delay(3), "different seeds spread out the first retry");

        let mut sched = PublishSchedule::new(0, 13).with_retry_jitter();
        let (mut now, mut base) = (0, PUBLISH_RETRY_MIN_MS);
        for _ in 0..10 {
            sched.on_partial_success(now, Some(1));
            let delay = sched.retry_in_ms(now);
            let bounds = (base - base / 10)..=(base + base / 10).min(PUBLISH_EVERY_MS);
            assert!(bounds.contains(&delay), "{delay} ms outside {bounds:?}");
            assert!(!sched.due(now + delay - 1, Some(1)));
            now += delay;
            assert!(sched.due(now, Some(1)));
            base = (base * 2).min(PUBLISH_EVERY_MS);
        }
        sched.on_result(now, Some(1), true);
        sched.on_result(sched.next_at, Some(1), false);
        assert!(sched.retry <= 2 * PUBLISH_RETRY_MIN_MS, "a full success resets the backoff");
    }

    #[test]
    fn publish_schedule_retry_jitter_preserves_relay_and_address_preemption() {
        let mut sched = PublishSchedule::new(0, 13).with_retry_jitter();
        for _ in 0..5 {
            sched.on_partial_success(0, Some(1));
        }
        let gap = PUBLISH_MIN_GAP_MS;
        assert!(!sched.due(gap, Some(1)), "the retry deadline is still in the future");
        assert!(!sched.due(gap - 1, Some(2)), "address changes still respect the minimum gap");
        assert!(sched.due(gap, Some(2)), "an address change publishes as soon as the gap elapses");
        sched.on_relay(1, true);
        assert!(sched.due(1, Some(2)), "a first relay URL publishes without waiting for the gap");
    }

    #[test]
    fn resolve_gate_backs_off_without_new_peers() {
        let mut gate = ResolveGate::new();
        assert!(gate.allow(0), "first resolve always allowed");
        assert!(!gate.allow(1), "too soon");
        gate.on_found(0, 0);
        assert!(!gate.allow(RESOLVE_MIN_GAP_MS), "gap doubled after finding nothing new");
        assert!(gate.allow(RESOLVE_MIN_GAP_MS * 2), "doubled gap has passed");
        gate.on_found(RESOLVE_MIN_GAP_MS * 2, 3);
        assert!(gate.allow(RESOLVE_MIN_GAP_MS * 2 + RESOLVE_MIN_GAP_MS), "gap reset to the minimum");
    }

    /// A publish that went out before our relay URL is redone as soon as the relay
    /// appears, not after PUBLISH_MIN_GAP_MS; later address changes keep the gap.
    #[test]
    fn publish_schedule_republishes_on_the_first_relay() {
        let now = 1_000u64;
        let mut sched = PublishSchedule::new(now, 3);
        sched.on_relay(now, false);
        assert!(sched.due(now, Some(1)));
        sched.on_result(now, Some(1), true);
        sched.on_relay(now + 500, false);
        assert!(!sched.due(now + 500, Some(1)), "no relay yet: nothing new to publish");
        sched.on_relay(now + 1_000, true);
        assert!(sched.due(now + 1_000, Some(2)), "the first relay URL is published at once");
        sched.on_result(now + 1_000, Some(2), true);
        sched.on_relay(now + 2_000, true);
        assert!(!sched.due(now + 2_000, Some(3)), "a later change waits out the min gap");
    }

    /// A first publish that already lists the relay isn't followed by another one.
    #[test]
    fn publish_schedule_with_a_relay_from_the_start_publishes_once() {
        let now = 1_000u64;
        let mut sched = PublishSchedule::new(now, 5);
        sched.on_relay(now, true);
        assert!(sched.due(now, Some(1)));
        sched.on_result(now, Some(1), true);
        sched.on_relay(now + 1_000, true);
        assert!(!sched.due(now + 1_000, Some(1)));
    }

    /// While the record lists no peer with a relay URL, resolves come 2, 5, then 10 s
    /// apart and `retry_due` reports each; then the usual gap (no self-driven retry).
    /// A dialable record ends the run; a later undialable one starts it over.
    #[test]
    fn resolve_gate_retries_sooner_while_the_record_is_undialable() {
        let mut gate = ResolveGate::new();
        let mut t = 0;
        assert!(gate.allow(t));
        gate.on_found(t, 1);
        gate.on_record_dialable(false);
        for gap in RESOLVE_UNDIALABLE_GAPS_MS {
            assert!(gate.has_quick_retry());
            assert!(!gate.retry_due(t + gap - 1), "not before {gap} ms");
            assert!(gate.retry_due(t + gap), "due after {gap} ms");
            t += gap;
            assert!(gate.allow(t));
            gate.on_found(t, 0);
            gate.on_record_dialable(false);
        }
        assert!(!gate.has_quick_retry(), "the quick retries are used up");
        assert!(!gate.retry_due(t + RESOLVE_MAX_GAP_MS));
        assert!(!gate.allow(t + RESOLVE_MIN_GAP_MS - 1), "back to the usual gap");
        assert!(gate.allow(t + RESOLVE_MIN_GAP_MS));
        t += RESOLVE_MIN_GAP_MS;
        gate.on_found(t, 0);
        gate.on_record_dialable(true);
        assert!(!gate.retry_due(t + RESOLVE_MAX_GAP_MS));
        t += RESOLVE_MIN_GAP_MS * 2;
        assert!(gate.allow(t));
        gate.on_found(t, 0);
        gate.on_record_dialable(false);
        assert!(gate.retry_due(t + RESOLVE_UNDIALABLE_GAPS_MS[0]), "a new undialable run starts at 2 s");
    }

    /// An invite channel's gate: the same 2, 5, 10 s quick retries while the record is
    /// empty, then `CHANNEL_RESOLVE_FAST_GAP_MS` up to `CHANNEL_RESOLVE_FAST_WINDOW_MS`,
    /// then `CHANNEL_RESOLVE_GAP_MS` up to `CHANNEL_RESOLVE_LONG_WAIT_MS`, then
    /// `CHANNEL_RESOLVE_LONG_GAP_MS`, and resetting to `CHANNEL_RESOLVE_FAST_GAP_MS` when
    /// a (perhaps offline) owner is found.
    #[test]
    fn channel_resolve_gate_speeds_up_then_backs_off_in_three_phases() {
        let mut gate = ResolveGate::channel();
        let mut t = 0;
        assert!(gate.allow(t));
        gate.on_found(t, 0);
        gate.on_record_dialable(false);
        for gap in RESOLVE_UNDIALABLE_GAPS_MS {
            assert!(!gate.retry_due(t + gap - 1), "not before {gap} ms");
            assert!(gate.retry_due(t + gap), "due after {gap} ms");
            t += gap;
            assert!(gate.allow(t));
            gate.on_found(t, 0);
            gate.on_record_dialable(false);
        }
        assert!(!gate.has_quick_retry(), "the quick retries are used up");
        while t < CHANNEL_RESOLVE_FAST_WINDOW_MS {
            assert!(!gate.allow(t + CHANNEL_RESOLVE_FAST_GAP_MS - 1), "not before fast gap");
            t += CHANNEL_RESOLVE_FAST_GAP_MS;
            assert!(gate.allow(t), "resolves at fast gap");
            gate.on_found(t, 0);
            gate.on_record_dialable(false);
        }
        while t < CHANNEL_RESOLVE_LONG_WAIT_MS {
            assert!(!gate.allow(t + CHANNEL_RESOLVE_GAP_MS - 1), "not before mid gap");
            t += CHANNEL_RESOLVE_GAP_MS;
            assert!(gate.allow(t), "resolves at mid gap");
            gate.on_found(t, 0);
            gate.on_record_dialable(false);
        }
        for _ in 0..5 {
            assert!(!gate.allow(t + CHANNEL_RESOLVE_LONG_GAP_MS - 1), "not before long gap");
            t += CHANNEL_RESOLVE_LONG_GAP_MS;
            assert!(gate.allow(t), "resolves at long gap");
            gate.on_found(t, 0);
            gate.on_record_dialable(false);
        }
        gate.on_found(t, 1);
        gate.on_record_dialable(true);
        assert!(!gate.allow(t + CHANNEL_RESOLVE_FAST_GAP_MS - 1));
        assert!(
            gate.allow(t + CHANNEL_RESOLVE_FAST_GAP_MS),
            "a found owner that can't be reached resets to the fast gap"
        );
    }

    #[test]
    fn channel_resolve_gate_never_exceeds_the_per_minute_cap() {
        let mut gate = ResolveGate::channel();
        let mut allowed = Vec::new();
        for t in (0..=CHANNEL_RESOLVE_LONG_WAIT_MS + 120_000).step_by(1_000) {
            if gate.allow(t) {
                allowed.push(t);
                gate.on_found(t, 0);
                gate.on_record_dialable(false);
            }
        }
        assert!(!allowed.is_empty());
        for (i, &start) in allowed.iter().enumerate() {
            let count = allowed[i..].iter().take_while(|&&ts| ts < start + 60_000).count() as u64;
            assert!(
                count <= CHANNEL_RESOLVE_MAX_PER_MIN,
                "window starting at {start} ms had {count} resolves (cap {CHANNEL_RESOLVE_MAX_PER_MIN})"
            );
        }
    }

    #[test]
    fn creator_bound_rendezvous_roundtrip_and_v1_isolation() {
        let nonce = [0x33u8; 32];
        let creator = [0x44u8; 32];
        let bound = BoardSecret::CreatorBound { nonce, creator };
        let rec = Record { entries: vec![Entry { id: [1u8; 32], addr: vec![2, 3, 4], seen_ms: 1234 }] };
        let txt = seal_txt_for(&bound, &rec).expect("seal creator-bound record");
        assert_eq!(open_txt_for(&bound, &txt), Some(rec));
        let base = blake3::derive_key("riftpipe creator secret v1", &[nonce, creator].concat());
        assert!(open_txt_for(&BoardSecret::Legacy(base), &txt).is_none());
        assert!(open_txt(&base, &txt).is_none());
        assert!(open_txt_for(&BoardSecret::CreatorBound { nonce, creator: [0x55u8; 32] }, &txt).is_none());
    }
}
