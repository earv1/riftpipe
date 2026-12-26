//! Anti-entropy scheduling for the gossip mesh (Trickle-style, RFC 6206 flavour):
//! when to send our `Hello` digest to direct neighbors, and when a round must go
//! to the whole swarm instead. Pure — callers pass ms `now`, the Syncer
//! `generation`, the current neighbor ids, and feed back what they hear. No I/O,
//! no clock, deterministic given the seed.

use crate::sync::outqueue::Scope;
use crate::sync::HelloCmp;

pub const AE_IMIN_MS: u64 = 2_000;
pub const AE_IMAX_MS: u64 = 128_000;
pub const AE_QUIET_MS: u64 = 1_500;
pub const AE_MAX_DEFER_MS: u64 = 10_000;
pub const AE_MIN_GAP_MS: u64 = 1_000;
pub const AE_INCONSISTENT_GAP_MIN_MS: u64 = 8_000;
/// Minimum gap between loss-triggered resets (doubling up to `AE_IMAX_MS` while
/// losses keep coming): a peer under sustained loss must not answer every
/// `Lagged` with a Hello, each of which draws diffs from every neighbor ahead.
pub const AE_LOSS_GAP_MIN_MS: u64 = 8_000;
/// Minimum gap before re-acknowledging a consistent `Hello` from an already-confirmed
/// neighbor (or a relayed consistent `Hello`), doubling up to `AE_IMAX_MS`. Prevents
/// false re-ACKs from in-flight Hellos while ensuring a peer whose previous
/// `Scope::Neighbors` ACK was lost or dropped on a lazy edge gets a `Scope::Swarm` ACK.
pub const AE_REACK_GAP_MIN_MS: u64 = 4_000;
/// How often drivers call `poll`.
pub const AE_TICK_MS: u64 = 250;
/// After this many rounds that an unconfirmed neighbor left unanswered, the next
/// round goes swarm-wide. A Hello that shows the neighbor AHEAD of us does not
/// count as an answer: our own Hello should have drawn what we lack, so it (or
/// the reply) got lost (see also [`AE_AHEAD_MAX_MS`]). iroh-gossip delivers a
/// neighbors-only message to plumtree-EAGER peers only, and an edge whose ends hold
/// each other lazy (after a silent connection swap, for one) carries none in either
/// direction; a swarm message still crosses it, relayed or by `IHave` → `Graft`.
pub const AE_ESCALATE_AFTER: u32 = 2;
/// While a neighbor's last direct Hello showed it AHEAD of us and nothing new has
/// reached us since, every round goes swarm-wide and the backoff stays at or below
/// this. That neighbor may hold us lazy, so only a swarm Hello reaches it, and it
/// is the one peer known to hold what we lack: waiting out every third round at a
/// backoff growing to [`AE_IMAX_MS`] leaves us behind for minutes under loss.
pub const AE_AHEAD_MAX_MS: u64 = 8_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AeStats {
    pub sent: u64,
    pub skipped: u64,
    pub resets: u64,
    pub losses: u64,
    /// Rounds sent swarm-wide (see [`AE_ESCALATE_AFTER`]).
    pub escalated: u64,
}

pub struct AntiEntropy {
    interval: u64,
    next_at: u64,
    last_sent: Option<u64>,
    generation: u64,
    changed: bool,
    /// A neighbor just became confirmed: send it one Hello so it can confirm us
    /// too (it only does on a Hello from us), else it keeps probing us.
    ack: bool,
    /// When set alongside `ack`, the ACK round must go `Scope::Swarm` (e.g. a
    /// repeat consistent Hello showed our previous `Scope::Neighbors` ACK did not
    /// reach the peer across a lazy edge or loss).
    ack_swarm: bool,
    activity_first: Option<u64>,
    activity_last: u64,
    confirmed: std::collections::HashSet<[u8; 32]>,
    /// Per unconfirmed neighbor: our rounds since it last answered (a Hello from it
    /// that doesn't show it ahead of us).
    unanswered: std::collections::HashMap<[u8; 32], u32>,
    /// Neighbors whose last direct Hello showed them ahead of us, since our state
    /// last changed (see [`AE_AHEAD_MAX_MS`]).
    ahead: std::collections::HashSet<[u8; 32]>,
    inc_gap: u64,
    last_inc_reset: Option<u64>,
    loss_gap: u64,
    last_loss_reset: Option<u64>,
    reack_seen: std::collections::HashSet<[u8; 32]>,
    reack_gap: u64,
    last_reack: Option<u64>,
    rng: u64,
    stats: AeStats,
}

