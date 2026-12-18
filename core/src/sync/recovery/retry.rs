//! Pure text-recovery retry/sweep queue, direct-Hello tracking, and lane hold
//! budget policy shared across adapters.

use std::collections::BTreeSet;

use crate::sync::{HelloCmp, SyncMsg};

use super::witness::hello_names_any;
use super::RecoveryState;

/// How long a batched recovery lane may keep the board lock before handing
/// remaining work back so foreground reads wait at most roughly this long.
pub const LANE_HOLD_BUDGET_MS: u64 = 250;

/// Maximum number of text paths retried in a single sweep/retry batch.
pub const RETRY_BATCH_SIZE: usize = 8;

/// Whether a lane lock hold starting at `started_ms` has reached
/// [`LANE_HOLD_BUDGET_MS`] at `now_ms`.
pub fn lane_hold_exceeded(started_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(started_ms) >= LANE_HOLD_BUDGET_MS
}

/// Comparison result for a direct neighbor's `Hello`, preserving both the
/// filtered comparison (for anti-entropy) and whether any held path appeared
/// in the unfiltered inventory (for host catch-up gating).
pub enum DirectHello {
    /// `comparison` is against `inventory` less held paths, so one held path
    /// cannot mask that a neighbor is ahead on other paths. `inventory_blocked`
    /// is true when `inventory` names a held path, preventing premature host
    /// catch-up confirmation.
    Writer {
        comparison: Option<HelloCmp>,
        inventory: SyncMsg,
        inventory_blocked: bool,
    },
    Reader(HelloCmp),
}

/// Why a recovery retry pass is triggered. Every reason except
/// [`RetryReason::Pending`] sweeps all known text paths on the board.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetryReason {
    /// The session's first retry on startup.
    Startup,
    /// A sibling tab's recovery wake notification.
    SiblingWake,
    /// A sibling tab changed this board's trust or epoch store.
    SiblingTrust,
    /// This session acquired the compensator lease.
    Lease,
    /// Periodic idle sweep.
    IdleSweep,
    /// Short-interval tick while work is pending: retries only held paths,
    /// journal intents, and the remainder of an in-progress sweep.
    Pending,
}

impl RetryReason {
    /// Whether this trigger initiates a full sweep of the board's text paths.
    pub fn sweeps(self) -> bool {
        self != Self::Pending
    }

    /// Metric span name (`mesh:retry:<reason>`).
    pub fn metric_name(self) -> &'static str {
        match self {
            Self::Startup => "mesh:retry:startup",
            Self::SiblingWake => "mesh:retry:sibling-wake",
            Self::SiblingTrust => "mesh:retry:sibling-trust",
            Self::Lease => "mesh:retry:lease",
            Self::IdleSweep => "mesh:retry:idle-sweep",
            Self::Pending => "mesh:retry:pending",
        }
    }
}

/// Progress of an in-flight board-wide text sweep.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sweep {
    /// A sweep was requested, but directory/path listing has not yet run.
    Unlisted,
    /// Remaining paths to inspect across subsequent retry batches.
    Left(BTreeSet<String>),
}

/// Pure retry, sweep, compensator-wake, and fairness-cursor queue for the
/// recovery lane.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetryQueue {
    retry: BTreeSet<String>,
    awaiting_compensator: BTreeSet<String>,
    cursor: Option<String>,
    sweep: Option<Sweep>,
    held_after_retry: bool,
}

impl RetryQueue {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn retry_paths(&self) -> &BTreeSet<String> {
        &self.retry
    }

    pub fn awaiting_compensator_paths(&self) -> &BTreeSet<String> {
        &self.awaiting_compensator
    }

    pub fn cursor(&self) -> Option<&str> {
        self.cursor.as_deref()
    }

    pub fn sweep(&self) -> Option<&Sweep> {
        self.sweep.as_ref()
    }

    pub fn held_after_retry(&self) -> bool {
        self.held_after_retry
    }

    pub fn is_retrying(&self, path: &str) -> bool {
        self.retry.contains(path)
    }

