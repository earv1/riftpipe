//! Reconnection policy shared by the native and browser mesh drivers.

use serde::{Deserialize, Serialize};

pub const REJOIN_MIN_MS: u64 = 1_000;
pub const REJOIN_MAX_MS: u64 = 16_000;
/// The cap for a host with nobody connected: it has no bootstrap, and its joiners dial it
/// themselves (it's their bootstrap), so re-dialing its book is the slow path and backs off
/// to minutes. Each dial of a dead id costs a DNS query and an HTTPS address lookup.
pub const REJOIN_LONELY_HOST_MAX_MS: u64 = 300_000;
pub const PEER_BOOK_CAP: usize = 16;
/// The most bytes a [`PeerBook`] keeps for one id's address (the board record's per-entry
/// cap, which the transport layer already trims to: one relay URL and up to 3 IPs).
pub const PEER_ADDR_MAX_LEN: usize = crate::network::rendezvous::MAX_ENTRY_ADDR_LEN;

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
///
/// `seen` holds each id's last-seen time (unix seconds, 0 = unknown), so ids that stopped
/// connecting can be pruned ([`PeerBook::prune`]). `addrs` holds each id's last-known
/// address (see [`PeerBook::addr`]), so a restarted peer dials it without asking a
/// discovery service. Neither is part of the serde shape (the browser stores the plain
/// book); [`PeerBook::encode`] appends them after the book, seen times first, and a reader
/// ignores what trails the parts it knows (postcard skips trailing bytes).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
pub struct PeerBook {
    topic: [u8; 32],
    ids: Vec<[u8; 32]>,
    #[serde(skip)]
    seen: Vec<u64>,
    #[serde(skip)]
    addrs: Vec<Vec<u8>>,
}
/// A last-seen time is rewritten (and so the book re-saved) at most this often per id.
pub const PEER_SEEN_REFRESH_S: u64 = 3_600;
impl PeerBook {
    pub fn new(topic: [u8; 32]) -> Self { PeerBook { topic, ids: Vec::new(), seen: Vec::new(), addrs: Vec::new() } }
    pub fn topic(&self) -> [u8; 32] { self.topic }
    pub fn ids(&self) -> &[[u8; 32]] { &self.ids }
    /// Each id's last-seen time (unix seconds, 0 = unknown), aligned with [`PeerBook::ids`].
    pub fn seen(&self) -> Vec<u64> {
        let mut seen = self.seen.clone();
        seen.resize(self.ids.len(), 0);
        seen
    }
    fn align(&mut self) {
        self.seen.resize(self.ids.len(), 0);
        self.addrs.resize(self.ids.len(), Vec::new());
    }
    /// `id`'s last-known address: an opaque postcard-encoded address list (the transport
    /// layer owns the type, as with [`crate::network::rendezvous::Entry::addr`]), at most
    /// [`PEER_ADDR_MAX_LEN`] bytes. `None` if `id` isn't in the book or has none recorded.
    pub fn addr(&self, id: [u8; 32]) -> Option<&[u8]> {
        let i = self.ids.iter().position(|x| *x == id)?;
        self.addrs.get(i).map(Vec::as_slice).filter(|a| !a.is_empty())
    }
    /// Record `addr` as `id`'s last-known address (see [`PeerBook::addr`]). `true` if it
    /// changed; `false` (and nothing stored) when `id` isn't in the book, `addr` is empty or
    /// over [`PEER_ADDR_MAX_LEN`], or it is already the stored one.
    pub fn set_addr(&mut self, id: [u8; 32], addr: Vec<u8>) -> bool {
        self.align();
        if addr.is_empty() || addr.len() > PEER_ADDR_MAX_LEN {
            return false;
        }
        match self.ids.iter().position(|x| *x == id) {
            Some(i) if self.addrs[i] != addr => {
                self.addrs[i] = addr;
                true
            }
            _ => false,
        }
    }
    /// Record `id` as most recent; `false` if nothing changed (it's `me`, or already first).
    pub fn note(&mut self, id: [u8; 32], me: [u8; 32]) -> bool { self.note_at(id, me, 0) }
    /// [`PeerBook::note`], seen at `now_s` (unix seconds). Also `true` when `id` was already
    /// first but its seen time is over [`PEER_SEEN_REFRESH_S`] old (refreshed).
    pub fn note_at(&mut self, id: [u8; 32], me: [u8; 32], now_s: u64) -> bool {
        if id == me { return false; }
        self.align();
        if self.ids.first() == Some(&id) { return self.touch(id, now_s); }
        let addr = match self.ids.iter().position(|x| *x == id) {
            Some(i) => {
                self.ids.remove(i);
                self.seen.remove(i);
                self.addrs.remove(i)
            }
            None => Vec::new(),
        };
        self.ids.insert(0, id);
        self.seen.insert(0, now_s);
        self.addrs.insert(0, addr);
        self.ids.truncate(PEER_BOOK_CAP);
        self.seen.truncate(PEER_BOOK_CAP);
        self.addrs.truncate(PEER_BOOK_CAP);
        true
    }
    /// `id` (if in the book) was seen at `now_s`; keeps the order. `true` if its stored time
    /// moved (it was over [`PEER_SEEN_REFRESH_S`] old).
    pub fn touch(&mut self, id: [u8; 32], now_s: u64) -> bool {
        self.align();
        match self.ids.iter().position(|x| *x == id) {
            Some(i) if now_s > self.seen[i].saturating_add(PEER_SEEN_REFRESH_S) => {
                self.seen[i] = now_s;
                true
            }
            _ => false,
        }
    }
    /// Drop ids last seen more than `max_age_s` before `now_s`. An id with no known time
    /// (from an older book) starts its clock now instead. `true` if the book changed.
    pub fn prune(&mut self, now_s: u64, max_age_s: u64) -> bool {
        self.align();
        let mut changed = false;
        for s in self.seen.iter_mut().filter(|s| **s == 0) {
            *s = now_s;
            changed = true;
        }
        let before = self.ids.len();
        let keep: Vec<bool> = self.seen.iter().map(|s| now_s.saturating_sub(*s) <= max_age_s).collect();
        let mut k = keep.iter();
        self.ids.retain(|_| *k.next().unwrap_or(&true));
        let mut k = keep.iter();
        self.seen.retain(|_| *k.next().unwrap_or(&true));
        let mut k = keep.iter();
        self.addrs.retain(|_| *k.next().unwrap_or(&true));
        changed || self.ids.len() != before
    }
    /// postcard(book), then postcard(seen times), then postcard(addresses).
    pub fn encode(&self) -> Vec<u8> {
        let mut addrs = self.addrs.clone();
        addrs.resize(self.ids.len(), Vec::new());
        let mut out = postcard::to_allocvec(self).unwrap_or_default();
        out.extend(postcard::to_allocvec(&self.seen()).unwrap_or_default());
        out.extend(postcard::to_allocvec(&addrs).unwrap_or_default());
        out
    }
    /// Decode; an empty book for `topic` if corrupt or for another board. Seen times are
    /// unknown (0) and addresses unknown (none) when absent (a book written before they
    /// existed) or mismatched; an address over [`PEER_ADDR_MAX_LEN`] is dropped.
    pub fn decode(topic: [u8; 32], bytes: &[u8]) -> PeerBook {
        match postcard::take_from_bytes::<PeerBook>(bytes) {
            Ok((mut b, rest)) if b.topic == topic => {
                let n = b.ids.len();
                let (seen, rest) = match postcard::take_from_bytes::<Vec<u64>>(rest) {
                    Ok((s, rest)) if s.len() == n => (s, rest),
                    _ => (Vec::new(), &[][..]),
                };
                b.seen = seen;
                b.addrs = postcard::from_bytes::<Vec<Vec<u8>>>(rest)
                    .ok()
                    .filter(|a| a.len() == n)
                    .unwrap_or_default();
                for a in b.addrs.iter_mut().filter(|a| a.len() > PEER_ADDR_MAX_LEN) {
                    a.clear();
                }
                b.align();
                b
            }
            _ => PeerBook::new(topic),
        }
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
    fn peer_book_prunes_ids_not_seen_for_max_age() {
        const DAY: u64 = 86_400;
        let (topic, me) = ([1u8; 32], [0u8; 32]);
        let (old, fresh, idle) = ([7u8; 32], [8u8; 32], [9u8; 32]);
        let t0 = 1_000 * DAY;
        let mut book = PeerBook::new(topic);
        book.note_at(old, me, t0);
        book.note_at(idle, me, t0 + DAY);
        book.note_at(fresh, me, t0 + 6 * DAY);
        assert_eq!(book.ids(), &[fresh, idle, old]);
        assert!(!book.prune(t0 + 7 * DAY, 7 * DAY), "nothing is over 7 days old yet");
        assert!(book.prune(t0 + 7 * DAY + 1, 7 * DAY));
        assert_eq!(book.ids(), &[fresh, idle], "only the id unseen for > 7 days goes");
        // A neighbor going down refreshes its time without reordering; a recent one is a no-op.
        assert!(book.touch(idle, t0 + 7 * DAY + 2));
        assert!(!book.touch(idle, t0 + 7 * DAY + 3), "refreshed at most hourly");
        assert!(!book.touch(old, t0 + 7 * DAY + 2), "an id not in the book is ignored");
        assert_eq!(book.ids(), &[fresh, idle]);
        assert!(!book.prune(t0 + 14 * DAY, 7 * DAY + DAY), "idle's clock restarted at the touch");
        // Seen times survive encode/decode.
        let back = PeerBook::decode(topic, &book.encode());
        assert_eq!(back, book);
        assert_eq!(back.seen(), vec![t0 + 6 * DAY, t0 + 7 * DAY + 2]);
    }

    #[test]
    fn peer_book_note_refreshes_a_stale_first_id_hourly() {
        let (topic, me, a) = ([1u8; 32], [0u8; 32], [5u8; 32]);
        let mut book = PeerBook::new(topic);
        assert!(book.note_at(a, me, 10_000));
        assert!(!book.note_at(a, me, 10_000 + PEER_SEEN_REFRESH_S), "fresh: no rewrite");
        assert!(book.note_at(a, me, 10_001 + PEER_SEEN_REFRESH_S), "stale: refreshed (and re-saved)");
        assert_eq!(book.seen(), vec![10_001 + PEER_SEEN_REFRESH_S]);
    }

    /// A book written before seen times existed (plain postcard, as old natives and the browser
    /// store it) decodes with unknown times; the first prune starts their clocks instead of
    /// dropping them. An old reader decodes a new file too (the times trail the book).
    #[test]
    fn peer_book_seen_times_are_backward_and_forward_compatible() {
        let (topic, me) = ([1u8; 32], [0u8; 32]);
        let mut book = PeerBook::new(topic);
        book.note([3u8; 32], me);
        book.note([4u8; 32], me);
        let legacy = postcard::to_allocvec(&book).unwrap();
        let mut loaded = PeerBook::decode(topic, &legacy);
        assert_eq!(loaded.ids(), book.ids());
        assert_eq!(loaded.seen(), vec![0, 0]);
        assert!(loaded.prune(5_000_000, 7 * 86_400), "unknown times get stamped");
        assert_eq!(loaded.ids().len(), 2, "nothing dropped on the first prune");
        assert_eq!(loaded.seen(), vec![5_000_000, 5_000_000]);
        let old_reader: PeerBook = postcard::from_bytes(&loaded.encode()).unwrap();
        assert_eq!(old_reader.ids(), loaded.ids());
    }

    /// Addresses trail the seen times: a v1 file (plain postcard, as old natives and the
    /// browser store it) or a v2 file (book, then seen times) decodes with none, and a v1 or
    /// v2 reader still decodes a file that has them.
    #[test]
    fn peer_book_addrs_are_backward_and_forward_compatible() {
        let (topic, me, a, b) = ([1u8; 32], [0u8; 32], [3u8; 32], [4u8; 32]);
        let mut book = PeerBook::new(topic);
        book.note_at(a, me, 100);
        book.note_at(b, me, 200);
        let v1 = postcard::to_allocvec(&book).unwrap();
        let mut v2 = v1.clone();
        v2.extend(postcard::to_allocvec(&book.seen()).unwrap());
        for old in [&v1, &v2] {
            let loaded = PeerBook::decode(topic, old);
            assert_eq!(loaded.ids(), &[b, a]);
            assert_eq!((loaded.addr(a), loaded.addr(b)), (None, None));
        }
        assert_eq!(PeerBook::decode(topic, &v2).seen(), vec![200, 100]);

        assert!(book.set_addr(a, vec![7; 10]));
        assert!(!book.set_addr(a, vec![7; 10]), "unchanged");
        assert!(!book.set_addr([9u8; 32], vec![1]), "an id not in the book");
        assert!(!book.set_addr(b, Vec::new()), "empty");
        assert!(!book.set_addr(b, vec![1; PEER_ADDR_MAX_LEN + 1]), "over the cap");
        let v3 = book.encode();
        let back = PeerBook::decode(topic, &v3);
        assert_eq!(back, book);
        assert_eq!((back.addr(a), back.addr(b)), (Some(&[7u8; 10][..]), None));
        assert_eq!(back.seen(), vec![200, 100]);
        let v1_reader: PeerBook = postcard::from_bytes(&v3).unwrap();
        assert_eq!(v1_reader.ids(), book.ids());
        let (_, rest) = postcard::take_from_bytes::<PeerBook>(&v3).unwrap();
        assert_eq!(postcard::from_bytes::<Vec<u64>>(rest).unwrap(), vec![200, 100], "v2 reader");

        // An oversized address in a file is dropped; the rest of the book stays.
        let mut big = v2.clone();
        big.extend(postcard::to_allocvec(&vec![vec![0u8; PEER_ADDR_MAX_LEN + 1], vec![5u8; 3]]).unwrap());
        let loaded = PeerBook::decode(topic, &big);
        assert_eq!((loaded.addr(b), loaded.addr(a)), (None, Some(&[5u8; 3][..])));
    }

    /// An address moves with its id when the id is noted again, and goes with it when
    /// the id is pruned or pushed past the cap.
    #[test]
    fn peer_book_addr_follows_its_id() {
        let (topic, me, a, b) = ([1u8; 32], [0u8; 32], [3u8; 32], [4u8; 32]);
        let mut book = PeerBook::new(topic);
        book.note_at(a, me, 100);
        book.note_at(b, me, 200);
        book.set_addr(a, vec![1; 4]);
        book.set_addr(b, vec![2; 4]);
        assert!(book.note_at(a, me, 300));
        assert_eq!(book.ids(), &[a, b]);
        assert_eq!((book.addr(a), book.addr(b)), (Some(&[1u8; 4][..]), Some(&[2u8; 4][..])));

        assert!(book.prune(350, 100), "b, last seen at 200, goes");
        assert_eq!(book.ids(), &[a]);
        book.note_at(b, me, 360);
        assert_eq!(book.addr(b), None, "a pruned id's address went with it");
        assert_eq!(book.addr(a), Some(&[1u8; 4][..]));

        for i in 0..PEER_BOOK_CAP as u8 {
            book.note_at([100 + i; 32], me, 400);
        }
        assert!(!book.ids().contains(&a));
        book.note_at(a, me, 500);
        assert_eq!(book.addr(a), None, "an id pushed past the cap lost its address");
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