impl AntiEntropy {
    pub fn new(now: u64, seed: u64) -> Self {
        let rng = if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed };
        let mut ae = AntiEntropy {
            interval: AE_IMIN_MS,
            next_at: now,
            last_sent: None,
            generation: 0,
            changed: true,
            ack: false,
            ack_swarm: false,
            activity_first: None,
            activity_last: now,
            confirmed: std::collections::HashSet::new(),
            unanswered: std::collections::HashMap::new(),
            ahead: std::collections::HashSet::new(),
            inc_gap: AE_INCONSISTENT_GAP_MIN_MS,
            last_inc_reset: None,
            loss_gap: AE_LOSS_GAP_MIN_MS,
            last_loss_reset: None,
            reack_seen: std::collections::HashSet::new(),
            reack_gap: AE_REACK_GAP_MIN_MS,
            last_reack: None,
            rng,
            stats: AeStats::default(),
        };
        ae.next_at = now + ae.rand_in(AE_IMIN_MS / 2, AE_IMIN_MS);
        ae
    }

    /// xorshift64*.
    fn next_u64(&mut self) -> u64 {
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn rand_in(&mut self, lo: u64, hi: u64) -> u64 {
        if hi <= lo {
            lo
        } else {
            lo + self.next_u64() % (hi - lo)
        }
    }

    fn schedule_next(&mut self, now: u64) {
        let cap = if self.ahead.is_empty() { AE_IMAX_MS } else { AE_AHEAD_MAX_MS };
        let i = self.interval.min(cap);
        self.next_at = now + self.rand_in(i / 2, i);
        self.interval = (i * 2).min(cap);
    }

    fn reset(&mut self, now: u64) {
        self.interval = AE_IMIN_MS;
        let at = now + self.rand_in(AE_IMIN_MS / 4, AE_IMIN_MS / 2);
        self.next_at = self.next_at.min(at);
        self.stats.resets += 1;
    }

    pub fn on_sent(&mut self, now: u64) {
        self.last_sent = Some(now);
        self.changed = false;
        self.ack = false;
        self.ack_swarm = false;
        self.reack_seen.clear();
        self.stats.sent += 1;
        self.schedule_next(now);
    }

    /// A neighbor came up and the driver just sent it the NeighborUp Hello: count
    /// that Hello as this round, and probe again soon — the backoff restarts at
    /// [`AE_IMIN_MS`] (rounds at 1–2 s, 2–4 s, 4–8 s, …) until the neighbor
    /// confirms us. Otherwise a lost catch-up waits out an idle mesh's interval
    /// (up to [`AE_IMAX_MS`]).
    pub fn on_neighbor_up(&mut self, now: u64, peer: [u8; 32]) {
        self.confirmed.remove(&peer);
        self.unanswered.remove(&peer);
        self.reack_seen.remove(&peer);
        self.reack_gap = AE_REACK_GAP_MIN_MS;
        self.last_reack = None;
        self.interval = AE_IMIN_MS;
        self.on_sent(now);
    }

    pub fn on_loss(&mut self, now: u64) {
        self.confirmed.clear();
        self.reack_seen.clear();
        self.changed = true;
        self.stats.losses += 1;
        // `changed` alone makes the next scheduled round go out; the immediate
        // reset is rate-limited, backing off while losses keep coming and
        // starting over after a loss-free stretch.
        if self.last_loss_reset.is_none_or(|t| now >= t + self.loss_gap) {
            if let Some(t) = self.last_loss_reset {
                self.loss_gap = if now < t + 2 * self.loss_gap {
                    (self.loss_gap * 2).min(AE_IMAX_MS)
                } else {
                    AE_LOSS_GAP_MIN_MS
                };
            }
            self.last_loss_reset = Some(now);
            self.reset(now);
        }
    }

    fn maybe_reack(&mut self, now: u64) {
        if self.last_sent.is_some_and(|t| now < t + AE_REACK_GAP_MIN_MS) {
            return;
        }
        if self.last_reack.is_some_and(|t| now < t + self.reack_gap) {
            return;
        }
        if self.last_reack.is_some() {
            self.reack_gap = (self.reack_gap * 2).min(AE_IMAX_MS);
        }
        self.last_reack = Some(now);
        self.ack = true;
        self.ack_swarm = true;
        if self.activity_first.is_none() {
            let at = now + self.rand_in(AE_IMIN_MS / 4, AE_IMIN_MS / 2);
            self.next_at = self.next_at.min(at);
        }
    }

    /// A consistent `Hello` arrived relayed (`direct == false`, i.e. broadcast
    /// `Scope::Swarm`). Peers only escalate `Hello` to `Scope::Swarm` when an
    /// unconfirmed neighbor remains; if we already confirmed that peer earlier
    /// (before the edge went lazy) and went silent, a rate-limited `Scope::Swarm`
    /// ACK lets it confirm us too.
    pub fn on_relayed_hello(&mut self, now: u64, cmp: HelloCmp) {
        if cmp.consistent() {
            self.maybe_reack(now);
        }
    }

    /// A Hello that came straight from neighbor `from` (not relayed: a relayed one
    /// names the relayer, not its sender), and how it compares to our state.
    pub fn on_hello(&mut self, now: u64, from: [u8; 32], cmp: HelloCmp) {
        if cmp.they_ahead {
            // Newly ahead: pull a round scheduled further out than the cap in.
            if self.ahead.insert(from) && self.next_at > now + AE_AHEAD_MAX_MS {
                self.interval = self.interval.min(AE_AHEAD_MAX_MS);
                self.schedule_next(now);
            }
        } else {
            self.unanswered.remove(&from);
            self.ahead.remove(&from);
        }
        if cmp.consistent() {
            // Unconfirmed → confirmed: one Hello back. On the other side we are
            // then already confirmed, so the exchange ends there. Set `ack` even
            // while `activity_first` is active: `on_sent` (e.g. from `on_neighbor_up`)
            // may already have cleared `changed`, and without `ack` the round the
            // activity timer schedules would be skipped once `activity_first` clears.
            if self.confirmed.insert(from) {
                self.ack = true;
                if self.activity_first.is_none() {
                    let at = now + self.rand_in(AE_IMIN_MS / 4, AE_IMIN_MS / 2);
                    self.next_at = self.next_at.min(at);
                }
            } else if self.last_sent.is_none_or(|t| now >= t + AE_REACK_GAP_MIN_MS)
                && !self.reack_seen.insert(from)
            {
                // Already-confirmed neighbor keeps sending consistent Hellos:
                // a single one can be its own ACK back to us (or a probe for
                // another neighbor), so wait for a second repeat before
                // re-ACKing swarm-wide (rate-limited).
                self.maybe_reack(now);
            }
            return;
        }
        self.confirmed.remove(&from);
        self.reack_seen.remove(&from);
        // While our own state is still changing, the quiet / max-defer timer in
        // `poll` already schedules the next round; resetting here too would make
        // two editing neighbors (whose Hellos always mismatch while edits are in
        // flight) answer each other's Hellos at the 1 s floor.
        if self.activity_first.is_some() {
            return;
        }
        if self.last_inc_reset.is_none_or(|t| now >= t + self.inc_gap) {
            if self.last_inc_reset.is_some() {
                self.inc_gap = (self.inc_gap * 2).min(AE_IMAX_MS);
            }
            self.last_inc_reset = Some(now);
            self.reset(now);
        }
    }

    /// Whether to send a Hello now, and to whom: `Some(Scope::Neighbors)` for a
    /// normal round, `Some(Scope::Swarm)` once an unconfirmed neighbor left
    /// [`AE_ESCALATE_AFTER`] rounds unanswered or one is ahead of us
    /// ([`AE_AHEAD_MAX_MS`]).
    pub fn poll(&mut self, now: u64, generation: u64, neighbors: &[[u8; 32]]) -> Option<Scope> {
        self.confirmed.retain(|n| neighbors.contains(n));
        self.unanswered.retain(|n, _| neighbors.contains(n));
        self.ahead.retain(|n| neighbors.contains(n));
        self.reack_seen.retain(|n| neighbors.contains(n));
        if generation != self.generation {
            self.generation = generation;
            self.changed = true;
            self.confirmed.clear();
            self.reack_seen.clear();
            // Something reached us: a neighbor that was ahead may no longer be (its
            // next Hello says), so its rounds stop forcing swarm scope.
            self.ahead.clear();
            // A fresh change restarts the mismatch backoff at its minimum gap, but
            // the gap still runs from the last mismatch reset (not from now).
            self.inc_gap = AE_INCONSISTENT_GAP_MIN_MS;
            self.reack_gap = AE_REACK_GAP_MIN_MS;
            self.last_reack = None;
            self.ack_swarm = false;
            self.activity_first.get_or_insert(now);
            self.activity_last = now;
        }
        if let Some(first) = self.activity_first {
            if now >= self.activity_last + AE_QUIET_MS || now >= first + AE_MAX_DEFER_MS {
                self.activity_first = None;
                self.reset(now);
            }
        }
        if now < self.next_at {
            return None;
        }
        if self.last_sent.is_some_and(|t| now < t + AE_MIN_GAP_MS) {
            return None;
        }
        if neighbors.is_empty()
            || (!self.changed && !self.ack && neighbors.iter().all(|n| self.confirmed.contains(n)))
        {
            self.schedule_next(now);
            self.stats.skipped += 1;
            return None;
        }
        let escalate = self.ack_swarm
            || neighbors.iter().any(|n| {
                !self.confirmed.contains(n)
                    && (self.ahead.contains(n) || self.unanswered.get(n).copied().unwrap_or(0) >= AE_ESCALATE_AFTER)
            });
        for n in neighbors {
            if escalate || self.confirmed.contains(n) {
                self.unanswered.remove(n);
            } else {
                *self.unanswered.entry(*n).or_insert(0) += 1;
            }
        }
        self.on_sent(now);
        if escalate {
            self.stats.escalated += 1;
            Some(Scope::Swarm)
        } else {
            Some(Scope::Neighbors)
        }
    }

    pub fn stats(&self) -> AeStats {
        self.stats
    }

    pub fn interval_ms(&self) -> u64 {
        self.interval
    }

    pub fn is_confirmed(&self, peer: &[u8; 32]) -> bool {
        self.confirmed.contains(peer)
    }

    pub fn all_confirmed(&self, neighbors: &[[u8; 32]]) -> bool {
        neighbors.iter().all(|n| self.confirmed.contains(n))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const N1: [u8; 32] = [1; 32];

    /// A Hello's comparison: consistent, or the neighbor behind us (it asks; our
    /// reply goes out). See `they_ahead` for a neighbor ahead of us.
    fn cmp(consistent: bool) -> HelloCmp {
        HelloCmp { we_ahead: !consistent, they_ahead: false }
    }
    fn they_ahead() -> HelloCmp {
        HelloCmp { we_ahead: false, they_ahead: true }
    }
    const N2: [u8; 32] = [2; 32];

    /// Poll every `AE_TICK_MS` from `start` to `end` (exclusive), recording the
    /// times `poll` returns true. `step` is called each tick with the current
    /// `now` BEFORE polling, so a test can drive generation/hello changes.
    fn drive(
        ae: &mut AntiEntropy,
        start: u64,
        end: u64,
        neighbors: &[[u8; 32]],
        mut generation: u64,
        mut step: impl FnMut(u64, &mut u64),
    ) -> Vec<u64> {
        let mut sends = Vec::new();
        let mut now = start;
        while now < end {
            step(now, &mut generation);
            if ae.poll(now, generation, neighbors).is_some() {
                sends.push(now);
            }
            now += AE_TICK_MS;
        }
        sends
    }

    fn assert_min_gap(sends: &[u64]) {
        for w in sends.windows(2) {
            assert!(
                w[1] - w[0] >= AE_MIN_GAP_MS,
                "sends too close together: {} then {}",
                w[0],
                w[1]
            );
        }
    }

    #[test]
    fn first_hello_goes_out_within_imin() {
        let mut ae = AntiEntropy::new(0, 7);
        let sends = drive(&mut ae, 0, 600_000, &[N1], 0, |_, _| {});
        assert_min_gap(&sends);
        assert!(!sends.is_empty());
        assert!(sends[0] <= AE_IMIN_MS, "first send at {}", sends[0]);
    }

    /// The scopes of the rounds `poll` starts between `start` and `end`.
    fn scopes(ae: &mut AntiEntropy, start: u64, end: u64, neighbors: &[[u8; 32]]) -> Vec<Scope> {
        let mut out = Vec::new();
        let mut now = start;
        while now < end {
            out.extend(ae.poll(now, 0, neighbors));
            now += AE_TICK_MS;
        }
        out
    }

    /// A neighbor that never answers gets every third round swarm-wide.
    #[test]
    fn unanswered_neighbor_escalates_every_third_round() {
        let mut ae = AntiEntropy::new(0, 7);
        let got = scopes(&mut ae, 0, 600_000, &[N1]);
        assert!(got.len() >= 6, "rounds: {got:?}");
        for (i, s) in got.iter().enumerate() {
            let want = if i % 3 == 2 { Scope::Swarm } else { Scope::Neighbors };
            assert_eq!(*s, want, "round {i} of {got:?}");
        }
        assert_eq!(ae.stats().escalated as usize, got.len() / 3);
    }

    /// A neighbor whose Hellos we hear (consistent or not) never draws a swarm round.
    #[test]
    fn answered_neighbor_never_escalates() {
        let mut ae = AntiEntropy::new(0, 7);
        let mut now = 0;
        let mut rounds = Vec::new();
        while now < 600_000 {
            if let Some(s) = ae.poll(now, 0, &[N1, N2]) {
                rounds.push(s);
                // N1 answers every round, mismatched; N2 confirms us once.
                ae.on_hello(now, N1, cmp(false));
                if rounds.len() == 1 {
                    ae.on_hello(now, N2, cmp(true));
                }
            }
            now += AE_TICK_MS;
        }
        assert!(rounds.len() >= 3, "rounds: {rounds:?}");
        assert!(rounds.iter().all(|s| *s == Scope::Neighbors), "{rounds:?}");
    }

    /// A neighbor whose Hellos keep showing it ahead of us never got our Hello (or
    /// its reply got lost): from an idle backoff, every round goes swarm-wide at most
    /// `AE_AHEAD_MAX_MS` apart. Once something reaches us, only the unanswered count
    /// escalates (every third round); once it confirms us, the rounds stop.
    #[test]
    fn neighbor_that_stays_ahead_escalates() {
        let mut ae = AntiEntropy::new(0, 7);
        let first = drive(&mut ae, 0, AE_IMIN_MS + AE_TICK_MS, &[N1], 0, |_, _| {});
        let t0 = *first.last().unwrap();
        ae.on_hello(t0, N1, cmp(true));
        drive(&mut ae, t0 + AE_TICK_MS, 600_000, &[N1], 0, |_, _| {});
        assert!(ae.interval_ms() > AE_AHEAD_MAX_MS, "idle backoff: {}", ae.interval_ms());

        // The neighbor is ahead, and stays ahead after each of our rounds.
        let mut now = 600_000;
        ae.on_hello(now, N1, they_ahead());
        let mut ahead = Vec::new();
        while now < 900_000 {
            if let Some(s) = ae.poll(now, 0, &[N1]) {
                ahead.push((now, s));
                ae.on_hello(now, N1, they_ahead());
            }
            now += AE_TICK_MS;
        }
        assert!(ahead.len() >= 30, "rounds: {ahead:?}");
        assert!(ahead[0].0 <= 600_000 + AE_AHEAD_MAX_MS, "first round at {}", ahead[0].0);
        assert!(ahead.iter().all(|(_, s)| *s == Scope::Swarm), "{ahead:?}");
        let times: Vec<u64> = ahead.iter().map(|(t, _)| *t).collect();
        assert_min_gap(&times);
        assert!(times.windows(2).all(|w| w[1] - w[0] <= AE_AHEAD_MAX_MS), "{times:?}");

        // Our state changed (its reply reached us), the neighbor stays silent.
        let mut later = Vec::new();
        while now < 1_000_000 {
            if let Some(s) = ae.poll(now, 1, &[N1]) {
                later.push(s);
            }
            now += AE_TICK_MS;
        }
        assert!(later.len() >= 6, "rounds: {later:?}");
        for (i, s) in later.iter().enumerate() {
            let want = if i % 3 == 2 { Scope::Swarm } else { Scope::Neighbors };
            assert_eq!(*s, want, "round {i} of {later:?}");
        }

        // It confirms us: one Hello back, then silence.
        ae.on_hello(now, N1, cmp(true));
        let sends = drive(&mut ae, now, now + 600_000, &[N1], 1, |_, _| {});
        assert!(sends.len() <= 1, "{sends:?}");
    }

    /// After an idle backoff to `AE_IMAX_MS`, a NeighborUp restarts the rounds at
    /// `AE_IMIN_MS` until the new neighbor confirms us.
    #[test]
    fn neighbor_up_restarts_fast_rounds() {
        let mut ae = AntiEntropy::new(0, 7);
        let mut now = 0;
        while now < 600_000 {
            if ae.poll(now, 0, &[N1]).is_some() {
                ae.on_hello(now, N1, cmp(true));
            }
            now += AE_TICK_MS;
        }
        assert_eq!(ae.interval_ms(), AE_IMAX_MS, "idle and confirmed: backed off");
        let up = now;
        ae.on_neighbor_up(up, N2);
        let mut rounds = Vec::new();
        while now < up + 20_000 {
            if ae.poll(now, 0, &[N1, N2]).is_some() {
                rounds.push(now - up);
            }
            now += AE_TICK_MS;
        }
        assert!(rounds.len() >= 3, "fast rounds after NeighborUp: {rounds:?}");
        assert!(rounds[0] <= AE_IMIN_MS && rounds[2] <= 7 * AE_IMIN_MS, "{rounds:?}");
    }

    #[test]
    fn unconfirmed_neighbor_backs_off_to_imax() {
        let mut ae = AntiEntropy::new(0, 7);
        let sends = drive(&mut ae, 0, 600_000, &[N1], 0, |_, _| {});
        assert_min_gap(&sends);
        assert!(sends.len() <= 20, "too many sends: {}", sends.len());
        for w in sends.windows(2).rev().take(3) {
            let gap = w[1] - w[0];
            assert!(
                (AE_IMAX_MS / 2..=AE_IMAX_MS + AE_TICK_MS).contains(&gap),
                "gap {gap} not near AE_IMAX_MS"
            );
        }
    }

    #[test]
    fn confirmed_idle_is_silent() {
        let mut ae = AntiEntropy::new(0, 7);
        let first = drive(&mut ae, 0, AE_IMIN_MS + AE_TICK_MS, &[N1], 0, |_, _| {});
        assert_min_gap(&first);
        let t0 = *first.last().expect("a first send happened");
        ae.on_hello(t0, N1, cmp(true));
        let sends = drive(&mut ae, t0 + AE_TICK_MS, t0 + 600_000, &[N1], 0, |_, _| {});
        assert_min_gap(&sends);
        assert_eq!(sends.len(), 1, "one Hello back to the newly confirmed neighbor, then silence: {sends:?}");
        assert!(sends[0] <= t0 + AE_IMIN_MS / 2 + AE_MIN_GAP_MS + AE_TICK_MS);
        ae.on_hello(t0 + 600_000, N1, cmp(true));
        let later = drive(&mut ae, t0 + 600_000, t0 + 1_200_000, &[N1], 0, |_, _| {});
        assert!(later.is_empty(), "an already-confirmed neighbor's Hello needs no answer: {later:?}");
        assert!(ae.stats().skipped > 0);
    }

    /// One-sided confirmation: B's first Hello reaches A before A caught up (a
    /// mismatch), then A catches up (its generation moves) and sends a Hello B
    /// finds consistent. B — with nothing changed — would skip, leaving A
    /// unconfirmed about B and probing forever; B's one Hello back ends it.
    #[test]
    fn one_sided_confirmation_is_answered_then_silent() {
        let (na, nb) = ([0xA; 32], [0xB; 32]);
        let mut a = AntiEntropy::new(0, 3);
        let mut b = AntiEntropy::new(0, 4);
        let (mut sa, mut sb) = (Vec::new(), Vec::new());
        let (mut a_gen, mut caught_up) = (0u64, false);
        let mut now = 0;
        while now < 900_000 {
            if !caught_up && !sb.is_empty() && now >= sb[0] + 20_000 {
                a_gen += 1; // A applies the write B's Hello told it about
                caught_up = true;
            }
            if a.poll(now, a_gen, &[nb]).is_some() {
                sa.push(now);
                b.on_hello(now, na, cmp(caught_up));
            }
            if b.poll(now, 0, &[na]).is_some() {
                sb.push(now);
                a.on_hello(now, nb, cmp(caught_up));
            }
            now += AE_TICK_MS;
        }
        assert_min_gap(&sa);
        assert_min_gap(&sb);
        assert!(caught_up);
        let late = sa.iter().chain(&sb).filter(|&&t| t >= 60_000).count();
        assert_eq!(late, 0, "still probing long after convergence: A {sa:?} B {sb:?}");
    }

    #[test]
    fn quiet_after_burst_triggers_a_round() {
        let mut ae = AntiEntropy::new(0, 7);
        let first = drive(&mut ae, 0, AE_IMIN_MS + AE_TICK_MS, &[N1], 0, |_, _| {});
        let t0 = *first.last().unwrap();
        ae.on_hello(t0, N1, cmp(true));
        drive(&mut ae, t0 + AE_TICK_MS, 600_000, &[N1], 0, |_, _| {});

        let mut sends = Vec::new();
        let mut now = 600_000u64;
        let mut generation = 0u64;
        while now < 620_000 {
            if now < 605_000 {
                generation += 1;
            }
            if ae.poll(now, generation, &[N1]).is_some() {
                sends.push(now);
            }
            now += AE_TICK_MS;
        }
        assert_min_gap(&sends);
        assert!(
            sends.iter().any(|&t| (606_250..=608_250).contains(&t)),
            "no send in the expected quiet-after-burst window: {sends:?}"
        );
    }

    #[test]
    fn continuous_activity_still_rounds_every_max_defer() {
        let mut ae = AntiEntropy::new(0, 7);
        let first = drive(&mut ae, 0, AE_IMIN_MS + AE_TICK_MS, &[N1], 0, |_, _| {});
        let t0 = *first.last().unwrap();
        ae.on_hello(t0, N1, cmp(true));

        let mut sends = Vec::new();
        let mut now = t0;
        let mut generation = 0u64;
        while now < t0 + 30_000 {
            generation += 1;
            if ae.poll(now, generation, &[N1]).is_some() {
                sends.push(now);
            }
            now += AE_TICK_MS;
        }
        assert_min_gap(&sends);
        let first_send = sends.first().copied().expect("some send during continuous activity");
        assert!(
            first_send <= t0 + AE_MAX_DEFER_MS + AE_IMIN_MS / 2 + AE_MIN_GAP_MS + 2 * AE_TICK_MS,
            "first send too late: {first_send}"
        );
        assert!(
            (2..=30).contains(&sends.len()),
            "unexpected send count: {}",
            sends.len()
        );
    }

    /// Two neighbors both editing continuously, each hearing the other's Hello
    /// as a mismatch (edits in flight): the mismatches must not reset the
    /// schedule on every Hello — activity already schedules the next round.
    #[test]
    fn sustained_editing_does_not_ping_pong() {
        let (na, nb) = ([0xA; 32], [0xB; 32]);
        let mut a = AntiEntropy::new(0, 7);
        let mut b = AntiEntropy::new(0, 8);
        // Converge and confirm each other first.
        let mut now = 0;
        while now < 60_000 {
            if a.poll(now, 0, &[nb]).is_some() {
                b.on_hello(now, na, cmp(true));
            }
            if b.poll(now, 0, &[na]).is_some() {
                a.on_hello(now, nb, cmp(true));
            }
            now += AE_TICK_MS;
        }
        let t0 = now;
        let (mut sa, mut sb) = (Vec::new(), Vec::new());
        let mut generation = 0u64;
        while now < t0 + 30_000 {
            generation += 1;
            if a.poll(now, generation, &[nb]).is_some() {
                sa.push(now);
                b.on_hello(now, na, cmp(false));
            }
            if b.poll(now, generation, &[na]).is_some() {
                sb.push(now);
                a.on_hello(now, nb, cmp(false));
            }
            now += AE_TICK_MS;
        }
        assert_min_gap(&sa);
        assert_min_gap(&sb);
        println!("30 s of sustained editing: A sent {}, B sent {}", sa.len(), sb.len());
        assert!(sa.len() <= 6 && sb.len() <= 6, "ping-pong: A {sa:?} B {sb:?}");
        assert!(!sa.is_empty() && !sb.is_empty(), "rounds still happen during activity");
    }

    #[test]
    fn inconsistent_hellos_are_rate_limited() {
        let mut ae = AntiEntropy::new(0, 7);
        let first = drive(&mut ae, 0, AE_IMIN_MS + AE_TICK_MS, &[N1], 0, |_, _| {});
        let t1 = *first.last().unwrap();
        ae.on_hello(t1, N1, cmp(true));

        let mut sends = Vec::new();
        let mut now = t1;
        let mut last_hello = t1 - 1_000;
        while now < t1 + 600_000 {
            if now >= last_hello + 1_000 {
                ae.on_hello(now, N1, cmp(false));
                last_hello = now;
            }
            if ae.poll(now, 0, &[N1]).is_some() {
                sends.push(now);
            }
            now += AE_TICK_MS;
        }
        assert_min_gap(&sends);
        let first_send = sends.first().copied().expect("some send happens");
        assert!(
            first_send <= t1 + AE_IMIN_MS / 2 + AE_TICK_MS,
            "first send too late: {first_send}"
        );
        assert!(
            (8..=60).contains(&sends.len()),
            "unexpected send count: {}",
            sends.len()
        );
    }

    #[test]
    fn no_neighbors_never_sends() {
        let mut ae = AntiEntropy::new(0, 7);
        let sends = drive(&mut ae, 0, 600_000, &[], 0, |_, _| {});
        assert!(sends.is_empty());
    }

    #[test]
    fn loss_forces_a_round_even_when_confirmed() {
        let mut ae = AntiEntropy::new(0, 7);
        let first = drive(&mut ae, 0, AE_IMIN_MS + AE_TICK_MS, &[N1], 0, |_, _| {});
        let t0 = *first.last().unwrap();
        ae.on_hello(t0, N1, cmp(true));
        ae.on_loss(t0 + AE_TICK_MS);

        let sends = drive(&mut ae, t0 + 2 * AE_TICK_MS, t0 + 600_000, &[N1], 0, |_, _| {});
        assert_min_gap(&sends);
        let first_after = sends.first().copied().expect("a send after loss");
        assert!(
            first_after <= t0 + AE_TICK_MS + AE_IMIN_MS / 2 + AE_TICK_MS,
            "send too late after loss: {first_after}"
        );
    }

    /// A loss on every tick (a peer drowning in `Lagged`) still backs off.
    #[test]
    fn sustained_loss_is_rate_limited() {
        let mut ae = AntiEntropy::new(0, 7);
        let first = drive(&mut ae, 0, AE_IMIN_MS + AE_TICK_MS, &[N1], 0, |_, _| {});
        let t0 = *first.last().unwrap();
        ae.on_hello(t0, N1, cmp(true));
        let mut sends = Vec::new();
        let mut now = t0 + AE_TICK_MS;
        while now < t0 + 600_000 {
            ae.on_loss(now);
            if ae.poll(now, 0, &[N1]).is_some() {
                sends.push(now);
            }
            now += AE_TICK_MS;
        }
        assert_min_gap(&sends);
        let first_send = sends.first().copied().expect("a loss forces a round");
        assert!(first_send <= t0 + AE_TICK_MS + AE_IMIN_MS / 2 + AE_TICK_MS, "first send too late: {first_send}");
        println!("600 s of a loss every tick: {} sends", sends.len());
        assert!(sends.len() <= 60, "loss-driven sends not rate-limited: {}", sends.len());
    }

    #[test]
    fn new_neighbor_is_unconfirmed() {
        let mut ae = AntiEntropy::new(0, 7);
        let first = drive(&mut ae, 0, AE_IMIN_MS + AE_TICK_MS, &[N1], 0, |_, _| {});
        let t0 = *first.last().unwrap();
        ae.on_hello(t0, N1, cmp(true));

        let sends = drive(
            &mut ae,
            t0 + AE_TICK_MS,
            t0 + AE_IMAX_MS + AE_TICK_MS,
            &[N1, N2],
            0,
            |_, _| {},
        );
        assert_min_gap(&sends);
        assert!(!sends.is_empty(), "a new unconfirmed neighbor must trigger a send");
    }

    #[test]
    fn same_seed_same_schedule() {
        let mut a = AntiEntropy::new(0, 42);
        let mut b = AntiEntropy::new(0, 42);
        let sa = drive(&mut a, 0, 600_000, &[N1], 0, |_, _| {});
        let sb = drive(&mut b, 0, 600_000, &[N1], 0, |_, _| {});
        assert_eq!(sa, sb);
    }

    /// Regression: if `generation` advanced (setting `activity_first`) and then
    /// `on_neighbor_up` cleared `changed` via `on_sent`, a consistent `Hello`
    /// arriving before `AE_QUIET_MS` expires must still schedule the one ACK
    /// Hello back so the neighbor can confirm us too.
    #[test]
    fn confirm_during_activity_after_neighbor_up_still_sends_ack() {
        let mut ae = AntiEntropy::new(0, 7);
        // Generation starts non-zero (e.g. host seeded files before mesh start).
        assert_eq!(ae.poll(0, 1, &[]), None);
        // Neighbor connects while activity_first is active; on_neighbor_up clears `changed`.
        ae.on_neighbor_up(100, N1);
        // Neighbor catches up quickly and confirms us before AE_QUIET_MS expires.
        ae.on_hello(500, N1, cmp(true));
        assert!(ae.is_confirmed(&N1));
        // Once quiet expires, we must send one ACK Hello back, then go silent.
        let sends = drive(&mut ae, 750, 30_000, &[N1], 1, |_, _| {});
        assert_eq!(sends.len(), 1, "must send one ACK Hello after activity quiets: {sends:?}");
    }

    /// Regression: if our initial `Scope::Neighbors` ACK is dropped on a one-way
    /// lazy edge, the already-confirmed neighbor keeps probing us with consistent
    /// Hellos. We must reply with a rate-limited `Scope::Swarm` ACK instead of
    /// staying silent forever.
    #[test]
    fn repeated_consistent_hello_reacks_swarm_wide_with_backoff() {
        let mut ae = AntiEntropy::new(0, 7);
        let first = drive(&mut ae, 0, AE_IMIN_MS + AE_TICK_MS, &[N1], 0, |_, _| {});
        let t0 = *first.last().unwrap();
        // Neighbor confirms us -> one Neighbors ACK goes out.
        ae.on_hello(t0, N1, cmp(true));
        let mut ack_at = None;
        let mut now = t0 + AE_TICK_MS;
        while now <= t0 + AE_IMIN_MS {
            if let Some(s) = ae.poll(now, 0, &[N1]) {
                assert_eq!(s, Scope::Neighbors);
                ack_at = Some(now);
                break;
            }
            now += AE_TICK_MS;
        }
        let ack_t = ack_at.expect("initial Neighbors ACK");

        // An in-flight consistent Hello arriving within AE_REACK_GAP_MIN_MS must not trigger a re-ACK.
        ae.on_hello(ack_t + 1_000, N1, cmp(true));
        assert!(drive(&mut ae, ack_t + AE_TICK_MS, ack_t + AE_REACK_GAP_MIN_MS, &[N1], 0, |_, _| {}).is_empty());

        // First probe after AE_REACK_GAP_MIN_MS could be the neighbor's own ACK: stay silent.
        let probe1_t = ack_t + AE_REACK_GAP_MIN_MS + AE_TICK_MS;
        ae.on_hello(probe1_t, N1, cmp(true));
        assert!(drive(&mut ae, probe1_t, probe1_t + AE_IMIN_MS, &[N1], 0, |_, _| {}).is_empty());

        // Neighbor still hasn't heard us and probes a second time -> Swarm ACK.
        let probe2_t = probe1_t + AE_IMIN_MS + AE_TICK_MS;
        ae.on_hello(probe2_t, N1, cmp(true));
        let mut reack = None;
        let mut t = probe2_t;
        while t <= probe2_t + AE_IMIN_MS {
            if let Some(s) = ae.poll(t, 0, &[N1]) {
                reack = Some((t, s));
                break;
            }
            t += AE_TICK_MS;
        }
        assert_eq!(reack.map(|(_, s)| s), Some(Scope::Swarm), "must re-ACK swarm-wide");
    }

    /// Regression: if both directions of an edge go lazy after we confirmed a
    /// neighbor, its escalated `Scope::Swarm` Hello arrives relayed (`direct == false`).
    /// `on_relayed_hello` must trigger a rate-limited `Scope::Swarm` ACK.
    #[test]
    fn relayed_consistent_hello_reacks_swarm_wide_when_confirmed() {
        let mut ae = AntiEntropy::new(0, 7);
        let first = drive(&mut ae, 0, AE_IMIN_MS + AE_TICK_MS, &[N1], 0, |_, _| {});
        let t0 = *first.last().unwrap();
        ae.on_hello(t0, N1, cmp(true));
        let ack_sends = drive(&mut ae, t0 + AE_TICK_MS, t0 + AE_IMIN_MS + AE_TICK_MS, &[N1], 0, |_, _| {});
        let ack_t = *ack_sends.last().expect("initial ACK");

        let probe_t = ack_t + AE_REACK_GAP_MIN_MS + AE_TICK_MS;
        ae.on_relayed_hello(probe_t, cmp(true));
        let mut reack = None;
        let mut t = probe_t;
        while t <= probe_t + AE_IMIN_MS {
            if let Some(s) = ae.poll(t, 0, &[N1]) {
                reack = Some(s);
                break;
            }
            t += AE_TICK_MS;
        }
        assert_eq!(reack, Some(Scope::Swarm), "relayed consistent Hello must draw a Swarm ACK");
    }
}