    /// Record `path` as needing retry. Returns `true` if newly inserted.
    pub fn mark_retry(&mut self, path: impl Into<String>) -> bool {
        self.retry.insert(path.into())
    }

    /// Record `path` as held awaiting a compensator lease holder.
    ///
    /// Returns `true` the first time `path` enters `awaiting_compensator` so
    /// callers wake sibling tabs at most once per held episode.
    pub fn mark_awaiting_compensator(&mut self, path: impl Into<String>) -> bool {
        let path = path.into();
        self.retry.insert(path.clone());
        self.awaiting_compensator.insert(path)
    }

    /// Clear retry and awaiting-compensator holds for `path` after a clean or
    /// committed pass.
    pub fn clear_path(&mut self, path: &str) {
        self.retry.remove(path);
        self.awaiting_compensator.remove(path);
    }

    /// Whether the queue has pending work beyond the periodic idle sweep.
    pub fn is_pending(&self, catch_up_held: bool) -> bool {
        !self.retry.is_empty()
            || !self.awaiting_compensator.is_empty()
            || self.sweep.is_some()
            || self.held_after_retry
            || catch_up_held
    }

    /// Begin a retry pass for `reason`. Returns `true` if the caller should
    /// list/discover text paths to seed the sweep.
    pub fn begin_retry(&mut self, reason: RetryReason) -> bool {
        if reason.sweeps() {
            self.sweep = Some(Sweep::Unlisted);
        }
        matches!(self.sweep, Some(Sweep::Unlisted))
    }

    /// Populate the active sweep with discovered + cached text paths.
    pub fn seed_sweep(&mut self, paths: BTreeSet<String>) {
        self.sweep = Some(Sweep::Left(paths));
    }

    /// Build the union of locally queued retry paths and journaled text intents.
    pub fn blocked_with_intents(&self, state: &RecoveryState) -> BTreeSet<String> {
        let mut blocked = self.retry.clone();
        blocked.extend(state.text_intents().keys().cloned());
        blocked
    }

    /// Select up to `max_batch` paths to attempt in this retry pass, rotating
    /// past `cursor` for fairness across large boards.
    pub fn next_batch(&self, blocked: &BTreeSet<String>, max_batch: usize) -> Vec<String> {
        let mut paths = blocked.clone();
        if let Some(Sweep::Left(left)) = &self.sweep {
            paths.extend(left.iter().cloned());
        }
        let after = |p: &&String| self.cursor.as_ref().is_none_or(|c| *p > c);
        paths
            .iter()
            .filter(after)
            .chain(paths.iter().filter(|p| !after(p)))
            .take(max_batch)
            .cloned()
            .collect()
    }

    /// Advance the fairness cursor and remove `path` from any active sweep.
    pub fn note_attempted(&mut self, path: &str) {
        self.cursor = Some(path.to_owned());
        if let Some(Sweep::Left(left)) = &mut self.sweep {
            left.remove(path);
        }
    }

    /// Complete the active sweep if no paths remain.
    pub fn finish_sweep_if_empty(&mut self) {
        if matches!(&self.sweep, Some(Sweep::Left(left)) if left.is_empty()) {
            self.sweep = None;
        }
    }

    /// Record whether the completed retry pass left any path held.
    pub fn note_retry_outcome(&mut self, any_held: bool) {
        self.held_after_retry = any_held;
    }

    /// Record that the retry pass failed before confirming held paths, keeping
    /// pending ticks active so recovery retries on the next tick.
    pub fn note_retry_failed(&mut self) {
        self.held_after_retry = true;
    }

    /// Whether a batched lane hold should yield back to foreground reads.
    pub fn should_yield_lane(started_ms: u64, now_ms: u64, app_read_waiting: bool) -> bool {
        lane_hold_exceeded(started_ms, now_ms) || app_read_waiting
    }

