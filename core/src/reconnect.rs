//! Reconnection policy shared by the native and browser mesh drivers.

use serde::{Deserialize, Serialize};

pub const REJOIN_MIN_MS: u64 = 1_000;
pub const REJOIN_MAX_MS: u64 = 16_000;
/// The cap for a host with nobody connected: it has no bootstrap, and its joiners dial it
/// themselves (it's their bootstrap), so re-dialing its book is the slow path and backs off
/// to minutes. Each dial of a dead id costs a DNS query and an HTTPS address lookup.
pub const REJOIN_LONELY_HOST_MAX_MS: u64 = 300_000;
pub const PEER_BOOK_CAP: usize = 16;

/// When to re-dial after losing every neighbor: first attempt REJOIN_MIN_MS after the
/// loss, then doubling to the cap (REJOIN_MAX_MS, or [`Rejoin::with_max`]); reset on any
/// neighbor or a peer-book change; `on_online` = retry now.
#[derive(Debug, Clone)]
pub struct Rejoin { backoff: u64, next_at: Option<u64>, max: u64 }
impl Default for Rejoin { fn default() -> Self { Self::new() } }
impl Rejoin {
    pub fn new() -> Self { Self::with_max(REJOIN_MAX_MS) }
    /// Backoff capped at `max_ms` (at least REJOIN_MIN_MS).
    pub fn with_max(max_ms: u64) -> Self { Rejoin { backoff: REJOIN_MIN_MS, next_at: None, max: max_ms.max(REJOIN_MIN_MS) } }
    pub fn on_neighbors(&mut self, count: usize, now: u64) {
        if count > 0 { self.next_at = None; self.backoff = REJOIN_MIN_MS; }
        else if self.next_at.is_none() { self.next_at = Some(now + self.backoff); }
    }
    pub fn on_online(&mut self, now: u64) {
        self.backoff = REJOIN_MIN_MS;
        if self.next_at.is_some() { self.next_at = Some(now); }
    }
    /// The peer book changed (a new or newly-first id): start the backoff over, so a
    /// pending attempt comes no later than REJOIN_MIN_MS from now.
    pub fn on_book_change(&mut self, now: u64) {
        self.backoff = REJOIN_MIN_MS;
        if let Some(t) = self.next_at { self.next_at = Some(t.min(now + REJOIN_MIN_MS)); }
    }
    /// `true` if an attempt is due now; schedules the next one (doubled backoff).
    pub fn due(&mut self, now: u64) -> bool {
        match self.next_at {
            Some(t) if now >= t => {
                self.backoff = (self.backoff * 2).min(self.max);
                self.next_at = Some(now + self.backoff);
                true
            }
            _ => false,
        }
    }
    pub fn next_at(&self) -> Option<u64> { self.next_at }
}

/// Peers recently seen on ONE board (topic), most-recent first, capped — persisted so a
/// restarted peer can re-dial them (the host has no bootstrap of its own).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct PeerBook { topic: [u8; 32], ids: Vec<[u8; 32]> }
impl PeerBook {
    pub fn new(topic: [u8; 32]) -> Self { PeerBook { topic, ids: Vec::new() } }
    pub fn topic(&self) -> [u8; 32] { self.topic }
    pub fn ids(&self) -> &[[u8; 32]] { &self.ids }
    /// Record `id` as most recent; `false` if nothing changed (it's `me`, or already first).
    pub fn note(&mut self, id: [u8; 32], me: [u8; 32]) -> bool {
        if id == me || self.ids.first() == Some(&id) { return false; }
        self.ids.retain(|x| *x != id);
        self.ids.insert(0, id);
        self.ids.truncate(PEER_BOOK_CAP);
        true
    }
    pub fn encode(&self) -> Vec<u8> { postcard::to_allocvec(self).unwrap_or_default() }
    /// Decode; an empty book for `topic` if corrupt or for another board.
    pub fn decode(topic: [u8; 32], bytes: &[u8]) -> PeerBook {
        match postcard::from_bytes::<PeerBook>(bytes) { Ok(b) if b.topic == topic => b, _ => PeerBook::new(topic) }
    }
}

