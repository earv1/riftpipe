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
//!     (periodic, plus a minimum gap after an address change) and backs off on
//!     failure.
//!   * **Resolving** is paced by [`ResolveGate`]: once at session start, then
//!     whenever the caller has lost its neighbours, backing off while nothing
//!     new turns up.
//!   * **Modes** ([`DiscoveryMode`]) select whether a peer talks to n0 DNS,
//!     publishes/resolves the board record, or both — see `net::rendezvous`
//!     (native) and `web::rendezvous` (browser) for the I/O that drives this
//!     module's pure policy and crypto.
//!
//! The record is sealed with [`crate::crypto::MeshCipher::from_rendezvous`]
//! (a domain-separated AEAD key derived from the board secret, independent of
//! the mesh-frame key and the gossip topic) and encoded into DNS-TXT-safe
//! chunks ([`seal_txt`] / [`open_txt`]) so it can ride a pkarr record's `_rp`
//! TXT strings or an equivalent BitTorrent-DHT mutable item.

use crate::crypto::MeshCipher;
use serde::{Deserialize, Serialize};

/// blake3 context for the record's signing key: `blake3::derive_key(SIGNING_CONTEXT, secret)`.
const SIGNING_CONTEXT: &str = "riftpipe board rendezvous key v1";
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
/// Ciphertext is shrunk (oldest entries dropped) until it fits this budget.
pub const MAX_SEALED_LEN: usize = 600;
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
/// Per-backend timeout for a resolve or publish.
pub const BACKEND_TIMEOUT_MS: u64 = 10_000;

/// Default pkarr relays (DHT-backed, not n0-run) used when no `--pkarr-relay` /
/// `pkarr=` is given.
pub const DEFAULT_PKARR_RELAYS: &[&str] = &["https://pkarr.pubky.app", "https://relay.pkarr.org"];

/// AEAD associated data bound into the sealed record (not encrypted, not transmitted).
const AAD: &[u8] = b"riftpipe rendezvous record v1";

/// The record's signing seed: `blake3::derive_key(SIGNING_CONTEXT, secret)`. Only
/// link holders (who know the board secret) can derive this, so the record key
/// never reveals — and is never derived from — any device's identity.
pub fn signing_seed(secret: &[u8; 32]) -> [u8; 32] {
    blake3::derive_key(SIGNING_CONTEXT, secret)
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

    /// Insert `me` as the publisher: drop any existing entry for `me.id` and
    /// anything older than [`ENTRY_MAX_AGE_MS`], sort the rest by recency, put
    /// `me` at index 0, and cap at [`MAX_ENTRIES`].
    ///
    /// Invariant: after this call, `entries[0]` is the publisher.
    pub fn upsert(&mut self, me: Entry, now_ms: u64) {
        self.entries
            .retain(|e| e.id != me.id && now_ms.saturating_sub(e.seen_ms) <= ENTRY_MAX_AGE_MS);
        self.entries.sort_by(|a, b| b.seen_ms.cmp(&a.seen_ms).then(a.id.cmp(&b.id)));
        self.entries.insert(0, me);
        self.entries.truncate(MAX_ENTRIES);
    }

    /// Every entry's id except `me`.
    pub fn ids_except(&self, me: [u8; 32]) -> Vec<[u8; 32]> {
        self.entries.iter().filter(|e| e.id != me).map(|e| e.id).collect()
    }
}

/// Seal `record` under the rendezvous AEAD key and split it into DNS-TXT-safe
/// chunks, dropping the oldest entries (from the end — `entries[0]`, the
/// publisher, is never dropped while more than one entry remains) until the
/// ciphertext fits [`MAX_SEALED_LEN`].
///
/// Each returned string is at most one digit (`'0'..`) plus [`TXT_CHUNK`] - 1
/// base64url characters, so at most 10 chunks are ever produced for any input
/// that satisfies the size budget above.
pub fn seal_txt(secret: &[u8; 32], record: &Record) -> Vec<String> {
    let mut rec = record.clone();
    let sealed = loop {
        let plain = postcard::to_allocvec(&(RECORD_VERSION, &rec)).expect("encode");
        let sealed = MeshCipher::from_rendezvous(secret).seal_aad(&plain, AAD);
        if sealed.len() <= MAX_SEALED_LEN || rec.entries.len() <= 1 {
            break sealed;
        }
        rec.entries.pop();
    };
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
    debug_assert!(pieces.len() <= 10, "sealed record produced too many TXT chunks");
    pieces
}

