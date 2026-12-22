//! Pure, platform-agnostic append-only **event log** primitives: path layout,
//! segment rotation, JSONL formatting, merge/delete coalescing, and push
//! debounce scheduling.
//!
//! Every device appends to its own log file in the synced tree, so logs merge
//! across peers with zero conflict (one writer per file). Logs live in
//! `events/` (tree-level) or `<dir>/events/` (one per top-level dir that logs),
//! with the active `<device>.jsonl` freezing into immutable segments
//! `<device>.NNNNNN.jsonl` once an append would pass [`SEGMENT_MAX_BYTES`].
//!
//! No I/O, no clocks, no runtime dependencies — callers read/write storage,
//! pass millisecond timestamps (`now_ms: u64`), and drive timers from the
//! returned plans.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

/// Subdirectory holding per-device JSONL event logs (`events/` at tree root or `<dir>/events/`).
pub const EVENTS_DIR: &str = "events";

/// The active log rotates into an immutable segment past this size, so an append
/// re-sends at most ~16 KiB (≈4 mesh chunks), never the whole history.
pub const SEGMENT_MAX_BYTES: usize = 16 * 1024;

/// Trailing debounce for pushing the active log after an app/auth event.
pub const DEBOUNCE_MS: u64 = 500;

/// A steady stream of appends still pushes at least this often.
pub const EVENT_PUSH_MAX_WAIT_MS: u64 = 2_000;

/// A `mesh.merge`-only change is pushed this long after it (or sooner, with the
/// next app/auth event).
pub const MERGE_PUSH_DELAY_MS: u64 = 15_000;

/// Minimum gap between re-pushes of one recently rotated segment, bounding the
/// extra traffic to ≤ 6 segment sends per rotation, and none once the window closes.
pub const REPUSH_MS: u64 = 5_000;

/// How long after a rotation appends keep re-pushing that segment. Time-based,
/// not count-based: drops cluster in bursts, and the append that actually lands
/// is usually the first one after the burst, however many appends that was.
pub const SEGMENT_REPUSH_WINDOW_MS: u64 = 30_000;

/// `mesh.merge` / `mesh.delete` is logged at most once per path within this window,
/// so a burst of merges for the same file (e.g. racing writers) doesn't flood the log.
pub const MERGE_LOG_COALESCE_MS: u64 = 10_000;

/// How long remote deletes are gathered into one `mesh.delete` event: a peer's delete
/// of a directory lands as a burst of file removals.
pub const DELETE_LOG_BATCH_MS: u64 = 1_500;

/// Event envelope keys reserved by the library; data fields with these names are
/// dropped so an event's author/time/kind/scope can't be spoofed.
pub const RESERVED_FIELDS: [&str; 4] = ["ts", "device", "kind", "scope"];

/// The event-log directory of log dir `dir`: the tree-level `events` for `""`, else `<dir>/events`.
pub fn events_dir(dir: &str) -> String {
    if dir.is_empty() {
        EVENTS_DIR.into()
    } else {
        format!("{dir}/{EVENTS_DIR}")
    }
}

/// Whether `dir` can name a log dir: `""` (tree-level) or one path segment that isn't
/// dot-leading (never synced) and isn't `events` (the tree-level log itself).
pub fn valid_log_dir(dir: &str) -> bool {
    dir.is_empty()
        || (!dir.starts_with('.')
            && dir != EVENTS_DIR
            && !dir.contains('/')
            && !dir.contains('\\'))
}

/// A device's active event-log path in log dir `dir`, `[<dir>/]events/<device-id>.jsonl`.
pub fn log_path(dir: &str, device: &str) -> String {
    format!("{}/{device}.jsonl", events_dir(dir))
}

/// Path of `device`'s immutable segment number `seq` in log dir `dir`,
/// `[<dir>/]events/<device>.NNNNNN.jsonl`.
pub fn segment_path(dir: &str, device: &str, seq: u32) -> String {
    format!("{}/{device}.{seq:06}.jsonl", events_dir(dir))
}

/// Whether `path` is an event-log file: under the tree-level `events/` or any `<dir>/events/`.
pub fn is_event_log_path(path: &str) -> bool {
    path.starts_with("events/") || path.contains("/events/")
}

