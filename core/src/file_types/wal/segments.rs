//! Pure, sans-I/O WAL segment naming, incremental tailing cursors, and bounded
//! local retention planning (`docs/telemetry.md` §3.1, §3.4, §4).
//!
//! Platform-independent and wasm-safe: callers supply explicit `today_utc` /
//! `now_ms` and perform all disk or OPFS I/O outside `riftpipe-core`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::sync::checkpoint::ConsumerCheckpoint;
use crate::sync::confirm::SyncConfirmSnapshot;
use crate::sync::telemetry::WalTelemetryStats;

use super::{parse_lines, Frame, Replica};

/// Default maximum size in bytes per rotated daily WAL segment (256 KiB).
pub const DEFAULT_WAL_SEGMENT_MAX_BYTES: u64 = 256 * 1024;

/// Default local WAL retention cap on native peers (1 GiB).
///
/// Closed segments are kept on disk for local redundancy even after Layer 1 +
/// Layer 2 confirmation until total WAL bytes exceed this cap.
pub const DEFAULT_LOCAL_WAL_CAP_BYTES: u64 = 1024 * 1024 * 1024;

/// Default local WAL retention cap in browser OPFS (64 MiB).
pub const DEFAULT_WEB_WAL_CAP_BYTES: u64 = 64 * 1024 * 1024;

/// Parsed metadata from a daily WAL segment filename (`<YYYY-MM-DD>.wal` or
/// `<YYYY-MM-DD>.<NNNN>.wal`).
///
/// Ordering is chronological: older UTC dates sort first, and within the same
/// date legacy (`None`) sorts before segmented (`Some(0) < Some(1) < ...`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ParsedWalSegment {
    /// UTC date string in `YYYY-MM-DD` format.
    pub date_utc: String,
    /// Optional numeric segment index (`None` for `<YYYY-MM-DD>.wal`,
    /// `Some(n)` for `<YYYY-MM-DD>.<NNNN>.wal`).
    pub segment_index: Option<u32>,
}

/// Validate a `YYYY-MM-DD` UTC calendar date string without external date crates.
pub fn is_valid_utc_date(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    let Ok(year) = s[0..4].parse::<u32>() else {
        return false;
    };
    let Ok(month) = s[5..7].parse::<u32>() else {
        return false;
    };
    let Ok(day) = s[8..10].parse::<u32>() else {
        return false;
    };
    if year == 0 || !(1..=12).contains(&month) || day == 0 {
        return false;
    }
    let is_leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap => 29,
        2 => 28,
        _ => return false,
    };
    day <= max_day
}

/// Convert a Unix timestamp in milliseconds to a UTC `YYYY-MM-DD` string.
///
/// Uses Howard Hinnant's civil-from-days algorithm (pure integer math, wasm-safe).
pub fn utc_date_from_ms(now_ms: u64) -> String {
    let days = (now_ms / 86_400_000) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365; // [0, 399]
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}")
}

/// Format a daily WAL filename: `<date_utc>.<NNNN>.wal` when `segment_index` is
/// `Some(idx)`, or legacy `<date_utc>.wal` when `None`.
pub fn wal_segment_filename(date_utc: &str, segment_index: Option<u32>) -> String {
    match segment_index {
        Some(idx) => format!("{date_utc}.{idx:04}.wal"),
        None => format!("{date_utc}.wal"),
    }
}

/// Format a clean relative WAL segment path under `prefix` (e.g.
/// `metrics/<board-fp>/<device-id>/<YYYY-MM-DD>.<NNNN>.wal`).
pub fn wal_segment_path(prefix: &str, date_utc: &str, segment_index: Option<u32>) -> String {
    let fname = wal_segment_filename(date_utc, segment_index);
    let clean_prefix = prefix.trim_matches('/');
    if clean_prefix.is_empty() {
        fname
    } else {
        format!("{clean_prefix}/{fname}")
    }
}

/// Parse a WAL segment filename or relative path supporting both
/// `<YYYY-MM-DD>.wal` and `<YYYY-MM-DD>.<NNNN>.wal`.
///
/// Rejects hidden files (leading `.`), non-`.wal` files, and invalid calendar dates.
pub fn parse_wal_segment(filename_or_path: &str) -> Option<ParsedWalSegment> {
    let fname = filename_or_path.rsplit('/').next()?;
    if fname.is_empty() || fname.starts_with('.') {
        return None;
    }
    let stem = fname.strip_suffix(".wal")?;
    let (date_part, segment_index) = match stem.split_once('.') {
        Some((date, seg)) => {
            if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let idx = seg.parse::<u32>().ok()?;
            (date, Some(idx))
        }
        None => (stem, None),
    };
    if !is_valid_utc_date(date_part) {
        return None;
    }
    Some(ParsedWalSegment {
        date_utc: date_part.to_string(),
        segment_index,
    })
}