/// Inverse of [`seal_txt`]: chunks may arrive in any order (`Vec<String>` from
/// DNS TXT records has no guaranteed order), so this sorts by the leading
/// index digit and requires exactly `0..n` with no gap or duplicate before
/// reassembling, decoding, opening, and version-checking.
pub fn open_txt(secret: &[u8; 32], txt: &[String]) -> Option<Record> {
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
    let plain = MeshCipher::from_rendezvous(secret).open_aad(&sealed, AAD)?;
    let (version, record): (u8, Record) = postcard::from_bytes(&plain).ok()?;
    (version == RECORD_VERSION).then_some(record)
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
/// address change, with exponential backoff on failure.
#[derive(Debug, Clone)]
pub struct PublishSchedule {
    next_at: u64,
    last_ok_at: Option<u64>,
    last_fp: Option<u64>,
    retry: u64,
    rng: u64,
}

impl PublishSchedule {
    pub fn new(now: u64, seed: u64) -> Self {
        PublishSchedule { next_at: now, last_ok_at: None, last_fp: None, retry: PUBLISH_RETRY_MIN_MS, rng: seed | 1 }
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
            && self.last_ok_at.map_or(true, |t| now >= t + PUBLISH_MIN_GAP_MS)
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
            self.next_at = now + self.retry;
            self.retry = (self.retry * 2).min(PUBLISH_EVERY_MS);
        }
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
/// does.
#[derive(Debug, Clone)]
pub struct ResolveGate {
    last_at: Option<u64>,
    gap: u64,
}

impl Default for ResolveGate {
    fn default() -> Self {
        Self::new()
    }
}

impl ResolveGate {
    pub fn new() -> Self {
        ResolveGate { last_at: None, gap: RESOLVE_MIN_GAP_MS }
    }

    /// `false` if the last resolve was within the current gap; otherwise
    /// records `now` as the last resolve time and returns `true`.
    pub fn allow(&mut self, now: u64) -> bool {
        if let Some(last) = self.last_at {
            if now < last + self.gap {
                return false;
            }
        }
        self.last_at = Some(now);
        true
    }

    /// Call after a resolve with how many *new* peers it found: resets the gap
    /// to the minimum if any, otherwise doubles it up to the maximum.
    pub fn on_found(&mut self, new_peers: usize) {
        self.gap = if new_peers > 0 { RESOLVE_MIN_GAP_MS } else { (self.gap * 2).min(RESOLVE_MAX_GAP_MS) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signing_seed_is_deterministic_and_secret_dependent() {
        let s1 = [1u8; 32];
        let s2 = [2u8; 32];
        assert_eq!(signing_seed(&s1), signing_seed(&s1), "deterministic");
        assert_ne!(signing_seed(&s1), signing_seed(&s2), "secret-dependent");
        assert_ne!(signing_seed(&s1), crate::crypto::topic_from_secret(&s1), "differs from the topic");
    }

    fn entry(id: u8, seen_ms: u64) -> Entry {
        Entry { id: [id; 32], addr: vec![1, 2, 3], seen_ms }
    }

    #[test]
    fn seal_then_open_round_trips() {
        let secret = [9u8; 32];
        let record = Record { entries: vec![entry(1, 100), entry(2, 50)] };
        let chunks = seal_txt(&secret, &record);
        let opened = open_txt(&secret, &chunks).expect("opens");
        assert_eq!(opened, record);
    }

    #[test]
    fn wrong_secret_cannot_open() {
        let record = Record { entries: vec![entry(1, 100)] };
        let chunks = seal_txt(&[9u8; 32], &record);
        assert!(open_txt(&[8u8; 32], &chunks).is_none());
    }

    #[test]
    fn open_accepts_shuffled_chunks() {
        let secret = [3u8; 32];
        let record = Record { entries: vec![entry(1, 100), entry(2, 50), entry(3, 999_999)] };
        let mut chunks = seal_txt(&secret, &record);
        chunks.reverse();
        assert_eq!(open_txt(&secret, &chunks), Some(record));
    }

    #[test]
    fn open_rejects_a_missing_chunk() {
        let secret = [4u8; 32];
        let record = Record { entries: vec![entry(1, 100), entry(2, 50), entry(3, 999_999)] };
        let mut chunks = seal_txt(&secret, &record);
        if chunks.len() < 2 {
            // Force at least two chunks so removing one leaves a gap.
            chunks.push("1x".to_string());
        }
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
        let chunks = seal_txt(&secret, &record);
        assert!(chunks.len() <= 4, "expected <= 4 chunks, got {}", chunks.len());
        for c in &chunks {
            assert!(c.len() <= 250, "chunk too long: {}", c.len());
        }
        let opened = open_txt(&secret, &chunks).expect("opens");
        assert_eq!(opened.entries[0].id, [0u8; 32], "the newest (publisher) entry survives");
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
    fn resolve_gate_backs_off_without_new_peers() {
        let mut gate = ResolveGate::new();
        assert!(gate.allow(0), "first resolve always allowed");
        assert!(!gate.allow(1), "too soon");
        gate.on_found(0);
        assert!(!gate.allow(RESOLVE_MIN_GAP_MS), "gap doubled after finding nothing new");
        assert!(gate.allow(RESOLVE_MIN_GAP_MS * 2), "doubled gap has passed");
        gate.on_found(3);
        assert!(gate.allow(RESOLVE_MIN_GAP_MS * 2 + RESOLVE_MIN_GAP_MS), "gap reset to the minimum");
    }
}