/// The log dir a synced `path` would be logged under: its first segment, when the path goes
/// deeper and that segment is a non-empty [`valid_log_dir`]; else `None` (tree-level).
pub fn path_log_dir(path: &str) -> Option<&str> {
    let (head, _) = path.split_once('/')?;
    (!head.is_empty() && valid_log_dir(head)).then_some(head)
}

/// Whether a filename inside an `events/` directory belongs to `device`
/// (`<device>.jsonl` or `<device>.<seq>.jsonl`).
pub fn is_device_event_file(name: &str, device: &str) -> bool {
    name.strip_prefix(device)
        .is_some_and(|rest| rest.starts_with('.') && rest.ends_with(".jsonl"))
}

/// What one append writes: either updating only the active log, or archiving a
/// full active log into an immutable segment first and restarting the active log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppendPlan {
    /// Write `active` to `[<dir>/]events/<device>.jsonl` without rotating.
    AppendActive { active: String },
    /// Archive `archive` to the next free `[<dir>/]events/<device>.NNNNNN.jsonl`,
    /// then write `active` as the restarted active log.
    Rotate { archive: String, active: String },
}

impl AppendPlan {
    /// The new contents to write to the active log file.
    pub fn active(&self) -> &str {
        match self {
            AppendPlan::AppendActive { active } | AppendPlan::Rotate { active, .. } => active,
        }
    }

    /// The frozen segment contents to archive before rewriting the active log, if rotating.
    pub fn archive(&self) -> Option<&str> {
        match self {
            AppendPlan::AppendActive { .. } => None,
            AppendPlan::Rotate { archive, .. } => Some(archive),
        }
    }
}

/// Plan appending `line` to the `active` log under a `max_bytes` cap. A missing
/// trailing newline is repaired; a non-empty log that would pass `max_bytes` is
/// archived whole and the active log restarts with just `line`. An empty active
/// log never rotates, even if `line` alone exceeds `max_bytes`.
pub fn plan_append(active: &str, line: &str, max_bytes: usize) -> AppendPlan {
    let mut cur = active.to_string();
    if !cur.is_empty() && !cur.ends_with('\n') {
        cur.push('\n');
    }
    if !cur.is_empty() && cur.len() + line.len() + 1 > max_bytes {
        return AppendPlan::Rotate { archive: cur, active: format!("{line}\n") };
    }
    AppendPlan::AppendActive { active: format!("{cur}{line}\n") }
}

/// The next segment number for `device`: one past the highest `<device>.<n>.jsonl`
/// in `names` (entries of one log dir's `events/`), or 1 if it has none. Unparseable
/// names are ignored.
pub fn next_segment_seq(names: &[String], device: &str) -> u32 {
    let prefix = format!("{device}.");
    names
        .iter()
        .filter_map(|n| n.strip_prefix(&prefix)?.strip_suffix(".jsonl")?.parse::<u32>().ok())
        .max()
        .map_or(1, |m| m + 1)
}

/// A segment rotated recently, tracked for [`due_repushes`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentSegment {
    pub board: [u8; 32],
    pub path: String,
    pub rotated_ms: u64,
    pub pushed_ms: u64,
}

/// The recent segments to re-push alongside an append at `now_ms`: drops those
/// past `window_ms` since rotation, returns those not pushed within `gap_ms`
/// (and marks them pushed now), oldest first.
pub fn due_repushes(
    recent: &mut Vec<RecentSegment>,
    now_ms: u64,
    window_ms: u64,
    gap_ms: u64,
) -> Vec<String> {
    recent.retain(|r| now_ms.saturating_sub(r.rotated_ms) < window_ms);
    let mut due = Vec::new();
    for r in recent.iter_mut() {
        if now_ms.saturating_sub(r.pushed_ms) >= gap_ms {
            r.pushed_ms = now_ms;
            due.push(r.path.clone());
        }
    }
    due
}

/// When the active log is next due on the mesh: `first_ms` is the oldest
/// unpushed append, `due_ms` the push time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FlushPlan {
    pub first_ms: u64,
    pub due_ms: u64,
}

/// `(delay_ms, trailing)` push scheduling parameters for an event `kind`:
/// `mesh.merge` defers for [`MERGE_PUSH_DELAY_MS`] without postponing an earlier
/// plan; all other events trail-debounce by [`DEBOUNCE_MS`].
pub fn flush_params_for_kind(kind: &str) -> (u64, bool) {
    if kind == "mesh.merge" {
        (MERGE_PUSH_DELAY_MS, false)
    } else {
        (DEBOUNCE_MS, true)
    }
}