/// Parse just the UTC date (`YYYY-MM-DD`) from a WAL segment filename or path.
pub fn parse_wal_date(filename_or_path: &str) -> Option<String> {
    parse_wal_segment(filename_or_path).map(|s| s.date_utc)
}

/// Compute the combined monotonic 0-indexed `frame_seq` from per-writer
/// contiguous watermarks (matching `CommittedOffset::frame_seq`).
///
/// - Single writer with watermark `s` -> `Some(s)`.
/// - Multiple writers -> `Some(sum(s + 1) - 1)` so every new frame advances monotonically.
/// - Empty map -> `None`.
pub fn combined_frame_seq(watermarks: &BTreeMap<String, u64>) -> Option<u64> {
    if watermarks.is_empty() {
        return None;
    }
    let total: u64 = watermarks
        .values()
        .fold(0u64, |acc, &s| acc.saturating_add(s.saturating_add(1)));
    total.checked_sub(1)
}

/// Incremental tailing cursor tracking the last consumed linearized frame seq
/// per `(wal_path, writer)`.
///
/// Callers (collectors, `metrics-daemon`, materialized views) use `WalProgress`
/// over a [`Replica`] to read only newly appended frames without re-processing
/// previously consumed history.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalProgress {
    /// Clean relative WAL path -> (writer -> highest consumed 0-indexed seq).
    #[serde(default)]
    paths: BTreeMap<String, BTreeMap<String, u64>>,
}

impl WalProgress {
    pub fn new() -> Self {
        Self::default()
    }

    /// Highest consumed 0-indexed seq for `(path, writer)`, if any.
    pub fn last_seq(&self, path: &str, writer: &str) -> Option<u64> {
        self.paths.get(path).and_then(|m| m.get(writer).copied())
    }

    /// Per-writer consumed watermarks for `path`, if tracked.
    pub fn watermarks(&self, path: &str) -> Option<&BTreeMap<String, u64>> {
        self.paths.get(path)
    }

    /// Combined 0-indexed `frame_seq` consumed for `path` (matching
    /// `CommittedOffset::frame_seq`).
    pub fn frame_seq(&self, path: &str) -> Option<u64> {
        self.paths.get(path).and_then(combined_frame_seq)
    }

    /// All tracked WAL paths.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.paths.keys().map(String::as_str)
    }

    /// Advance the consumed cursor for `(path, writer)` monotonically to at least `seq`.
    pub fn advance_frame(&mut self, path: &str, writer: &str, seq: u64) {
        let entry = self.paths.entry(path.to_string()).or_default();
        entry
            .entry(writer.to_string())
            .and_modify(|cur| *cur = (*cur).max(seq))
            .or_insert(seq);
    }

    /// Return all linearized frames in `replica` for `path` not yet consumed by
    /// this cursor, preserving `replica.linearize()` order. Does not mutate the cursor.
    pub fn unconsumed_frames<'a>(&self, path: &str, replica: &'a Replica) -> Vec<&'a Frame> {
        let consumed = self.paths.get(path);
        replica
            .linearize()
            .into_iter()
            .filter(|f| {
                consumed
                    .and_then(|m| m.get(&f.writer))
                    .is_none_or(|&last| f.seq > last)
            })
            .collect()
    }

    /// Return all unconsumed linearized frames in `replica` for `path` AND advance
    /// the cursor to mark them consumed.
    pub fn drain_new_frames<'a>(&mut self, path: &str, replica: &'a Replica) -> Vec<&'a Frame> {
        let frames = self.unconsumed_frames(path, replica);
        for f in &frames {
            self.advance_frame(path, &f.writer, f.seq);
        }
        frames
    }

    /// Remove cursor state for a pruned/evicted WAL path.
    pub fn forget_path(&mut self, path: &str) -> bool {
        self.paths.remove(path).is_some()
    }
}