    /// Whether host catch-up remains held by `remaining` blocked paths.
    pub fn catch_up_held_by(
        inventory: Option<&SyncMsg>,
        remaining: &BTreeSet<String>,
    ) -> bool {
        match inventory {
            Some(inv) => hello_names_any(inv, remaining),
            None => !remaining.is_empty(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::Syncer;

    #[test]
    fn retry_reason_sweeps_and_metrics() {
        for reason in [
            RetryReason::Startup,
            RetryReason::SiblingWake,
            RetryReason::SiblingTrust,
            RetryReason::Lease,
            RetryReason::IdleSweep,
        ] {
            assert!(reason.sweeps());
            assert!(reason.metric_name().starts_with("mesh:retry:"));
        }
        assert!(!RetryReason::Pending.sweeps());
        assert_eq!(RetryReason::Pending.metric_name(), "mesh:retry:pending");
    }

    #[test]
    fn lane_hold_budget_and_yield_policy() {
        assert!(!lane_hold_exceeded(1_000, 1_249));
        assert!(lane_hold_exceeded(1_000, 1_250));
        assert!(lane_hold_exceeded(1_000, 1_500));
        // Clock skew / backwards jump must not underflow or prematurely yield.
        assert!(!lane_hold_exceeded(1_000, 900));

        assert!(!RetryQueue::should_yield_lane(1_000, 1_100, false));
        assert!(RetryQueue::should_yield_lane(1_000, 1_100, true));
        assert!(RetryQueue::should_yield_lane(1_000, 1_250, false));
    }

    #[test]
    fn sweep_batching_and_cursor_wraparound_are_fair() {
        let mut queue = RetryQueue::new();
        assert!(!queue.is_pending(false));
        assert!(queue.begin_retry(RetryReason::IdleSweep));
        assert!(queue.is_pending(false));

        let paths: BTreeSet<String> = (0..10).map(|i| format!("p{i:02}.md")).collect();
        queue.seed_sweep(paths);

        let empty = BTreeSet::new();
        let batch1 = queue.next_batch(&empty, RETRY_BATCH_SIZE);
        assert_eq!(batch1.len(), RETRY_BATCH_SIZE);
        assert_eq!(batch1[0], "p00.md");
        assert_eq!(batch1[7], "p07.md");
        for path in &batch1 {
            queue.note_attempted(path);
        }
        queue.finish_sweep_if_empty();
        assert!(queue.sweep().is_some());

        // Pending tick does not re-list, and continues the remaining 2 paths past cursor `p07.md`.
        assert!(!queue.begin_retry(RetryReason::Pending));
        let mut blocked = BTreeSet::new();
        blocked.insert("p01.md".into());
        let batch2 = queue.next_batch(&blocked, RETRY_BATCH_SIZE);
        assert_eq!(batch2, vec!["p08.md", "p09.md", "p01.md"]);
        for path in &batch2 {
            queue.note_attempted(path);
        }
        queue.finish_sweep_if_empty();
        assert!(queue.sweep().is_none());
    }

    #[test]
    fn awaiting_compensator_wakes_once_and_clears_on_release() {
        let mut queue = RetryQueue::new();
        assert!(queue.mark_awaiting_compensator("card.md"));
        assert!(!queue.mark_awaiting_compensator("card.md"));
        assert!(queue.is_retrying("card.md"));
        assert!(queue.is_pending(false));

        queue.clear_path("card.md");
        assert!(!queue.is_retrying("card.md"));
        assert!(!queue.is_pending(false));

        queue.note_retry_failed();
        assert!(queue.is_pending(false));
        queue.note_retry_outcome(false);
        assert!(!queue.is_pending(false));
        assert!(queue.is_pending(true));
    }

    #[test]
    fn catch_up_held_only_by_named_paths() {
        let mut syncer = Syncer::new("host");
        syncer.local_text("a.md", "hello").unwrap();
        let hello = syncer.hello();

        let mut remaining = BTreeSet::new();
        remaining.insert("b.md".into());
        assert!(!RetryQueue::catch_up_held_by(Some(&hello), &remaining));
        assert!(RetryQueue::catch_up_held_by(None, &remaining));

        remaining.insert("a.md".into());
        assert!(RetryQueue::catch_up_held_by(Some(&hello), &remaining));
    }
}