/// Plan the next push after an append at `now_ms`. `trailing` (app/auth
/// events) debounces by `delay_ms` but never past `max_wait_ms` after the
/// oldest unpushed append; otherwise (`mesh.merge`) the push is due `delay_ms`
/// out and an already-planned earlier push is never postponed.
pub fn plan_flush(
    cur: Option<FlushPlan>,
    now_ms: u64,
    delay_ms: u64,
    trailing: bool,
    max_wait_ms: u64,
) -> FlushPlan {
    let first_ms = cur.map_or(now_ms, |c| c.first_ms);
    let due_ms = if trailing {
        now_ms.saturating_add(delay_ms).min(first_ms.saturating_add(max_wait_ms))
    } else {
        let target = now_ms.saturating_add(delay_ms);
        cur.map_or(target, |c| c.due_ms.min(target))
    };
    FlushPlan { first_ms, due_ms }
}

/// What a flush timer does on waking: take the plan and push, sleep the rest, or stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlushWake {
    Push,
    Sleep(u64),
    Stop,
}

/// Decide a flush timer armed for the plan due at `armed_due_ms`, woken at `now_ms`.
/// A plan due by now is taken (`Push`). A timer that wakes before its plan is due
/// sleeps the rest (e.g. monotonic timer vs wall-clock slew). It stops once the plan
/// is gone or was re-planned (the append that re-planned armed its own timer).
pub fn flush_wake(plan: &mut Option<FlushPlan>, armed_due_ms: u64, now_ms: u64) -> FlushWake {
    match *plan {
        Some(p) if p.due_ms != armed_due_ms => FlushWake::Stop,
        Some(p) if now_ms >= p.due_ms => {
            *plan = None;
            FlushWake::Push
        }
        Some(p) => FlushWake::Sleep(p.due_ms - now_ms),
        None => FlushWake::Stop,
    }
}

/// The active log as last written, awaiting (or past) its push.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveLog {
    pub board: [u8; 32],
    pub path: String,
    pub content: String,
    pub dirty: bool,
}

/// Record the latest written active log for `(board, path)`, dropping entries
/// belonging to any other board so a board switch never leaks logs across boards.
pub fn record_active_log(
    active: &mut Vec<ActiveLog>,
    board: [u8; 32],
    path: String,
    content: String,
) {
    active.retain(|l| l.board == board && l.path != path);
    active.push(ActiveLog { board, path, content, dirty: true });
}

/// Take all active logs on `board` that are dirty (or all of them when `force` is true),
/// clearing their dirty flag and dropping entries from any other board.
pub fn take_due_active_logs(
    active: &mut Vec<ActiveLog>,
    board: [u8; 32],
    force: bool,
) -> Vec<(String, String)> {
    active.retain(|l| l.board == board);
    active
        .iter_mut()
        .filter(|l| l.dirty || force)
        .map(|l| {
            l.dirty = false;
            (l.path.clone(), l.content.clone())
        })
        .collect()
}

/// Whether a `mesh.merge` (or `mesh.delete`) for `path` at `now_ms` should be logged:
/// never for event-log paths (`events/` at any depth — logging a merged log would
/// recurse), never again within `window_ms` of the last log for that path. Prunes
/// stale entries once `last` grows past 1024 paths.
pub fn should_log_merge(
    last: &mut HashMap<String, u64>,
    path: &str,
    now_ms: u64,
    window_ms: u64,
) -> bool {
    if is_event_log_path(path) {
        return false;
    }
    if let Some(&t) = last.get(path) {
        if now_ms.saturating_sub(t) < window_ms {
            return false;
        }
    }
    if last.len() >= 1024 {
        last.retain(|_, t| now_ms.saturating_sub(*t) < window_ms);
    }
    last.insert(path.to_string(), now_ms);
    true
}

/// The `mesh.delete` event payload for a batch of removed paths: `path` (the first,
/// sorted), plus, for more than one distinct path, `paths` (all, sorted and deduplicated)
/// and `dir` (their deepest common directory, `""` if none).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeleteLogData {
    pub path: String,
    pub paths: Option<Vec<String>>,
    pub dir: Option<String>,
}