/// Pure inspection summary of a `.wal` segment's bytes or [`Replica`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WalSegmentInspection {
    /// Highest contiguous 0-indexed frame seq per canonical `@<writer>`.
    pub watermarks: BTreeMap<String, u64>,
    /// Combined 0-indexed `frame_seq` matching `CommittedOffset::frame_seq`.
    pub frame_seq: Option<u64>,
    /// Byte length covered by this inspection.
    pub byte_offset: u64,
    /// Number of non-empty unframed legacy lines (if any).
    pub unframed_lines: u64,
}

/// Inspect raw `.wal` file bytes into a [`WalSegmentInspection`] using
/// [`parse_lines`] and [`Replica`].
pub fn inspect_wal_bytes(bytes: &[u8]) -> WalSegmentInspection {
    let text = String::from_utf8_lossy(bytes);
    let parsed = parse_lines(&text);
    let mut replica = Replica::new();
    for frame in parsed.frames {
        replica.add(frame);
    }
    let watermarks = replica.watermarks();
    let unframed_lines = parsed.raw.len() as u64;
    let frame_seq = combined_frame_seq(&watermarks).or_else(|| {
        if unframed_lines > 0 {
            Some(unframed_lines - 1)
        } else {
            None
        }
    });
    WalSegmentInspection {
        watermarks,
        frame_seq,
        byte_offset: bytes.len() as u64,
        unframed_lines,
    }
}

/// Inspect an in-memory [`Replica`] with its known serialized byte size.
pub fn inspect_replica(replica: &Replica, byte_offset: u64) -> WalSegmentInspection {
    let watermarks = replica.watermarks();
    let frame_seq = combined_frame_seq(&watermarks);
    WalSegmentInspection {
        watermarks,
        frame_seq,
        byte_offset,
        unframed_lines: 0,
    }
}

/// Inventory entry for one local `.wal` segment used by retention planning and
/// [`wal_telemetry_stats`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WalSegmentEntry {
    /// Clean relative synced path (e.g. `metrics/<board-fp>/<device-id>/2026-12-19.0000.wal`).
    pub path: String,
    /// UTC date (`YYYY-MM-DD`).
    pub date_utc: String,
    /// Optional segment index (`None` for `<YYYY-MM-DD>.wal`).
    pub segment_index: Option<u32>,
    /// On-disk size in bytes.
    pub size_bytes: u64,
    /// Per-writer contiguous watermarks held in this segment.
    pub watermarks: BTreeMap<String, u64>,
    /// Combined 0-indexed `frame_seq` matching `CommittedOffset::frame_seq`.
    pub frame_seq: Option<u64>,
    /// Number of unframed legacy lines (0 for canonical framed segments).
    pub unframed_lines: u64,
}

impl WalSegmentEntry {
    /// Build a [`WalSegmentEntry`] from parsed filename metadata and a [`WalSegmentInspection`].
    pub fn from_inspection(
        path: impl Into<String>,
        meta: ParsedWalSegment,
        inspection: WalSegmentInspection,
    ) -> Self {
        Self {
            path: path.into(),
            date_utc: meta.date_utc,
            segment_index: meta.segment_index,
            size_bytes: inspection.byte_offset,
            watermarks: inspection.watermarks,
            frame_seq: inspection.frame_seq,
            unframed_lines: inspection.unframed_lines,
        }
    }

    /// Build a [`WalSegmentEntry`] directly from an in-memory [`Replica`].
    pub fn from_replica(
        path: impl Into<String>,
        meta: ParsedWalSegment,
        replica: &Replica,
        size_bytes: u64,
    ) -> Self {
        Self::from_inspection(path, meta, inspect_replica(replica, size_bytes))
    }
}

/// Returns `true` when Layer 1 (`SyncConfirmSnapshot`) confirms that every frame
/// in `seg` has reached at least one admitted peer with a verified prefix hash.
pub fn is_segment_layer1_confirmed(
    seg: &WalSegmentEntry,
    confirm: &SyncConfirmSnapshot,
) -> bool {
    if !seg.watermarks.is_empty() {
        seg.watermarks
            .iter()
            .all(|(writer, &seq)| confirm.is_wal_synced_to_any(&seg.path, writer, seq))
    } else if seg.unframed_lines > 0 {
        confirm.is_local_wal_synced_to_any(&seg.path, seg.unframed_lines - 1)
    } else {
        confirm.is_path_synced_to_any(&seg.path)
    }
}