/// Who to re-dial: the bootstrap first, then the book; deduped, never ourselves.
pub fn rejoin_targets(bootstrap: Option<[u8; 32]>, book: &PeerBook, me: [u8; 32]) -> Vec<[u8; 32]> {
    let mut out = Vec::new();
    for id in bootstrap.into_iter().chain(book.ids().iter().copied()) {
        if id != me && !out.contains(&id) { out.push(id); }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkState { Waiting, Connected, Reconnecting, Offline }
impl LinkState {
    pub fn as_str(&self) -> &'static str {
        match self { LinkState::Waiting => "waiting", LinkState::Connected => "connected",
                     LinkState::Reconnecting => "reconnecting", LinkState::Offline => "offline" }
    }
}
/// offline beats everything; any neighbor = connected; lost all after having one =
/// reconnecting; never had one = waiting.
pub fn link_state(neighbors: usize, ever_connected: bool, online: bool) -> LinkState {
    if !online { LinkState::Offline } else if neighbors > 0 { LinkState::Connected }
    else if ever_connected { LinkState::Reconnecting } else { LinkState::Waiting }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejoin_backs_off_and_resets() {
        let mut r = Rejoin::new();
        r.on_neighbors(0, 0);
        let mut fired = Vec::new();
        for now in 0..=50_000u64 {
            if r.due(now) { fired.push(now); }
        }
        assert_eq!(fired, vec![1000, 3000, 7000, 15000, 31000, 47000]);
        r.on_neighbors(1, 47_001);
        assert_eq!(r.next_at(), None);
        r.on_neighbors(0, 50_000);
        assert_eq!(r.next_at(), Some(51_000));
    }

    #[test]
    fn lonely_host_rejoin_backs_off_to_five_minutes_and_resets() {
        let mut r = Rejoin::with_max(REJOIN_LONELY_HOST_MAX_MS);
        r.on_neighbors(0, 0);
        let mut fired = Vec::new();
        for now in (0..=1_200_000u64).step_by(1000) {
            if r.due(now) { fired.push(now); }
        }
        let gaps: Vec<u64> = fired.windows(2).map(|w| (w[1] - w[0]) / 1000).collect();
        assert_eq!(fired[0], 1000);
        assert_eq!(gaps, vec![2, 4, 8, 16, 32, 64, 128, 256, 300, 300]);
        // A peer connects (e.g. a joiner re-dials the host): the next loss starts at 1 s again.
        r.on_neighbors(1, 1_200_500);
        assert_eq!(r.next_at(), None);
        r.on_neighbors(0, 1_300_000);
        assert_eq!(r.next_at(), Some(1_301_000));
        assert!(r.due(1_301_000));
        assert_eq!(r.next_at(), Some(1_303_000));
    }

    #[test]
    fn rejoin_book_change_resets_the_backoff() {
        let mut r = Rejoin::with_max(REJOIN_LONELY_HOST_MAX_MS);
        r.on_neighbors(0, 0);
        let mut now = 0;
        while r.next_at().unwrap() - now < 300_000 {
            now = r.next_at().unwrap();
            assert!(r.due(now));
        }
        r.on_book_change(now + 10);
        assert_eq!(r.next_at(), Some(now + 1010), "a pending attempt is pulled in to 1 s");
        assert!(r.due(now + 1010));
        assert_eq!(r.next_at(), Some(now + 3010), "then the doubling starts over");
        // Connected (no pending attempt): a book change schedules nothing.
        r.on_neighbors(2, now + 4000);
        r.on_book_change(now + 4001);
        assert_eq!(r.next_at(), None);
    }

    #[test]
    fn rejoin_online_retries_now() {
        let mut r = Rejoin::new();
        r.on_neighbors(0, 0);
        assert!(r.due(1000));
        assert!(r.due(3000));
        r.on_online(3500);
        assert!(r.due(3500));
        // Plan deviation: the plan's prose expected `next_at() == Some(4500)` here, but
        // the plan's own literal `due`/`on_online` code (used verbatim above) computes
        // Some(5500): `due` always doubles `backoff` (1000 -> 2000) before adding it to
        // `now`, including on the attempt that `on_online` just made immediate. Keeping
        // the literal code (it's what later steps build on) and fixing the expected
        // number to match its actual, correct-per-the-stated-policy behavior.
        assert_eq!(r.next_at(), Some(5500));

        let mut r2 = Rejoin::new();
        r2.on_neighbors(1, 0);
        r2.on_online(100);
        assert_eq!(r2.next_at(), None);
    }

    #[test]
    fn peer_book_mru_cap_and_topic() {
        let topic = [1u8; 32];
        let me = [2u8; 32];
        let mut book = PeerBook::new(topic);
        assert!(!book.note(me, me));
        let id0 = [3u8; 32];
        assert!(book.note(id0, me));
        assert!(!book.note(id0, me));

        for i in 0..20u8 {
            let mut id = [0u8; 32];
            id[0] = i;
            book.note(id, me);
        }
        assert_eq!(book.ids().len(), 16);
        let mut newest = [0u8; 32];
        newest[0] = 19;
        assert_eq!(book.ids().first(), Some(&newest));

        let older = book.ids()[5];
        assert!(book.note(older, me));
        assert_eq!(book.ids().first(), Some(&older));

        let other_topic = [9u8; 32];
        assert_eq!(PeerBook::decode(other_topic, &book.encode()), PeerBook::new(other_topic));
        assert_eq!(PeerBook::decode(topic, &[0xff, 0xff, 0xff]), PeerBook::new(topic));

        let roundtrip = PeerBook::decode(topic, &book.encode());
        assert_eq!(roundtrip, book);
    }

    #[test]
    fn rejoin_targets_dedup() {
        let me = [0u8; 32];
        let bootstrap = [1u8; 32];
        let mut book = PeerBook::new([9u8; 32]);
        book.note(bootstrap, me);
        book.note([2u8; 32], me);
        book.note(me, me);
        let targets = rejoin_targets(Some(bootstrap), &book, me);
        assert_eq!(targets, vec![bootstrap, [2u8; 32]]);
    }

    #[test]
    fn link_state_table() {
        assert_eq!(link_state(0, false, true), LinkState::Waiting);
        assert_eq!(link_state(1, false, true), LinkState::Connected);
        assert_eq!(link_state(0, true, true), LinkState::Reconnecting);
        assert_eq!(link_state(3, true, false), LinkState::Offline);
    }
}