impl DeleteLogData {
    /// Format as compact JSON matching `serde_json` (`BTreeMap` key order).
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        out.push('{');
        if let (Some(dir), Some(paths)) = (&self.dir, &self.paths) {
            out.push_str("\"dir\":");
            write_json_string(&mut out, dir);
            out.push_str(",\"path\":");
            write_json_string(&mut out, &self.path);
            out.push_str(",\"paths\":[");
            for (i, p) in paths.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_string(&mut out, p);
            }
            out.push(']');
        } else {
            out.push_str("\"path\":");
            write_json_string(&mut out, &self.path);
        }
        out.push('}');
        out
    }
}

/// Build the `mesh.delete` event payload for a batch of removed paths.
/// Returns `None` when `batch` is empty.
pub fn delete_log_data(batch: &[String]) -> Option<DeleteLogData> {
    if batch.is_empty() {
        return None;
    }
    let mut paths = batch.to_vec();
    paths.sort();
    paths.dedup();
    if paths.len() == 1 {
        return Some(DeleteLogData {
            path: paths.remove(0),
            paths: None,
            dir: None,
        });
    }
    let dirs: Vec<Vec<&str>> = paths
        .iter()
        .map(|p| {
            let mut parts: Vec<&str> = p.split('/').collect();
            parts.pop();
            parts
        })
        .collect();
    let mut common: Vec<&str> = dirs[0].clone();
    for d in &dirs[1..] {
        let n = common.iter().zip(d).take_while(|(a, b)| a == b).count();
        common.truncate(n);
    }
    let dir = common.join("/");
    let first = paths[0].clone();
    Some(DeleteLogData {
        path: first,
        paths: Some(paths),
        dir: Some(dir),
    })
}

/// One JSON event line: `{ts, device, kind, …data}` with keys sorted in standard
/// lexicographical order (byte-identical to `serde_json::Value::Object` compact
/// serialization). Data fields named like a [`RESERVED_FIELDS`] key are dropped —
/// an event's author/time/kind/scope can't be spoofed. Non-object or malformed
/// `data_json` is ignored (producing just `{device, kind, ts}`).
pub fn event_line(ts: &str, device: &str, kind: &str, data_json: &str) -> String {
    let mut obj = BTreeMap::new();
    if let Some(JsonValue::Object(m)) = parse_json(data_json) {
        for (k, v) in m {
            if RESERVED_FIELDS.contains(&k.as_str()) {
                continue;
            }
            obj.insert(k, v);
        }
    }
    obj.insert("ts".into(), JsonValue::Str(ts.to_string()));
    obj.insert("device".into(), JsonValue::Str(device.to_string()));
    obj.insert("kind".into(), JsonValue::Str(kind.to_string()));
    let mut out = String::new();
    write_json_value(&mut out, &JsonValue::Object(obj));
    out
}

// ---------------------------------------------------------------------------
// Minimal zero-dependency RFC 8259 JSON parser/formatter for event_line
// ---------------------------------------------------------------------------

const MAX_JSON_DEPTH: usize = 128;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum JsonValue {
    Null,
    Bool(bool),
    Num(String),
    Str(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

pub(crate) fn write_json_string(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_json_value(out: &mut String, val: &JsonValue) {
    match val {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(true) => out.push_str("true"),
        JsonValue::Bool(false) => out.push_str("false"),
        JsonValue::Num(n) => out.push_str(n),
        JsonValue::Str(s) => write_json_string(out, s),
        JsonValue::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_value(out, item);
            }
            out.push(']');
        }
        JsonValue::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_string(out, k);
                out.push(':');
                write_json_value(out, v);
            }
            out.push('}');
        }
    }
}

struct JsonParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

pub(crate) fn parse_json(src: &str) -> Option<JsonValue> {
    let mut p = JsonParser { src, bytes: src.as_bytes(), pos: 0 };
    p.skip_ws();
    let v = p.parse_value(0)?;
    p.skip_ws();
    if p.pos != p.bytes.len() {
        return None;
    }
    Some(v)
}