/// Returns `true` when Layer 2 (`ConsumerCheckpoint`) durably covers `seg`'s
/// final `frame_seq` (and `size_bytes` when the checkpoint tracks `byte_offset`
/// or the segment has no `frame_seq`).
pub fn is_segment_layer2_confirmed(
    seg: &WalSegmentEntry,
    checkpoint: &ConsumerCheckpoint,
) -> bool {
    let Some(off) = checkpoint.get(&seg.path) else {
        return false;
    };
    let req_seq = seg.frame_seq;
    let req_bytes = if req_seq.is_none() || off.byte_offset.is_some() {
        Some(seg.size_bytes)
    } else {
        None
    };
    off.covers(req_seq, req_bytes)
}

/// Returns `true` ONLY when BOTH Layer 1 (`SyncConfirmSnapshot`) AND Layer 2
/// (`ConsumerCheckpoint`) confirm `seg`.
pub fn is_segment_confirmed(
    seg: &WalSegmentEntry,
    confirm: Option<&SyncConfirmSnapshot>,
    checkpoint: Option<&ConsumerCheckpoint>,
) -> bool {
    match (confirm, checkpoint) {
        (Some(c), Some(ckpt)) => {
            is_segment_layer1_confirmed(seg, c) && is_segment_layer2_confirmed(seg, ckpt)
        }
        _ => false,
    }
}

/// Why a segment was selected for local eviction by [`plan_wal_retention`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvictionReason {
    /// Pass 1: strictly older than `today_utc` and confirmed by both Layer 1 and Layer 2.
    ConfirmedOverCap,
    /// Pass 2 (hard-cap fallback): evicted to bring total bytes under `cap_bytes`.
    /// When `confirmed == false`, callers must increment `pruned_unconfirmed_total`.
    HardCapFallback { confirmed: bool },
}

impl EvictionReason {
    /// `true` when this segment was evicted without full Layer 1 + Layer 2 confirmation.
    pub fn is_unconfirmed(self) -> bool {
        matches!(self, Self::HardCapFallback { confirmed: false })
    }
}

/// One segment chosen for local eviction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedEviction {
    pub path: String,
    pub size_bytes: u64,
    pub reason: EvictionReason,
}

/// Deterministic local WAL retention plan produced by [`plan_wal_retention`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetentionPlan {
    pub total_bytes_before: u64,
    pub total_bytes_after: u64,
    pub unconfirmed_bytes_before: u64,
    pub unconfirmed_bytes_after: u64,
    pub evictions: Vec<PlannedEviction>,
}

/// Plan bounded local WAL segment evictions under `cap_bytes`.
///
/// Policy:
/// - Keep all local `.wal` segments for redundancy while total bytes `<= cap_bytes`.
/// - When total bytes `> cap_bytes`, evict oldest segments `(date_utc, segment_index, path)` first:
///   - **Pass 1:** segments strictly older than `today_utc` that are BOTH Layer 1 and Layer 2
///     confirmed, until total bytes `<= cap_bytes`.
///   - **Pass 2 (hard-cap fallback):** if still `> cap_bytes`, evict remaining oldest segments
///     preferring `date_utc < today_utc` first (and within `today_utc`, confirmed before
///     unconfirmed), **never** evicting `active_tip`, tagging unconfirmed evictions with
///     `EvictionReason::HardCapFallback { confirmed: false }`.
pub fn plan_wal_retention(
    segments: &[WalSegmentEntry],
    today_utc: &str,
    cap_bytes: u64,
    active_tip: Option<&str>,
    confirm: Option<&SyncConfirmSnapshot>,
    checkpoint: Option<&ConsumerCheckpoint>,
) -> RetentionPlan {
    let confirmed_flags: Vec<bool> = segments
        .iter()
        .map(|seg| is_segment_confirmed(seg, confirm, checkpoint))
        .collect();

    let total_bytes_before: u64 = segments
        .iter()
        .fold(0u64, |acc, s| acc.saturating_add(s.size_bytes));
    let unconfirmed_bytes_before: u64 = segments
        .iter()
        .zip(confirmed_flags.iter())
        .filter(|(_, &c)| !c)
        .fold(0u64, |acc, (s, _)| acc.saturating_add(s.size_bytes));

    if total_bytes_before <= cap_bytes {
        return RetentionPlan {
            total_bytes_before,
            total_bytes_after: total_bytes_before,
            unconfirmed_bytes_before,
            unconfirmed_bytes_after: unconfirmed_bytes_before,
            evictions: Vec::new(),
        };
    }

    let mut order: Vec<usize> = (0..segments.len()).collect();
    order.sort_by(|&a, &b| {
        let sa = &segments[a];
        let sb = &segments[b];
        (sa.date_utc.as_str(), sa.segment_index, sa.path.as_str()).cmp(&(
            sb.date_utc.as_str(),
            sb.segment_index,
            sb.path.as_str(),
        ))
    });

    let mut remaining = total_bytes_before;
    let mut remaining_unconfirmed = unconfirmed_bytes_before;
    let mut evicted: BTreeSet<usize> = BTreeSet::new();
    let mut evictions: Vec<PlannedEviction> = Vec::new();

    let is_active = |idx: usize| active_tip.is_some_and(|tip| tip == segments[idx].path);

    // Pass 1: strictly older than today_utc AND confirmed by both Layer 1 & Layer 2.
    for &idx in &order {
        if remaining <= cap_bytes {
            break;
        }
        if is_active(idx) {
            continue;
        }
        let seg = &segments[idx];
        if seg.date_utc.as_str() < today_utc && confirmed_flags[idx] {
            evicted.insert(idx);
            remaining = remaining.saturating_sub(seg.size_bytes);
            evictions.push(PlannedEviction {
                path: seg.path.clone(),
                size_bytes: seg.size_bytes,
                reason: EvictionReason::ConfirmedOverCap,
            });
        }
    }

    // Pass 2a: hard-cap fallback — older than today_utc (unconfirmed).
    if remaining > cap_bytes {
        for &idx in &order {
            if remaining <= cap_bytes {
                break;
            }
            if evicted.contains(&idx) || is_active(idx) {
                continue;
            }
            let seg = &segments[idx];
            if seg.date_utc.as_str() < today_utc {
                let confirmed = confirmed_flags[idx];
                evicted.insert(idx);
                remaining = remaining.saturating_sub(seg.size_bytes);
                if !confirmed {
                    remaining_unconfirmed = remaining_unconfirmed.saturating_sub(seg.size_bytes);
                }
                evictions.push(PlannedEviction {
                    path: seg.path.clone(),
                    size_bytes: seg.size_bytes,
                    reason: EvictionReason::HardCapFallback { confirmed },
                });
            }
        }
    }

    // Pass 2b: hard-cap fallback — today_utc or newer (excluding active_tip),
    // preferring confirmed segments before unconfirmed segments.
    if remaining > cap_bytes {
        for want_confirmed in [true, false] {
            for &idx in &order {
                if remaining <= cap_bytes {
                    break;
                }
                if evicted.contains(&idx) || is_active(idx) {
                    continue;
                }
                if confirmed_flags[idx] != want_confirmed {
                    continue;
                }
                let seg = &segments[idx];
                evicted.insert(idx);
                remaining = remaining.saturating_sub(seg.size_bytes);
                if !want_confirmed {
                    remaining_unconfirmed = remaining_unconfirmed.saturating_sub(seg.size_bytes);
                }
                evictions.push(PlannedEviction {
                    path: seg.path.clone(),
                    size_bytes: seg.size_bytes,
                    reason: EvictionReason::HardCapFallback {
                        confirmed: want_confirmed,
                    },
                });
            }
        }
    }

    RetentionPlan {
        total_bytes_before,
        total_bytes_after: remaining,
        unconfirmed_bytes_before,
        unconfirmed_bytes_after: remaining_unconfirmed,
        evictions,
    }
}