impl<'a> JsonParser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> Option<JsonValue> {
        if depth > MAX_JSON_DEPTH {
            return None;
        }
        self.skip_ws();
        match self.peek()? {
            b'{' => self.parse_object(depth + 1),
            b'[' => self.parse_array(depth + 1),
            b'"' => self.parse_string().map(JsonValue::Str),
            b't' => self.eat_lit(b"true").then_some(JsonValue::Bool(true)),
            b'f' => self.eat_lit(b"false").then_some(JsonValue::Bool(false)),
            b'n' => self.eat_lit(b"null").then_some(JsonValue::Null),
            b'-' | b'0'..=b'9' => self.parse_number().map(JsonValue::Num),
            _ => None,
        }
    }

    fn eat_lit(&mut self, lit: &[u8]) -> bool {
        if self.bytes.get(self.pos..).is_some_and(|rest| rest.starts_with(lit)) {
            self.pos += lit.len();
            true
        } else {
            false
        }
    }

    fn parse_object(&mut self, depth: usize) -> Option<JsonValue> {
        self.pos += 1; // '{'
        self.skip_ws();
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Some(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return None;
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return None;
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek()? {
                b',' => {
                    self.pos += 1;
                }
                b'}' => {
                    self.pos += 1;
                    return Some(JsonValue::Object(map));
                }
                _ => return None,
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Option<JsonValue> {
        self.pos += 1; // '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Some(JsonValue::Array(items));
        }
        loop {
            let val = self.parse_value(depth)?;
            items.push(val);
            self.skip_ws();
            match self.peek()? {
                b',' => {
                    self.pos += 1;
                }
                b']' => {
                    self.pos += 1;
                    return Some(JsonValue::Array(items));
                }
                _ => return None,
            }
        }
    }

    fn parse_string(&mut self) -> Option<String> {
        if self.peek() != Some(b'"') {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Some(out);
            }
            if b < 0x20 {
                return None;
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self.bytes.get(self.pos)?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\x08'),
                    b'f' => out.push('\x0c'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            if !self.eat_lit(b"\\u") {
                                return None;
                            }
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return None;
                            }
                            let cp = 0x10000
                                + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                            out.push(char::from_u32(cp)?);
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            return None;
                        } else {
                            out.push(char::from_u32(code as u32)?);
                        }
                    }
                    _ => return None,
                }
                continue;
            }
            let ch = self.src[self.pos..].chars().next()?;
            out.push(ch);
            self.pos += ch.len_utf8();
        }
        None
    }

    fn parse_hex4(&mut self) -> Option<u16> {
        let end = self.pos.checked_add(4)?;
        let bytes = self.bytes.get(self.pos..end)?;
        if !bytes.iter().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let slice = std::str::from_utf8(bytes).ok()?;
        self.pos = end;
        u16::from_str_radix(slice, 16).ok()
    }

    fn parse_number(&mut self) -> Option<String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek()? {
            b'0' => {
                self.pos += 1;
            }
            b'1'..=b'9' => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return None,
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return None;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return None;
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Some(self.src[start..self.pos].to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_match_wire_spec() {
        assert_eq!(EVENTS_DIR, "events");
        assert_eq!(SEGMENT_MAX_BYTES, 16 * 1024);
        assert_eq!(DEBOUNCE_MS, 500);
        assert_eq!(EVENT_PUSH_MAX_WAIT_MS, 2_000);
        assert_eq!(MERGE_PUSH_DELAY_MS, 15_000);
        assert_eq!(REPUSH_MS, 5_000);
        assert_eq!(SEGMENT_REPUSH_WINDOW_MS, 30_000);
        assert_eq!(MERGE_LOG_COALESCE_MS, 10_000);
        assert_eq!(DELETE_LOG_BATCH_MS, 1_500);
    }

    #[test]
    fn log_dirs_and_paths() {
        assert_eq!(events_dir(""), "events");
        assert_eq!(events_dir("alpha"), "alpha/events");
        assert_eq!(log_path("", "d"), "events/d.jsonl");
        assert_eq!(log_path("alpha", "d"), "alpha/events/d.jsonl");
        assert_eq!(segment_path("", "dev", 4), "events/dev.000004.jsonl");
        assert_eq!(segment_path("alpha", "dev", 4), "alpha/events/dev.000004.jsonl");

        assert!(valid_log_dir(""));
        assert!(valid_log_dir("alpha"));
        assert!(!valid_log_dir(".x"));
        assert!(!valid_log_dir(".."));
        assert!(!valid_log_dir("events"));
        assert!(!valid_log_dir("a/b"));
        assert!(!valid_log_dir("a\\b"));

        assert_eq!(path_log_dir("alpha/items/t/doc.md"), Some("alpha"));
        assert_eq!(path_log_dir("root.md"), None);
        assert_eq!(path_log_dir("events/x.jsonl"), None);
        assert_eq!(path_log_dir(".hidden/x"), None);
        assert_eq!(path_log_dir("/leading"), None);

        assert!(is_event_log_path("events/a.jsonl"));
        assert!(is_event_log_path("alpha/events/a.jsonl"));
        assert!(!is_event_log_path("alpha/items/a.md"));
        assert!(!is_event_log_path("my-events/a.jsonl"));

        assert!(is_device_event_file("dev.jsonl", "dev"));
        assert!(is_device_event_file("dev.000001.jsonl", "dev"));
        assert!(!is_device_event_file("dev2.jsonl", "dev"));
        assert!(!is_device_event_file("dev.txt", "dev"));
    }

    #[test]
    fn next_segment_seq_picks_max_plus_one() {
        let names: Vec<String> = [
            "dev.jsonl",
            "dev.000001.jsonl",
            "dev.000003.jsonl",
            "other.000009.jsonl",
            "dev.x.jsonl",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(next_segment_seq(&names, "dev"), 4);
        assert_eq!(next_segment_seq(&[], "dev"), 1);
    }

    #[test]
    fn plan_append_under_cap_and_exact_boundary() {
        let p = plan_append("a\n", "b", 100);
        assert_eq!(p, AppendPlan::AppendActive { active: "a\nb\n".into() });
        assert_eq!(p.archive(), None);
        assert_eq!(p.active(), "a\nb\n");

        // Exact cap: "a\n" (2) + "bb" (2) + "\n" (1) == 5 -> still appends.
        let exact = plan_append("a\n", "bb", 5);
        assert_eq!(exact, AppendPlan::AppendActive { active: "a\nbb\n".into() });

        // One byte over cap: "a\n" (2) + "bbb" (3) + "\n" (1) == 6 > 5 -> rotates.
        let over = plan_append("a\n", "bbb", 5);
        assert_eq!(
            over,
            AppendPlan::Rotate { archive: "a\n".into(), active: "bbb\n".into() }
        );
    }

    #[test]
    fn plan_append_repairs_missing_newline_before_cap_check() {
        let p = plan_append("a", "b", 100);
        assert_eq!(p, AppendPlan::AppendActive { active: "a\nb\n".into() });

        // "a" repaired to "a\n" (2 bytes) + "bb" (2) + "\n" (1) == 5 > 4 -> rotates with repaired newline.
        let rot = plan_append("a", "bb", 4);
        assert_eq!(
            rot,
            AppendPlan::Rotate { archive: "a\n".into(), active: "bb\n".into() }
        );
    }

    #[test]
    fn plan_append_rotates_over_cap_and_never_rotates_empty() {
        let active = format!("{}\n", "x".repeat(90));
        let line = "y".repeat(20);
        let p = plan_append(&active, &line, 100);
        assert_eq!(
            p,
            AppendPlan::Rotate { archive: active.clone(), active: format!("{line}\n") }
        );
        assert_eq!(p.archive(), Some(active.as_str()));
        assert_eq!(p.active(), format!("{line}\n"));

        let huge = "z".repeat(200);
        let empty = plan_append("", &huge, 100);
        assert_eq!(empty, AppendPlan::AppendActive { active: format!("{huge}\n") });
    }

    #[test]
    fn event_line_byte_identical_sorted_keys_and_reserved_stripping() {
        let line = event_line(
            "T",
            "me",
            "item.move",
            r#"{"ts":"x","device":"evil","kind":"y","scope":"evil","id":"id_1"}"#,
        );
        assert_eq!(line, r#"{"device":"me","id":"id_1","kind":"item.move","ts":"T"}"#);

        // Unicode-escaped reserved key is still stripped.
        let escaped_reserved = event_line("T", "me", "k", r#"{"\u0074s":"evil","a":1}"#);
        assert_eq!(escaped_reserved, r#"{"a":1,"device":"me","kind":"k","ts":"T"}"#);

        // Empty / invalid / non-object data produces envelope only.
        for bad in ["{}", "", "null", "7", "[1,2]", "\"str\"", "{bad"] {
            assert_eq!(
                event_line("2026-01-01T00:00:00.000Z", "abc", "auth.claim", bad),
                r#"{"device":"abc","kind":"auth.claim","ts":"2026-01-01T00:00:00.000Z"}"#
            );
        }
    }

    #[test]
    fn event_line_escapes_strings_and_nested_values_byte_identically() {
        let data = r#" { "z": [true, false, null, -42, 3.14, "a\/b"], "a": { "b": "hi\n\"there\"\\", "a": "\u0000\u0008\u000c\r\t\u001f\uD83D\uDE00" } } "#;
        let line = event_line("T", "d\"1", "k\\2", data);
        assert_eq!(
            line,
            concat!(
                r#"{"a":{"a":"\u0000\b\f\r\t\u001f😀","b":"hi\n\"there\"\\"},"#,
                r#""device":"d\"1","kind":"k\\2","ts":"T","z":[true,false,null,-42,3.14,"a/b"]}"#,
            )
        );
    }

    #[test]
    fn event_line_rejects_malformed_json_subtleties() {
        for bad in [
            r#"{"a":1,}"#,
            r#"{"a":[1,]}"#,
            r#"{"a":01}"#,
            r#"{"a":"\uD83D"}"#,
            r#"{"a":"\uDE00"}"#,
            "{\"a\":\"raw\nnewline\"}",
            r#"{"a":1} extra"#,
        ] {
            assert_eq!(
                event_line("T", "d", "k", bad),
                r#"{"device":"d","kind":"k","ts":"T"}"#,
                "should reject malformed input: {bad}"
            );
        }
    }

    #[test]
    fn delete_log_data_batches_a_directory() {
        assert_eq!(delete_log_data(&[]), None);

        let one = delete_log_data(&["items/t/doc.md".to_string()]).unwrap();
        assert_eq!(one.path, "items/t/doc.md");
        assert_eq!(one.paths, None);
        assert_eq!(one.dir, None);
        assert_eq!(one.to_json(), r#"{"path":"items/t/doc.md"}"#);

        // Duplicate single path collapses to single-path shape.
        let dup = delete_log_data(&["items/t/doc.md".into(), "items/t/doc.md".into()]).unwrap();
        assert_eq!(dup, one);

        let group: Vec<String> = ["items/t/meta.toml", "items/t/doc.md", "items/t/notes/c1.md"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let v = delete_log_data(&group).unwrap();
        assert_eq!(v.dir.as_deref(), Some("items/t"));
        assert_eq!(v.path, "items/t/doc.md");
        assert_eq!(
            v.paths.as_deref(),
            Some(
                &[
                    "items/t/doc.md".to_string(),
                    "items/t/meta.toml".to_string(),
                    "items/t/notes/c1.md".to_string(),
                ][..]
            )
        );
        assert_eq!(
            v.to_json(),
            r#"{"dir":"items/t","path":"items/t/doc.md","paths":["items/t/doc.md","items/t/meta.toml","items/t/notes/c1.md"]}"#
        );

        let loose = delete_log_data(&["a.md".to_string(), "b/c.md".to_string()]).unwrap();
        assert_eq!(loose.dir.as_deref(), Some(""));
        assert_eq!(
            loose.to_json(),
            r#"{"dir":"","path":"a.md","paths":["a.md","b/c.md"]}"#
        );
    }

    #[test]
    fn should_log_merge_coalesces_and_prunes() {
        let mut last = HashMap::new();
        assert!(!should_log_merge(&mut last, "events/a.jsonl", 0, 10_000));
        assert!(!should_log_merge(&mut last, "alpha/events/a.jsonl", 0, 10_000));
        assert!(last.is_empty());

        assert!(should_log_merge(&mut last, "x.md", 0, 10_000));
        assert!(!should_log_merge(&mut last, "x.md", 5_000, 10_000));
        assert!(!should_log_merge(&mut last, "x.md", 9_999, 10_000));
        assert!(should_log_merge(&mut last, "x.md", 10_000, 10_000));
        assert!(should_log_merge(&mut last, "y.md", 5_000, 10_000));

        // Pruning triggers at 1024 entries and evicts expired ones.
        let mut big = HashMap::new();
        for i in 0..1024 {
            assert!(should_log_merge(&mut big, &format!("f{i}.md"), 0, 10_000));
        }
        assert_eq!(big.len(), 1024);
        assert!(should_log_merge(&mut big, "fresh.md", 20_000, 10_000));
        assert_eq!(big.len(), 1);
        assert!(big.contains_key("fresh.md"));
    }

    #[test]
    fn due_repushes_throttles_within_window_and_expires() {
        let seg = |p: &str, t: u64| RecentSegment {
            board: [0; 32],
            path: p.into(),
            rotated_ms: t,
            pushed_ms: t,
        };
        let mut recent = vec![seg("s1", 0), seg("s2", 1_000)];
        assert!(due_repushes(&mut recent, 4_000, 30_000, 5_000).is_empty());
        assert_eq!(due_repushes(&mut recent, 5_500, 30_000, 5_000), vec!["s1"]);
        assert_eq!(due_repushes(&mut recent, 11_000, 30_000, 5_000), vec!["s1", "s2"]);
        assert_eq!(due_repushes(&mut recent, 30_500, 30_000, 5_000), vec!["s2"]);
        assert_eq!(recent.len(), 1);
        assert!(due_repushes(&mut recent, 31_000, 30_000, 5_000).is_empty());
        assert!(recent.is_empty());
    }

    #[test]
    fn plan_flush_debounces_caps_and_defers_merges() {
        assert_eq!(flush_params_for_kind("mesh.merge"), (MERGE_PUSH_DELAY_MS, false));
        assert_eq!(flush_params_for_kind("app.edit"), (DEBOUNCE_MS, true));

        let (d, w) = (500, 2_000);
        let p = plan_flush(None, 0, d, true, w);
        assert_eq!(p, FlushPlan { first_ms: 0, due_ms: 500 });
        let p = plan_flush(Some(p), 400, d, true, w);
        assert_eq!(p.due_ms, 900);
        let p = plan_flush(Some(p), 1_800, d, true, w);
        assert_eq!(p, FlushPlan { first_ms: 0, due_ms: 2_000 });

        let m = plan_flush(None, 0, 15_000, false, w);
        assert_eq!(m.due_ms, 15_000);
        assert_eq!(plan_flush(Some(m), 5_000, 15_000, false, w).due_ms, 15_000);
        assert_eq!(plan_flush(Some(p), 1_900, 15_000, false, w).due_ms, 2_000);

        assert_eq!(plan_flush(Some(m), 1_000, d, true, w).due_ms, 1_500);
        assert_eq!(plan_flush(Some(m), 9_000, d, true, w).due_ms, 2_000);
    }

    #[test]
    fn flush_wake_pushes_when_due_sleeps_when_early_stops_when_replanned() {
        let plan = FlushPlan { first_ms: 0, due_ms: 15_000 };
        let mut cur = Some(plan);
        assert_eq!(flush_wake(&mut cur, 15_000, 14_990), FlushWake::Sleep(10));
        assert_eq!(cur, Some(plan));
        assert_eq!(flush_wake(&mut cur, 2_000, 14_990), FlushWake::Stop);
        assert_eq!(flush_wake(&mut cur, 15_000, 15_000), FlushWake::Push);
        assert_eq!(cur, None);
        assert_eq!(flush_wake(&mut cur, 15_000, 15_001), FlushWake::Stop);
    }

    #[test]
    fn active_log_tracks_dirty_and_isolates_boards() {
        let b1 = [1u8; 32];
        let b2 = [2u8; 32];
        let mut active = Vec::new();
        record_active_log(&mut active, b1, "events/d.jsonl".into(), "1\n".into());
        record_active_log(&mut active, b1, "alpha/events/d.jsonl".into(), "2\n".into());
        record_active_log(&mut active, b1, "events/d.jsonl".into(), "1\n3\n".into());
        assert_eq!(active.len(), 2);

        let due = take_due_active_logs(&mut active, b1, false);
        assert_eq!(
            due,
            vec![
                ("alpha/events/d.jsonl".into(), "2\n".into()),
                ("events/d.jsonl".into(), "1\n3\n".into()),
            ]
        );
        assert!(take_due_active_logs(&mut active, b1, false).is_empty());
        assert_eq!(take_due_active_logs(&mut active, b1, true).len(), 2);

        // Switching boards drops prior board's pending logs.
        assert!(take_due_active_logs(&mut active, b2, true).is_empty());
        assert!(active.is_empty());
    }
}