/// Compute [`WalTelemetryStats`] from the current segment inventory, confirmation
/// state, retention cap, and cumulative pruned counters.
pub fn wal_telemetry_stats(
    segments: &[WalSegmentEntry],
    confirm: Option<&SyncConfirmSnapshot>,
    checkpoint: Option<&ConsumerCheckpoint>,
    cap_bytes: u64,
    pruned_total: u64,
    pruned_unconfirmed_total: u64,
) -> WalTelemetryStats {
    let mut bytes = 0u64;
    let mut unconfirmed_bytes = 0u64;
    for seg in segments {
        bytes = bytes.saturating_add(seg.size_bytes);
        if !is_segment_confirmed(seg, confirm, checkpoint) {
            unconfirmed_bytes = unconfirmed_bytes.saturating_add(seg.size_bytes);
        }
    }
    WalTelemetryStats::new(
        bytes,
        unconfirmed_bytes,
        cap_bytes,
        segments.len(),
        pruned_total,
        pruned_unconfirmed_total,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::checkpoint::CommittedOffset;
    use crate::sync::confirm::SyncConfirmTracker;
    use crate::sync::mode::SyncMode;
    use crate::sync::Syncer;

    #[test]
    fn segment_naming_and_parsing_supports_legacy_and_segmented() {
        assert_eq!(
            wal_segment_path("metrics/a1b2c3d4/dev1/", "2026-12-20", Some(0)),
            "metrics/a1b2c3d4/dev1/2026-12-20.0000.wal"
        );
        assert_eq!(
            wal_segment_path("metrics/a1b2c3d4/dev1", "2026-12-20", Some(42)),
            "metrics/a1b2c3d4/dev1/2026-12-20.0042.wal"
        );
        assert_eq!(
            wal_segment_path("", "2026-12-20", None),
            "2026-12-20.wal"
        );

        let p_legacy = parse_wal_segment("metrics/dev/2026-12-19.wal").unwrap();
        assert_eq!(
            p_legacy,
            ParsedWalSegment {
                date_utc: "2026-12-19".into(),
                segment_index: None,
            }
        );
        assert_eq!(parse_wal_date("2026-12-19.wal").as_deref(), Some("2026-12-19"));

        let p_seg = parse_wal_segment("metrics/dev/2026-12-19.0003.wal").unwrap();
        assert_eq!(
            p_seg,
            ParsedWalSegment {
                date_utc: "2026-12-19".into(),
                segment_index: Some(3),
            }
        );
        assert!(p_legacy < p_seg);

        // Leap year validation.
        assert!(parse_wal_segment("2024-02-29.0001.wal").is_some());
        assert!(parse_wal_segment("2025-02-29.0001.wal").is_none());
        assert!(parse_wal_segment("2026-13-01.wal").is_none());
        assert!(parse_wal_segment(".2026-12-19.wal").is_none());
        assert!(parse_wal_segment("2026-12-19.abc.wal").is_none());
        assert!(parse_wal_segment("2026-12-19.0001.json").is_none());
        assert!(parse_wal_segment("2026-12-19.0001.0002.wal").is_none());
    }

    #[test]
    fn utc_date_from_ms_matches_known_dates() {
        assert_eq!(utc_date_from_ms(0), "1970-01-01");
        // 2024-02-29T12:00:00Z = 1709208000000 ms
        assert_eq!(utc_date_from_ms(1_709_208_000_000), "2024-02-29");
        // 2026-12-20T00:00:00Z = 1797724800000 ms
        assert_eq!(utc_date_from_ms(1_797_724_800_000), "2026-12-20");
    }

    #[test]
    fn wal_progress_tails_replica_incrementally_across_writers_and_gaps() {
        let mut r = Replica::new();
        let path = "metrics/b1/d1/2026-12-20.0000.wal";
        let mut progress = WalProgress::new();

        r.append("w1", b"a0".to_vec());
        r.append("w1", b"a1".to_vec());

        let batch1: Vec<Vec<u8>> = progress
            .drain_new_frames(path, &r)
            .into_iter()
            .map(|f| f.payload.clone())
            .collect();
        assert_eq!(batch1, vec![b"a0".to_vec(), b"a1".to_vec()]);
        assert_eq!(progress.last_seq(path, "w1"), Some(1));
        assert_eq!(progress.frame_seq(path), Some(1));

        // Re-draining without new frames returns empty.
        assert!(progress.drain_new_frames(path, &r).is_empty());

        // Add out-of-order frame w2:1 (blocked on w2:0) -> not yielded yet.
        r.add(Frame {
            writer: "w2".into(),
            seq: 1,
            deps: vec![("w2".into(), 0)],
            payload: b"b1".to_vec(),
        });
        assert!(progress.drain_new_frames(path, &r).is_empty());

        // Add w2:0 and w1:2 -> yields w2:0, w2:1, w1:2 without re-emitting a0/a1.
        r.add(Frame {
            writer: "w2".into(),
            seq: 0,
            deps: vec![],
            payload: b"b0".to_vec(),
        });
        r.append("w1", b"a2".to_vec());

        let batch2: Vec<(String, u64)> = progress
            .drain_new_frames(path, &r)
            .into_iter()
            .map(|f| (f.writer.clone(), f.seq))
            .collect();
        assert_eq!(batch2.len(), 3);
        assert!(batch2.contains(&("w2".into(), 0)));
        assert!(batch2.contains(&("w2".into(), 1)));
        assert!(batch2.contains(&("w1".into(), 2)));
        assert_eq!(progress.last_seq(path, "w1"), Some(2));
        assert_eq!(progress.last_seq(path, "w2"), Some(1));
        // Combined frame_seq: (2+1) + (1+1) - 1 = 4.
        assert_eq!(progress.frame_seq(path), Some(4));

        assert!(progress.forget_path(path));
        assert!(!progress.forget_path(path));
    }

    type ConfirmedEnvSpec<'a> = (&'a str, &'a str, Option<u32>, u64, bool, bool);

    fn make_confirmed_env(paths_and_sizes: &[ConfirmedEnvSpec<'_>]) -> (
        Vec<WalSegmentEntry>,
        SyncConfirmSnapshot,
        ConsumerCheckpoint,
    ) {
        let mut writer = Syncer::new("dev1");
        let mut sink = Syncer::new("collector");
        let mut tracker = SyncConfirmTracker::new();
        let mut ckpt = ConsumerCheckpoint::new("collector", 1_000);
        let sink_id = [7u8; 32];
        let mut entries = Vec::new();

        for &(path, date, seg_idx, size_bytes, l1_confirmed, l2_confirmed) in paths_and_sizes {
            let msg = writer.local_wal(path, &["e0", "e1"]).expect("wal msg");
            if l1_confirmed {
                sink.receive(msg);
            }
            let wm = writer.wal_watermark(path, &writer.wal_writer()).unwrap();
            let mut watermarks = BTreeMap::new();
            watermarks.insert(writer.wal_writer(), wm);
            entries.push(WalSegmentEntry {
                path: path.to_string(),
                date_utc: date.to_string(),
                segment_index: seg_idx,
                size_bytes,
                watermarks,
                frame_seq: Some(wm),
                unframed_lines: 0,
            });
            if l2_confirmed {
                ckpt.advance(
                    path,
                    CommittedOffset::wal_seq(wm, 2_000).with_byte_offset(size_bytes),
                    2_000,
                );
            }
        }
        tracker.observe_hello(sink_id, &sink.hello(), 1_500);
        let confirm = tracker.snapshot(&writer, &SyncMode::ReadWrite);
        (entries, confirm, ckpt)
    }

    #[test]
    fn retention_keeps_confirmed_segments_below_1gib_cap() {
        let (segments, confirm, ckpt) = make_confirmed_env(&[
            ("metrics/b/d/2026-12-18.0000.wal", "2026-12-18", Some(0), 100_000, true, true),
            ("metrics/b/d/2026-12-19.0000.wal", "2026-12-19", Some(0), 100_000, true, true),
        ]);
        let plan = plan_wal_retention(
            &segments,
            "2026-12-20",
            DEFAULT_LOCAL_WAL_CAP_BYTES,
            None,
            Some(&confirm),
            Some(&ckpt),
        );
        assert!(plan.evictions.is_empty(), "must retain for redundancy below cap");
        assert_eq!(plan.total_bytes_before, 200_000);
        assert_eq!(plan.total_bytes_after, 200_000);
        assert_eq!(plan.unconfirmed_bytes_before, 0);
    }

    #[test]
    fn retention_evicts_oldest_confirmed_first_then_unconfirmed_fallback_never_active_tip() {
        let (segments, confirm, ckpt) = make_confirmed_env(&[
            // Oldest: confirmed (both L1 & L2)
            ("metrics/b/d/2026-12-17.0000.wal", "2026-12-17", Some(0), 100, true, true),
            // Next oldest: L1 only (NOT L2 confirmed)
            ("metrics/b/d/2026-12-18.0000.wal", "2026-12-18", Some(0), 100, true, false),
            // Next: confirmed (both L1 & L2)
            ("metrics/b/d/2026-12-19.0000.wal", "2026-12-19", Some(0), 100, true, true),
            // Today closed segment (unconfirmed)
            ("metrics/b/d/2026-12-20.0000.wal", "2026-12-20", Some(0), 100, false, false),
            // Today active tip (unconfirmed)
            ("metrics/b/d/2026-12-20.0001.wal", "2026-12-20", Some(1), 100, false, false),
        ]);
        let tip = Some("metrics/b/d/2026-12-20.0001.wal");

        // Cap = 350 (total = 500): evicting the two confirmed older segments brings total to 300 <= 350.
        let plan1 = plan_wal_retention(&segments, "2026-12-20", 350, tip, Some(&confirm), Some(&ckpt));
        assert_eq!(plan1.evictions.len(), 2);
        assert_eq!(plan1.evictions[0].path, "metrics/b/d/2026-12-17.0000.wal");
        assert_eq!(plan1.evictions[0].reason, EvictionReason::ConfirmedOverCap);
        assert_eq!(plan1.evictions[1].path, "metrics/b/d/2026-12-19.0000.wal");
        assert_eq!(plan1.evictions[1].reason, EvictionReason::ConfirmedOverCap);
        assert_eq!(plan1.total_bytes_after, 300);

        // Cap = 150: Pass 1 evicts 12-17 & 12-19 (total=300), Pass 2a evicts 12-18 (total=200),
        // Pass 2b evicts 12-20.0000 (total=100 <= 150), active tip 12-20.0001 survives.
        let plan2 = plan_wal_retention(&segments, "2026-12-20", 150, tip, Some(&confirm), Some(&ckpt));
        let evicted_paths: Vec<&str> = plan2.evictions.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            evicted_paths,
            vec![
                "metrics/b/d/2026-12-17.0000.wal",
                "metrics/b/d/2026-12-19.0000.wal",
                "metrics/b/d/2026-12-18.0000.wal",
                "metrics/b/d/2026-12-20.0000.wal",
            ]
        );
        assert!(!plan2.evictions[0].reason.is_unconfirmed());
        assert!(!plan2.evictions[1].reason.is_unconfirmed());
        assert!(plan2.evictions[2].reason.is_unconfirmed());
        assert!(plan2.evictions[3].reason.is_unconfirmed());
        assert_eq!(plan2.total_bytes_after, 100);

        // Cap = 50 (even below active tip size): active tip is NEVER evicted.
        let plan3 = plan_wal_retention(&segments, "2026-12-20", 50, tip, Some(&confirm), Some(&ckpt));
        assert!(!plan3.evictions.iter().any(|e| e.path == "metrics/b/d/2026-12-20.0001.wal"));
        assert_eq!(plan3.total_bytes_after, 100);
    }

    #[test]
    fn wal_telemetry_stats_computes_buildup_and_unconfirmed_pct() {
        let (segments, confirm, ckpt) = make_confirmed_env(&[
            ("metrics/b/d/2026-12-19.0000.wal", "2026-12-19", Some(0), 250, true, true),
            ("metrics/b/d/2026-12-20.0000.wal", "2026-12-20", Some(0), 250, true, false),
        ]);
        let stats = wal_telemetry_stats(&segments, Some(&confirm), Some(&ckpt), 1_000, 3, 1);
        assert_eq!(stats.bytes, 500);
        assert_eq!(stats.unconfirmed_bytes, 250);
        assert_eq!(stats.cap_bytes, 1_000);
        assert!((stats.buildup_pct - 50.0).abs() < 1e-9);
        assert!((stats.unconfirmed_pct - 25.0).abs() < 1e-9);
        assert_eq!(stats.segments, 2);
        assert_eq!(stats.pruned_total, 3);
        assert_eq!(stats.pruned_unconfirmed_total, 1);

        // Zero cap -> 0.0 percentages without NaN/inf.
        let zero_cap = wal_telemetry_stats(&segments, Some(&confirm), Some(&ckpt), 0, 0, 0);
        assert_eq!(zero_cap.buildup_pct, 0.0);
        assert_eq!(zero_cap.unconfirmed_pct, 0.0);
    }

    #[test]
    fn syncer_forget_wal_clears_state_without_tombstone() {
        let mut s = Syncer::new("dev1");
        let path = "metrics/b/d/2026-12-19.0000.wal";
        let msg = s.local_wal(path, &["line1"]);
        assert!(msg.is_some());
        assert!(s.wal_paths().contains(&path.to_string()));
        let gen_before = s.generation();

        assert!(s.forget_wal(path));
        assert!(!s.wal_paths().contains(&path.to_string()));
        assert!(s.wal_canonical_bytes(path).is_none());
        assert!(!s.is_tombstoned(path));
        assert!(s.generation() > gen_before);
        // Full state contains no Delete tombstone for the evicted WAL.
        assert!(
            !s.full_state()
                .iter()
                .any(|m| matches!(m, crate::sync::SyncMsg::Delete { path: p, .. } if p == path))
        );
        // Idempotent on second call.
        assert!(!s.forget_wal(path));
    }
}
