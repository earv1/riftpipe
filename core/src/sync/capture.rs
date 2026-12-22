//! Pure, sans-I/O, wasm32-safe auto-capture engine for local file and record
//! mutations.
//!
//! Apps supply a declarative [`CaptureConfig`] mapping path globs to generic
//! [`CaptureFormat`] extractors (`Record`, `KvToml`, `Markdown`, `Blob`, `Off`).
//! On each local write or delete, [`CaptureCoalescer`] extracts compact metadata
//! snapshots (never retaining or logging raw file bodies), diffs baseline vs.
//! latest state, drops no-ops and ignored-field-only updates, coalesces rapid
//! edits across `settle_ms` / `max_wait_ms` windows, and groups multi-file
//! operations inside [`CaptureCoalescer::begin_batch`] /
//! [`CaptureCoalescer::end_batch`] scopes.
//!
//! No I/O, no clocks, no runtime dependencies — callers pass explicit
//! `now_ms: u64` timestamps and persist emitted [`CapturedEvent`] values into
//! `events/<device>.jsonl` via [`crate::sync::events`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::file_types::record;
use crate::file_types::record::rows::{decode_value, RowValue};
use crate::sync::events::{
    event_line, is_event_log_path, parse_json, write_json_string, JsonValue, RESERVED_FIELDS,
};
pub use crate::sync::filter::glob_match;
use crate::sync::paths::is_wal_path;

/// Event kind emitted when a `Record` or `KvToml` file is created.
pub const KIND_RECORD_CREATE: &str = "record.create";
/// Event kind emitted when a `Record` or `KvToml` file is updated.
pub const KIND_RECORD_UPDATE: &str = "record.update";
/// Event kind emitted when a `Record` or `KvToml` file is deleted.
pub const KIND_RECORD_DELETE: &str = "record.delete";

/// Event kind emitted when a `Markdown` or `Blob` file is created.
pub const KIND_FILE_CREATE: &str = "file.create";
/// Event kind emitted when a `Markdown` or `Blob` file is updated.
pub const KIND_FILE_UPDATE: &str = "file.update";
/// Event kind emitted when a `Markdown` or `Blob` file is deleted.
pub const KIND_FILE_DELETE: &str = "file.delete";

/// Maximum Unicode scalar values kept in a Markdown `heading`.
pub const MAX_HEADING_CHARS: usize = 256;
/// Maximum ATX H2 entries kept in Markdown `sections`.
pub const MAX_SECTIONS: usize = 64;
/// Maximum Unicode scalar values kept per Markdown section heading.
pub const MAX_SECTION_CHARS: usize = 128;
/// Maximum top-level unordered list items kept in Markdown `list_items`.
pub const MAX_LIST_ITEMS: usize = 64;
/// Maximum Unicode scalar values kept per Markdown list item.
pub const MAX_LIST_ITEM_CHARS: usize = 128;
/// Maximum Unicode scalar values kept in any captured string field value.
pub const MAX_VALUE_CHARS: usize = 256;
/// Maximum number of structural field keys emitted in one event payload.
pub const MAX_FIELDS_PER_EVENT: usize = 64;
/// Maximum byte length parsed by [`extract_kv_toml_snapshot`] (8 KiB).
pub const MAX_KV_TOML_BYTES: usize = 8 * 1024;
/// Maximum byte length parsed for Markdown YAML frontmatter (8 KiB).
pub const MAX_FRONTMATTER_BYTES: usize = 8 * 1024;

/// JSON-compatible value stored in captured event payloads and writer context.
///
/// Serializes and deserializes as native JSON primitives/arrays/objects via
/// `#[serde(untagged)]` without requiring `serde_json` in `riftpipe-core`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CaptureValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    List(Vec<CaptureValue>),
    Map(BTreeMap<String, CaptureValue>),
}

impl CaptureValue {
    /// Recursively truncate string values to at most `max_chars` Unicode scalar values.
    pub fn truncate(&self, max_chars: usize) -> Self {
        match self {
            CaptureValue::Null => CaptureValue::Null,
            CaptureValue::Bool(b) => CaptureValue::Bool(*b),
            CaptureValue::Int(i) => CaptureValue::Int(*i),
            CaptureValue::Float(f) => CaptureValue::Float(*f),
            CaptureValue::Str(s) => CaptureValue::Str(truncate_chars(s, max_chars)),
            CaptureValue::List(items) => {
                CaptureValue::List(items.iter().map(|v| v.truncate(max_chars)).collect())
            }
            CaptureValue::Map(map) => CaptureValue::Map(
                map.iter()
                    .map(|(k, v)| (k.clone(), v.truncate(max_chars)))
                    .collect(),
            ),
        }
    }

    /// Append compact RFC 8259 JSON (sorted object keys) into `out`.
    pub fn write_json(&self, out: &mut String) {
        match self {
            CaptureValue::Null => out.push_str("null"),
            CaptureValue::Bool(true) => out.push_str("true"),
            CaptureValue::Bool(false) => out.push_str("false"),
            CaptureValue::Int(i) => {
                let _ = write!(out, "{i}");
            }
            CaptureValue::Float(f) => {
                if f.is_finite() {
                    let s = f.to_string();
                    out.push_str(&s);
                    if !s.contains('.') && !s.contains(['e', 'E']) {
                        out.push_str(".0");
                    }
                } else {
                    out.push_str("null");
                }
            }
            CaptureValue::Str(s) => write_json_string(out, s),
            CaptureValue::List(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write_json(out);
                }
                out.push(']');
            }
            CaptureValue::Map(map) => {
                out.push('{');
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_json_string(out, k);
                    out.push(':');
                    v.write_json(out);
                }
                out.push('}');
            }
        }
    }

    /// Format as compact RFC 8259 JSON with lexicographically sorted keys.
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        self.write_json(&mut out);
        out
    }
}

impl From<RowValue> for CaptureValue {
    fn from(value: RowValue) -> Self {
        match value {
            RowValue::Null => CaptureValue::Null,
            RowValue::Bool(b) => CaptureValue::Bool(b),
            RowValue::Int(i) => CaptureValue::Int(i),
            RowValue::Float(f) => CaptureValue::Float(f),
            RowValue::Str(s) => CaptureValue::Str(s),
            RowValue::List(xs) => CaptureValue::List(xs.into_iter().map(Into::into).collect()),
        }
    }
}

impl From<bool> for CaptureValue {
    fn from(b: bool) -> Self {
        CaptureValue::Bool(b)
    }
}

impl From<i64> for CaptureValue {
    fn from(i: i64) -> Self {
        CaptureValue::Int(i)
    }
}

impl From<f64> for CaptureValue {
    fn from(f: f64) -> Self {
        CaptureValue::Float(f)
    }
}

impl From<String> for CaptureValue {
    fn from(s: String) -> Self {
        CaptureValue::Str(s)
    }
}

impl From<&str> for CaptureValue {
    fn from(s: &str) -> Self {
        CaptureValue::Str(s.to_string())
    }
}

fn json_value_to_capture(v: JsonValue) -> CaptureValue {
    match v {
        JsonValue::Null => CaptureValue::Null,
        JsonValue::Bool(b) => CaptureValue::Bool(b),
        JsonValue::Num(n) => {
            if let Ok(i) = n.parse::<i64>() {
                CaptureValue::Int(i)
            } else if let Ok(f) = n.parse::<f64>() {
                if f.is_finite() {
                    CaptureValue::Float(f)
                } else {
                    CaptureValue::Null
                }
            } else {
                CaptureValue::Str(n)
            }
        }
        JsonValue::Str(s) => CaptureValue::Str(s),
        JsonValue::Array(items) => {
            CaptureValue::List(items.into_iter().map(json_value_to_capture).collect())
        }
        JsonValue::Object(map) => CaptureValue::Map(
            map.into_iter()
                .map(|(k, val)| (k, json_value_to_capture(val)))
                .collect(),
        ),
    }
}

/// Parse a JSON object string into a context map without requiring `serde_json`.
///
/// Returns `None` if `json` is malformed or not a JSON object.
pub fn parse_context_json(json: &str) -> Option<BTreeMap<String, CaptureValue>> {
    match parse_json(json)? {
        JsonValue::Object(map) => Some(
            map.into_iter()
                .map(|(k, v)| (k, json_value_to_capture(v)))
                .collect(),
        ),
        _ => None,
    }
}

/// Options controlling generic ATX Markdown outline, list, and frontmatter extraction.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkdownOptions {
    /// Extract the first ATX H1 (`# Heading`).
    #[serde(default)]
    pub heading: bool,
    /// Extract the ordered list of ATX H2 headings (`## Section`).
    #[serde(default)]
    pub sections: bool,
    /// Extract top-level unordered list items (`- Item` / `* Item`).
    #[serde(default)]
    pub list_items: bool,
    /// Extract flat key-value YAML frontmatter (`--- ... ---`).
    #[serde(default)]
    pub frontmatter: bool,
}

/// How auto-capture summarizes mutations for paths matching a [`CaptureRule`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureFormat {
    /// Do not auto-capture matching paths.
    Off,
    /// Path + byte length + content hash only. Never embeds file content.
    Blob,
    /// Flat per-field `row.toml` record parsed via [`crate::file_types::record`].
    /// Emits `record.create` / `record.update` / `record.delete`.
    Record,
    /// Generic flat key-value TOML file (capped at [`MAX_KV_TOML_BYTES`]).
    /// Emits `record.create` / `record.update` / `record.delete`.
    KvToml,
    /// Generic Markdown file: optional ATX `# H1`, `## H2` list, top-level unordered list items,
    /// optional YAML frontmatter, and blake3 body hash (never embeds raw prose).
    /// Emits `file.create` / `file.update` / `file.delete`.
    Markdown(MarkdownOptions),
}

/// Declarative capture rule matching tree-relative paths.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureRule {
    /// Glob pattern matched against the relative path (`*` = one segment, `**` = any depth).
    /// First matching rule wins.
    pub pattern: String,
    /// Snapshot extractor and event family for matching paths.
    pub format: CaptureFormat,
    /// Structural keys excluded from diffing (`Record`, `KvToml`, or Markdown frontmatter).
    /// Updates touching only ignored keys emit no event.
    #[serde(default)]
    pub ignore_fields: Vec<String>,
    /// Trailing settle window (ms) to coalesce rapid writes to the same path.
    /// `0` emits immediately on write (or on outermost `end_batch` inside a batch).
    #[serde(default)]
    pub settle_ms: u64,
    /// Upper bound (ms) before a continuously-edited path flushes anyway.
    /// `0` waits until `settle_ms` elapses or an explicit flush occurs.
    #[serde(default)]
    pub max_wait_ms: u64,
}

/// Declarative auto-capture policy registered by an application.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CaptureConfig {
    /// Ordered capture rules; first match wins. Unmatched paths default to [`CaptureFormat::Off`].
    #[serde(default)]
    pub rules: Vec<CaptureRule>,
    /// Per-writer provenance tags merged into every captured event
    /// (e.g. `{"author": "alice", "client": "cli", "clientVersion": "0.1.0"}`).
    /// Reserved envelope keys (`ts`, `device`, `kind`, `scope`) and capture-owned
    /// payload keys are stripped automatically.
    #[serde(default)]
    pub context: BTreeMap<String, CaptureValue>,
}

impl CaptureConfig {
    /// Resolve the active [`CaptureRule`] for `path`, or `None` if `path` is
    /// unconditionally excluded, unmatched, or matched by a [`CaptureFormat::Off`] rule.
    pub fn match_rule(&self, path: &str) -> Option<&CaptureRule> {
        if is_excluded_capture_path(path) {
            return None;
        }
        for rule in &self.rules {
            if glob_match(&rule.pattern, path) {
                return match rule.format {
                    CaptureFormat::Off => None,
                    _ => Some(rule),
                };
            }
        }
        None
    }
}

/// Hardcoded non-overridable security and recursion exclusions.
///
/// Always returns `true` for:
/// - empty paths, leading/trailing slashes, empty segments (`//`), or backslashes,
/// - any dot-leading path segment (`.git/...`, `.riftpipe/...`, `a/.hidden`, `.`, `..`),
/// - event-log paths (`events/**`, `<dir>/events/**`, `events`, `<dir>/events`),
/// - append-only WAL files (`*.wal`).
pub fn is_excluded_capture_path(path: &str) -> bool {
    if path.is_empty() || path.contains('\\') {
        return true;
    }
    if is_event_log_path(path) || path == "events" || path.ends_with("/events") {
        return true;
    }
    if is_wal_path(path) {
        return true;
    }
    path.split('/').any(|seg| seg.is_empty() || seg.starts_with('.'))
}

/// Compact structural snapshot of a `Record` or `KvToml` file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RecordSnapshot {
    pub fields: BTreeMap<String, CaptureValue>,
}

/// Compact outline and body-hash snapshot of a Markdown file (never holds raw prose).
#[derive(Clone, Debug, PartialEq)]
pub struct MarkdownSnapshot {
    pub heading: Option<String>,
    pub sections: Vec<String>,
    pub list_items: Vec<String>,
    pub frontmatter: BTreeMap<String, CaptureValue>,
    pub body_hash: [u8; 32],
    pub bytes: usize,
}

/// Compact size + content-hash snapshot of an opaque blob file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobSnapshot {
    pub bytes: usize,
    pub hash: [u8; 32],
}

/// Format-tagged compact snapshot retained by [`CaptureCoalescer`] or passed to [`diff_snapshots`].
#[derive(Clone, Debug, PartialEq)]
pub enum Snapshot {
    Record(RecordSnapshot),
    KvToml(RecordSnapshot),
    Markdown(MarkdownSnapshot),
    Blob(BlobSnapshot),
}

/// Extract a compact [`Snapshot`] for `bytes` according to `format`.
/// Returns `None` for [`CaptureFormat::Off`].
pub fn extract_snapshot(bytes: &[u8], format: &CaptureFormat) -> Option<Snapshot> {
    match format {
        CaptureFormat::Off => None,
        CaptureFormat::Blob => Some(Snapshot::Blob(extract_blob_snapshot(bytes))),
        CaptureFormat::Record => Some(Snapshot::Record(extract_record_snapshot(bytes))),
        CaptureFormat::KvToml => Some(Snapshot::KvToml(extract_kv_toml_snapshot(bytes))),
        CaptureFormat::Markdown(opts) => {
            Some(Snapshot::Markdown(extract_markdown_snapshot(bytes, opts)))
        }
    }
}

/// Extract a [`RecordSnapshot`] from a flat `row.toml` record using [`crate::file_types::record`].
pub fn extract_record_snapshot(bytes: &[u8]) -> RecordSnapshot {
    let parsed = record::parse(bytes);
    let mut fields = BTreeMap::new();
    for (k, raw) in parsed {
        if let Some(rv) = decode_value(&raw, None) {
            let cv = CaptureValue::from(rv).truncate(MAX_VALUE_CHARS);
            fields.insert(k, cv);
        }
    }
    RecordSnapshot { fields }
}

/// Extract a [`RecordSnapshot`] from a flat key-value TOML file.
///
/// Files larger than [`MAX_KV_TOML_BYTES`] (8 KiB) return an empty snapshot so
/// oversized files never bloat memory or event logs. Only top-level `key = value`
/// pairs before any `[table]` header are parsed.
pub fn extract_kv_toml_snapshot(bytes: &[u8]) -> RecordSnapshot {
    if bytes.len() > MAX_KV_TOML_BYTES {
        return RecordSnapshot::default();
    }
    let text = String::from_utf8_lossy(bytes);
    let mut fields = BTreeMap::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // Stop at the first TOML table header so nested tables cannot collide keys.
        if line.starts_with('[') {
            break;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        if key.is_empty() || key.starts_with('#') {
            continue;
        }
        let val_str = strip_inline_comment(v.trim());
        if val_str.is_empty() {
            continue;
        }
        let cv = decode_kv_toml_value(val_str).truncate(MAX_VALUE_CHARS);
        fields.insert(key.to_string(), cv);
    }
    RecordSnapshot { fields }
}

/// Extract a [`MarkdownSnapshot`] (ATX `# H1`, `## H2`, top-level unordered list items,
/// optional YAML frontmatter, blake3 body hash, and byte length).
///
/// Headings and list items inside fenced code blocks (` ``` ` / `~~~`) are ignored. Lines
/// captured as structured metadata (frontmatter when `opts.frontmatter`, first `# H1` when
/// `opts.heading`, `## H2` lines when `opts.sections`, and top-level `- ` / `* ` lines when
/// `opts.list_items`) are excluded from `body_hash` so outline- or list-only edits do not report
/// `bodyChanged: true`.
pub fn extract_markdown_snapshot(bytes: &[u8], opts: &MarkdownOptions) -> MarkdownSnapshot {
    let text = String::from_utf8_lossy(bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);

    let (frontmatter, body_text) = if opts.frontmatter {
        split_yaml_frontmatter(text)
    } else {
        (BTreeMap::new(), text)
    };

    let mut heading: Option<String> = None;
    let mut sections: Vec<String> = Vec::new();
    let mut list_items: Vec<String> = Vec::new();
    let mut body_hasher = blake3::Hasher::new();
    let mut fence: Option<(u8, usize)> = None;

    let mut has_body = false;
    let mut pending_blanks: usize = 0;
    let mut after_stripped_heading = false;

    for raw_line in body_text.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some((fch, flen)) = fence {
            if is_closing_fence(line, fch, flen) {
                fence = None;
            }
            body_hasher.update(line.as_bytes());
            body_hasher.update(b"\n");
            continue;
        }
        if let Some(opened) = parse_opening_fence(line) {
            if has_body {
                for _ in 0..pending_blanks {
                    body_hasher.update(b"\n");
                }
            }
            pending_blanks = 0;
            after_stripped_heading = false;
            has_body = true;
            fence = Some(opened);
            body_hasher.update(line.as_bytes());
            body_hasher.update(b"\n");
            continue;
        }

        if let Some((level, title)) = parse_atx_heading(line) {
            if level == 1 && opts.heading && heading.is_none() {
                if !title.is_empty() {
                    heading = Some(truncate_chars(title, MAX_HEADING_CHARS));
                }
                after_stripped_heading = true;
                continue;
            }
            if level == 2 && opts.sections {
                if !title.is_empty() && sections.len() < MAX_SECTIONS {
                    sections.push(truncate_chars(title, MAX_SECTION_CHARS));
                }
                after_stripped_heading = true;
                continue;
            }
        }

        if opts.list_items {
            if let Some(rest) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
                let item = rest.trim();
                if !item.is_empty() {
                    if list_items.len() < MAX_LIST_ITEMS {
                        list_items.push(truncate_chars(item, MAX_LIST_ITEM_CHARS));
                    }
                    after_stripped_heading = true;
                    continue;
                }
            }
        }

        if line.trim().is_empty() {
            if !after_stripped_heading && has_body {
                pending_blanks += 1;
            }
            continue;
        }

        if has_body {
            for _ in 0..pending_blanks {
                body_hasher.update(b"\n");
            }
        }
        pending_blanks = 0;
        after_stripped_heading = false;
        has_body = true;
        body_hasher.update(line.as_bytes());
        body_hasher.update(b"\n");
    }

    MarkdownSnapshot {
        heading,
        sections,
        list_items,
        frontmatter,
        body_hash: *body_hasher.finalize().as_bytes(),
        bytes: bytes.len(),
    }
}

/// Extract a [`BlobSnapshot`] (byte length + blake3 content hash).
pub fn extract_blob_snapshot(bytes: &[u8]) -> BlobSnapshot {
    BlobSnapshot {
        bytes: bytes.len(),
        hash: *blake3::hash(bytes).as_bytes(),
    }
}

/// One auto-captured event ready to serialize into `[<log_dir>/]events/<device>.jsonl`.
#[derive(Clone, Debug, PartialEq)]
pub struct CapturedEvent {
    /// Target log directory (`""` for tree root, or `"<subdir>"`).
    pub log_dir: String,
    /// Event kind (`record.create`, `record.update`, `record.delete`,
    /// `file.create`, `file.update`, `file.delete`).
    pub kind: &'static str,
    /// Tree-relative (or log-dir-relative) path of the mutated file.
    pub path: String,
    /// Optional batch identifier for multi-file atomic operations.
    pub batch: Option<String>,
    /// Format-specific event payload fields.
    pub payload: BTreeMap<String, CaptureValue>,
    /// Per-writer provenance context tags.
    pub context: BTreeMap<String, CaptureValue>,
}

impl CapturedEvent {
    /// Serialize the event's data object (excluding `ts`, `device`, `kind`) as
    /// compact sorted-key JSON suitable for [`crate::sync::events::event_line`].
    pub fn data_json(&self) -> String {
        let mut obj = BTreeMap::new();
        for (k, v) in &self.context {
            if RESERVED_FIELDS.contains(&k.as_str())
                || k == "path"
                || k == "batch"
                || self.payload.contains_key(k)
            {
                continue;
            }
            obj.insert(k.clone(), v.clone());
        }
        obj.insert("path".to_string(), CaptureValue::Str(self.path.clone()));
        if let Some(batch) = &self.batch {
            obj.insert("batch".to_string(), CaptureValue::Str(batch.clone()));
        }
        for (k, v) in &self.payload {
            if RESERVED_FIELDS.contains(&k.as_str()) {
                continue;
            }
            obj.insert(k.clone(), v.clone());
        }
        CaptureValue::Map(obj).to_json()
    }

    /// Format as one complete JSONL event line (`{ts, device, kind, ...}`) via
    /// [`crate::sync::events::event_line`].
    pub fn to_event_line(&self, ts: &str, device: &str) -> String {
        event_line(ts, device, self.kind, &self.data_json())
    }
}

/// Pure diff engine: compare `before` and `after` snapshots under `rule` and
/// produce a [`CapturedEvent`], or `None` if the mutation is a no-op or only
/// changed keys listed in `rule.ignore_fields`.
pub fn diff_snapshots(
    before: Option<&Snapshot>,
    after: Option<&Snapshot>,
    rule: &CaptureRule,
    log_dir: &str,
    path: &str,
    batch: Option<String>,
    context: &BTreeMap<String, CaptureValue>,
) -> Option<CapturedEvent> {
    let (kind, payload) = match (before, after) {
        (None, None) => return None,

        // Record / KvToml
        (None, Some(Snapshot::Record(a) | Snapshot::KvToml(a))) => {
            let fields = filter_and_cap_fields(&a.fields, &rule.ignore_fields);
            let mut payload = BTreeMap::new();
            payload.insert("fields".to_string(), CaptureValue::Map(fields));
            (KIND_RECORD_CREATE, payload)
        }
        (
            Some(Snapshot::Record(b) | Snapshot::KvToml(b)),
            Some(Snapshot::Record(a) | Snapshot::KvToml(a)),
        ) => {
            let payload = diff_field_maps(&b.fields, &a.fields, &rule.ignore_fields)?;
            (KIND_RECORD_UPDATE, payload)
        }
        (Some(Snapshot::Record(b) | Snapshot::KvToml(b)), None) => {
            let fields = filter_and_cap_fields(&b.fields, &rule.ignore_fields);
            let mut payload = BTreeMap::new();
            payload.insert("fields".to_string(), CaptureValue::Map(fields));
            (KIND_RECORD_DELETE, payload)
        }

        // Markdown
        (None, Some(Snapshot::Markdown(a))) => {
            let opts = markdown_opts_for(&rule.format);
            let mut payload = BTreeMap::new();
            payload.insert("bytes".to_string(), CaptureValue::Int(a.bytes as i64));
            if opts.heading {
                if let Some(h) = &a.heading {
                    payload.insert("heading".to_string(), CaptureValue::Str(h.clone()));
                }
            }
            if opts.sections && !a.sections.is_empty() {
                payload.insert(
                    "sections".to_string(),
                    CaptureValue::List(
                        a.sections
                            .iter()
                            .cloned()
                            .map(CaptureValue::Str)
                            .collect(),
                    ),
                );
            }
            if opts.list_items && !a.list_items.is_empty() {
                payload.insert(
                    "listItems".to_string(),
                    CaptureValue::List(
                        a.list_items
                            .iter()
                            .cloned()
                            .map(CaptureValue::Str)
                            .collect(),
                    ),
                );
            }
            if opts.frontmatter {
                let fm = filter_and_cap_fields(&a.frontmatter, &rule.ignore_fields);
                if !fm.is_empty() {
                    payload.insert("frontmatter".to_string(), CaptureValue::Map(fm));
                }
            }
            (KIND_FILE_CREATE, payload)
        }
        (Some(Snapshot::Markdown(b)), Some(Snapshot::Markdown(a))) => {
            let opts = markdown_opts_for(&rule.format);
            let mut payload = BTreeMap::new();
            if opts.heading && b.heading != a.heading {
                let mut diff = BTreeMap::new();
                if let Some(from) = &b.heading {
                    diff.insert("from".to_string(), CaptureValue::Str(from.clone()));
                }
                if let Some(to) = &a.heading {
                    diff.insert("to".to_string(), CaptureValue::Str(to.clone()));
                }
                payload.insert("heading".to_string(), CaptureValue::Map(diff));
            }
            if opts.sections && b.sections != a.sections {
                let mut diff = BTreeMap::new();
                diff.insert(
                    "from".to_string(),
                    CaptureValue::List(
                        b.sections
                            .iter()
                            .cloned()
                            .map(CaptureValue::Str)
                            .collect(),
                    ),
                );
                diff.insert(
                    "to".to_string(),
                    CaptureValue::List(
                        a.sections
                            .iter()
                            .cloned()
                            .map(CaptureValue::Str)
                            .collect(),
                    ),
                );
                payload.insert("sections".to_string(), CaptureValue::Map(diff));
            }
            if opts.list_items && b.list_items != a.list_items {
                let mut diff = BTreeMap::new();
                diff.insert(
                    "from".to_string(),
                    CaptureValue::List(
                        b.list_items
                            .iter()
                            .cloned()
                            .map(CaptureValue::Str)
                            .collect(),
                    ),
                );
                diff.insert(
                    "to".to_string(),
                    CaptureValue::List(
                        a.list_items
                            .iter()
                            .cloned()
                            .map(CaptureValue::Str)
                            .collect(),
                    ),
                );
                payload.insert("listItems".to_string(), CaptureValue::Map(diff));
            }
            if opts.frontmatter {
                if let Some(fm_diff) =
                    diff_field_maps(&b.frontmatter, &a.frontmatter, &rule.ignore_fields)
                {
                    payload.insert("frontmatter".to_string(), CaptureValue::Map(fm_diff));
                }
            }
            if b.body_hash != a.body_hash {
                payload.insert("bodyChanged".to_string(), CaptureValue::Bool(true));
            }
            if payload.is_empty() {
                return None;
            }
            (KIND_FILE_UPDATE, payload)
        }
        (Some(Snapshot::Markdown(b)), None) => {
            let opts = markdown_opts_for(&rule.format);
            let mut payload = BTreeMap::new();
            if opts.heading {
                if let Some(h) = &b.heading {
                    payload.insert("heading".to_string(), CaptureValue::Str(h.clone()));
                }
            }
            if opts.sections && !b.sections.is_empty() {
                payload.insert(
                    "sections".to_string(),
                    CaptureValue::List(
                        b.sections
                            .iter()
                            .cloned()
                            .map(CaptureValue::Str)
                            .collect(),
                    ),
                );
            }
            if opts.list_items && !b.list_items.is_empty() {
                payload.insert(
                    "listItems".to_string(),
                    CaptureValue::List(
                        b.list_items
                            .iter()
                            .cloned()
                            .map(CaptureValue::Str)
                            .collect(),
                    ),
                );
            }
            (KIND_FILE_DELETE, payload)
        }

        // Blob
        (None, Some(Snapshot::Blob(a))) => {
            let mut payload = BTreeMap::new();
            payload.insert("bytes".to_string(), CaptureValue::Int(a.bytes as i64));
            (KIND_FILE_CREATE, payload)
        }
        (Some(Snapshot::Blob(b)), Some(Snapshot::Blob(a))) => {
            if b.hash == a.hash {
                return None;
            }
            let mut payload = BTreeMap::new();
            payload.insert("bytes".to_string(), CaptureValue::Int(a.bytes as i64));
            payload.insert("changed".to_string(), CaptureValue::Bool(true));
            (KIND_FILE_UPDATE, payload)
        }
        (Some(Snapshot::Blob(_)), None) => (KIND_FILE_DELETE, BTreeMap::new()),

        // Mismatched snapshot variants (e.g. rule format changed mid-flight): treat as no-op.
        _ => return None,
    };

    Some(CapturedEvent {
        log_dir: log_dir.to_string(),
        kind,
        path: path.to_string(),
        batch,
        payload,
        context: context.clone(),
    })
}

/// Immediate outcome of [`CaptureCoalescer::record_write`] or [`CaptureCoalescer::record_delete`].
#[derive(Clone, Debug, PartialEq)]
pub enum CaptureAction {
    /// Path was excluded/unmatched, diff was a no-op, or event was buffered in an open batch.
    None,
    /// Emit this event immediately (`settle_ms == 0` and not inside an open batch).
    EmitNow(CapturedEvent),
    /// Event is pending in the coalescer; caller should arm a wake timer for `due_ms`.
    ScheduleWake(u64),
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct PendingKey {
    scope: String,
    log_dir: String,
    path: String,
}

#[derive(Clone, Debug, PartialEq)]
struct PendingEntry {
    rule: CaptureRule,
    baseline: Option<Snapshot>,
    latest: Option<Snapshot>,
    context: BTreeMap<String, CaptureValue>,
    first_ms: u64,
    due_ms: u64,
}

#[derive(Clone, Debug, PartialEq)]
struct ActiveBatch {
    id: String,
    depth: usize,
    buffered: Vec<CapturedEvent>,
}

/// Pure, sans-I/O coalescing and batching state machine for auto-captured events.
///
/// Driven entirely by explicit `now_ms: u64` timestamps and scope identifiers.
#[derive(Clone, Debug, Default)]
pub struct CaptureCoalescer {
    pending: BTreeMap<PendingKey, PendingEntry>,
    batches: BTreeMap<String, ActiveBatch>,
    next_batch_seq: u64,
}

impl CaptureCoalescer {
    /// Create an empty coalescer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of currently unsettled pending paths across all scopes.
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Sorted, deduplicated scope identifiers that currently have pending
    /// unsettled entries or an open batch.
    pub fn pending_scopes(&self) -> Vec<String> {
        let mut scopes = BTreeSet::new();
        for key in self.pending.keys() {
            scopes.insert(key.scope.clone());
        }
        for scope in self.batches.keys() {
            scopes.insert(scope.clone());
        }
        scopes.into_iter().collect()
    }

    /// Earliest `due_ms` among pending entries for `scope`, if any.
    pub fn next_due_ms(&self, scope: &str) -> Option<u64> {
        self.pending
            .iter()
            .filter(|(k, _)| k.scope == scope)
            .map(|(_, entry)| entry.due_ms)
            .min()
    }

    /// Begin a multi-file batch in `scope` and return its batch token.
    ///
    /// Nested calls for the same `scope` are re-entrant and return the outer
    /// batch token; buffered events flush only when the outermost
    /// [`Self::end_batch`] completes.
    pub fn begin_batch(&mut self, scope: &str) -> String {
        if let Some(active) = self.batches.get_mut(scope) {
            active.depth += 1;
            return active.id.clone();
        }
        self.next_batch_seq += 1;
        let id = format!("b{}", self.next_batch_seq);
        self.batches.insert(
            scope.to_string(),
            ActiveBatch {
                id: id.clone(),
                depth: 1,
                buffered: Vec::new(),
            },
        );
        id
    }

    /// End a batch previously opened with [`Self::begin_batch`].
    ///
    /// Returns the buffered [`CapturedEvent`]s (in operation order, all stamped
    /// with the batch token) when the outermost batch closes. Returns an empty
    /// `Vec` for inner nested closes or mismatched/unknown tokens.
    pub fn end_batch(&mut self, scope: &str, token: &str) -> Vec<CapturedEvent> {
        let Some(active) = self.batches.get_mut(scope) else {
            return Vec::new();
        };
        if active.id != token {
            return Vec::new();
        }
        active.depth = active.depth.saturating_sub(1);
        if active.depth > 0 {
            return Vec::new();
        }
        self.batches
            .remove(scope)
            .map(|b| b.buffered)
            .unwrap_or_default()
    }

    /// Record a local file write (`before_bytes` = `None` for newly created files).
    #[allow(clippy::too_many_arguments)]
    pub fn record_write(
        &mut self,
        config: &CaptureConfig,
        scope: &str,
        log_dir: &str,
        path: &str,
        before_bytes: Option<&[u8]>,
        after_bytes: &[u8],
        now_ms: u64,
    ) -> CaptureAction {
        let Some(rule) = config.match_rule(path) else {
            return CaptureAction::None;
        };
        let Some(after) = extract_snapshot(after_bytes, &rule.format) else {
            return CaptureAction::None;
        };
        let key = PendingKey {
            scope: scope.to_string(),
            log_dir: log_dir.to_string(),
            path: path.to_string(),
        };

        // Inside an active batch: resolve any prior unsettled baseline for this path,
        // diff immediately, and buffer the event under the active batch token.
        if let Some(active) = self.batches.get_mut(scope) {
            let baseline = if let Some(prev) = self.pending.remove(&key) {
                prev.baseline
            } else {
                before_bytes.and_then(|b| extract_snapshot(b, &rule.format))
            };
            if let Some(ev) = diff_snapshots(
                baseline.as_ref(),
                Some(&after),
                rule,
                log_dir,
                path,
                Some(active.id.clone()),
                &config.context,
            ) {
                active.buffered.push(ev);
            }
            return CaptureAction::None;
        }

        // Immediate emission when settle_ms == 0.
        if rule.settle_ms == 0 {
            let baseline = if let Some(prev) = self.pending.remove(&key) {
                prev.baseline
            } else {
                before_bytes.and_then(|b| extract_snapshot(b, &rule.format))
            };
            return match diff_snapshots(
                baseline.as_ref(),
                Some(&after),
                rule,
                log_dir,
                path,
                None,
                &config.context,
            ) {
                Some(ev) => CaptureAction::EmitNow(ev),
                None => CaptureAction::None,
            };
        }

        // Coalesced write (settle_ms > 0).
        if let Some(entry) = self.pending.get_mut(&key) {
            entry.latest = Some(after);
            entry.context = config.context.clone();
            entry.rule = rule.clone();
            entry.due_ms = compute_due_ms(entry.first_ms, now_ms, rule.settle_ms, rule.max_wait_ms);
            return CaptureAction::ScheduleWake(entry.due_ms);
        }

        let baseline = before_bytes.and_then(|b| extract_snapshot(b, &rule.format));
        // Skip scheduling a wake timer if the first write is already a no-op.
        if diff_snapshots(
            baseline.as_ref(),
            Some(&after),
            rule,
            log_dir,
            path,
            None,
            &config.context,
        )
        .is_none()
        {
            return CaptureAction::None;
        }

        let due_ms = compute_due_ms(now_ms, now_ms, rule.settle_ms, rule.max_wait_ms);
        self.pending.insert(
            key,
            PendingEntry {
                rule: rule.clone(),
                baseline,
                latest: Some(after),
                context: config.context.clone(),
                first_ms: now_ms,
                due_ms,
            },
        );
        CaptureAction::ScheduleWake(due_ms)
    }

    /// Record a local file deletion (`before_bytes` = bytes present immediately before delete).
    #[allow(clippy::too_many_arguments)]
    pub fn record_delete(
        &mut self,
        config: &CaptureConfig,
        scope: &str,
        log_dir: &str,
        path: &str,
        before_bytes: Option<&[u8]>,
        _now_ms: u64,
    ) -> CaptureAction {
        let Some(rule) = config.match_rule(path) else {
            return CaptureAction::None;
        };
        let key = PendingKey {
            scope: scope.to_string(),
            log_dir: log_dir.to_string(),
            path: path.to_string(),
        };

        // If a pending unsettled entry exists for this path:
        // - If baseline was None (created then deleted within settle_ms), cancel cleanly.
        // - If baseline was Some, emit delete using the latest known snapshot metadata.
        let delete_snap = if let Some(prev) = self.pending.remove(&key) {
            if prev.baseline.is_none() {
                return CaptureAction::None;
            }
            prev.latest.or(prev.baseline)
        } else {
            before_bytes.and_then(|b| extract_snapshot(b, &rule.format))
        };

        let Some(snap) = delete_snap else {
            return CaptureAction::None;
        };

        if let Some(active) = self.batches.get_mut(scope) {
            if let Some(ev) = diff_snapshots(
                Some(&snap),
                None,
                rule,
                log_dir,
                path,
                Some(active.id.clone()),
                &config.context,
            ) {
                active.buffered.push(ev);
            }
            return CaptureAction::None;
        }

        match diff_snapshots(
            Some(&snap),
            None,
            rule,
            log_dir,
            path,
            None,
            &config.context,
        ) {
            Some(ev) => CaptureAction::EmitNow(ev),
            None => CaptureAction::None,
        }
    }

    /// Drop any pending entries and open batches belonging to scopes other than
    /// `active_scope`, then drain and emit all pending entries in `active_scope`
    /// with `due_ms <= now_ms`.
    pub fn poll_due(&mut self, active_scope: &str, now_ms: u64) -> Vec<CapturedEvent> {
        self.drop_other_scopes(active_scope);
        let due_keys: Vec<PendingKey> = self
            .pending
            .iter()
            .filter(|(k, entry)| k.scope == active_scope && entry.due_ms <= now_ms)
            .map(|(k, _)| k.clone())
            .collect();
        self.drain_keys(due_keys)
    }

    /// Immediately flush all pending unsettled entries for `scope` (e.g. before
    /// switching scopes or hiding the application).
    pub fn flush_scope(&mut self, scope: &str) -> Vec<CapturedEvent> {
        let keys: Vec<PendingKey> = self
            .pending
            .keys()
            .filter(|k| k.scope == scope)
            .cloned()
            .collect();
        self.drain_keys(keys)
    }

    /// Drain and return any buffered events from an open batch in `scope`
    /// (e.g., when switching scopes before `end_batch` was called).
    pub fn drain_batches(&mut self, scope: &str) -> Vec<CapturedEvent> {
        self.batches
            .remove(scope)
            .map(|b| b.buffered)
            .unwrap_or_default()
    }

    /// Drop all pending entries and open batches whose scope does not match `active_scope`.
    pub fn drop_other_scopes(&mut self, active_scope: &str) {
        self.pending.retain(|k, _| k.scope == active_scope);
        self.batches.retain(|s, _| s == active_scope);
    }

    fn drain_keys(&mut self, keys: Vec<PendingKey>) -> Vec<CapturedEvent> {
        let mut out = Vec::new();
        for key in keys {
            if let Some(entry) = self.pending.remove(&key) {
                if let Some(ev) = diff_snapshots(
                    entry.baseline.as_ref(),
                    entry.latest.as_ref(),
                    &entry.rule,
                    &key.log_dir,
                    &key.path,
                    None,
                    &entry.context,
                ) {
                    out.push(ev);
                }
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------------------

fn compute_due_ms(first_ms: u64, now_ms: u64, settle_ms: u64, max_wait_ms: u64) -> u64 {
    let target = now_ms.saturating_add(settle_ms);
    if max_wait_ms > 0 {
        target.min(first_ms.saturating_add(max_wait_ms))
    } else {
        target
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    match s.char_indices().nth(max_chars) {
        Some((idx, _)) => s[..idx].to_string(),
        None => s.to_string(),
    }
}

fn markdown_opts_for(format: &CaptureFormat) -> MarkdownOptions {
    match format {
        CaptureFormat::Markdown(opts) => opts.clone(),
        _ => MarkdownOptions::default(),
    }
}

fn filter_and_cap_fields(
    fields: &BTreeMap<String, CaptureValue>,
    ignore_fields: &[String],
) -> BTreeMap<String, CaptureValue> {
    let mut out = BTreeMap::new();
    for (k, v) in fields {
        if out.len() >= MAX_FIELDS_PER_EVENT {
            break;
        }
        if ignore_fields.iter().any(|ig| ig == k) {
            continue;
        }
        out.insert(k.clone(), v.truncate(MAX_VALUE_CHARS));
    }
    out
}

fn diff_field_maps(
    before: &BTreeMap<String, CaptureValue>,
    after: &BTreeMap<String, CaptureValue>,
    ignore_fields: &[String],
) -> Option<BTreeMap<String, CaptureValue>> {
    let mut set = BTreeMap::new();
    let mut removed = BTreeMap::new();
    let mut count = 0usize;

    for (k, after_v) in after {
        if count >= MAX_FIELDS_PER_EVENT {
            break;
        }
        if ignore_fields.iter().any(|ig| ig == k) {
            continue;
        }
        match before.get(k) {
            None => {
                let mut change = BTreeMap::new();
                change.insert("to".to_string(), after_v.truncate(MAX_VALUE_CHARS));
                set.insert(k.clone(), CaptureValue::Map(change));
                count += 1;
            }
            Some(before_v) if before_v != after_v => {
                let mut change = BTreeMap::new();
                change.insert("from".to_string(), before_v.truncate(MAX_VALUE_CHARS));
                change.insert("to".to_string(), after_v.truncate(MAX_VALUE_CHARS));
                set.insert(k.clone(), CaptureValue::Map(change));
                count += 1;
            }
            Some(_) => {}
        }
    }

    for (k, before_v) in before {
        if count >= MAX_FIELDS_PER_EVENT {
            break;
        }
        if ignore_fields.iter().any(|ig| ig == k) {
            continue;
        }
        if !after.contains_key(k) {
            removed.insert(k.clone(), before_v.truncate(MAX_VALUE_CHARS));
            count += 1;
        }
    }

    if set.is_empty() && removed.is_empty() {
        return None;
    }

    let mut payload = BTreeMap::new();
    if !set.is_empty() {
        payload.insert("set".to_string(), CaptureValue::Map(set));
    }
    if !removed.is_empty() {
        payload.insert("removed".to_string(), CaptureValue::Map(removed));
    }
    Some(payload)
}

fn strip_inline_comment(s: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '#' => return s[..idx].trim_end(),
            _ => {}
        }
    }
    s.trim_end()
}

fn decode_kv_toml_value(raw: &str) -> CaptureValue {
    let s = raw.trim();
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        // TOML literal string: no escape processing.
        return CaptureValue::Str(s[1..s.len() - 1].to_string());
    }
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        return decode_value(s, None)
            .map(CaptureValue::from)
            .unwrap_or_else(|| CaptureValue::Str(s.to_string()));
    }
    // Support TOML numeric underscore separators (e.g. 1_000, 3.14_15).
    if s.contains('_') && s.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.' | b'_' | b'e' | b'E')) {
        let compact: String = s.chars().filter(|&c| c != '_').collect();
        if let Some(rv) = decode_value(&compact, None) {
            if matches!(rv, RowValue::Int(_) | RowValue::Float(_)) {
                return CaptureValue::from(rv);
            }
        }
    }
    decode_value(s, None)
        .map(CaptureValue::from)
        .unwrap_or_else(|| CaptureValue::Str(s.to_string()))
}

fn split_yaml_frontmatter(text: &str) -> (BTreeMap<String, CaptureValue>, &str) {
    let Some((first_line, rest)) = split_first_line(text) else {
        return (BTreeMap::new(), text);
    };
    if first_line.trim_end_matches([' ', '\t']) != "---" {
        return (BTreeMap::new(), text);
    }

    let mut offset = 0usize;
    let mut found_end: Option<(usize, usize)> = None;
    let mut cursor = rest;
    while !cursor.is_empty() {
        let (line, after) = match split_first_line(cursor) {
            Some(pair) => pair,
            None => (cursor, ""),
        };
        let line_len = cursor.len() - after.len();
        let trimmed = line.trim_end_matches([' ', '\t']);
        if trimmed == "---" || trimmed == "..." {
            found_end = Some((offset, offset + line_len));
            break;
        }
        offset += line_len;
        cursor = after;
    }

    let Some((fm_end, body_start)) = found_end else {
        return (BTreeMap::new(), text);
    };
    let fm_block = &rest[..fm_end];
    let body = &rest[body_start..];
    if fm_block.len() > MAX_FRONTMATTER_BYTES {
        return (BTreeMap::new(), body);
    }

    let mut fields = BTreeMap::new();
    for raw_line in fm_block.lines() {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        // Flat top-level keys only: skip blank, comment, and indented nested lines.
        if line.is_empty() || line.starts_with([' ', '\t', '#']) {
            continue;
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim();
        if key.is_empty() {
            continue;
        }
        let val_str = strip_inline_comment(v.trim());
        let cv = if val_str.is_empty() || val_str == "null" || val_str == "~" {
            CaptureValue::Null
        } else {
            decode_kv_toml_value(val_str).truncate(MAX_VALUE_CHARS)
        };
        fields.insert(key.to_string(), cv);
    }
    (fields, body)
}

fn split_first_line(s: &str) -> Option<(&str, &str)> {
    let idx = s.find('\n')?;
    let line = s[..idx].strip_suffix('\r').unwrap_or(&s[..idx]);
    Some((line, &s[idx + 1..]))
}

fn parse_opening_fence(line: &str) -> Option<(u8, usize)> {
    let trimmed = strip_up_to_3_spaces(line)?;
    let bytes = trimmed.as_bytes();
    let first = *bytes.first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let count = bytes.iter().take_while(|&&b| b == first).count();
    if count < 3 {
        return None;
    }
    // CommonMark: backtick info strings cannot contain backticks.
    if first == b'`' && bytes[count..].contains(&b'`') {
        return None;
    }
    Some((first, count))
}

fn is_closing_fence(line: &str, fch: u8, flen: usize) -> bool {
    let Some(trimmed) = strip_up_to_3_spaces(line) else {
        return false;
    };
    let bytes = trimmed.as_bytes();
    let count = bytes.iter().take_while(|&&b| b == fch).count();
    count >= flen && bytes[count..].iter().all(|&b| b == b' ' || b == b'\t')
}

fn strip_up_to_3_spaces(line: &str) -> Option<&str> {
    let spaces = line.bytes().take_while(|&b| b == b' ').count();
    if spaces > 3 {
        return None;
    }
    Some(&line[spaces..])
}

fn parse_atx_heading(line: &str) -> Option<(usize, &str)> {
    let trimmed = strip_up_to_3_spaces(line)?;
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    let mut title = rest.trim();
    // Strip optional closing ATX `#` sequence preceded by space or tab.
    let without_hashes = title.trim_end_matches('#');
    if without_hashes.len() < title.len()
        && (without_hashes.is_empty() || without_hashes.ends_with([' ', '\t']))
    {
        title = without_hashes.trim_end();
    }
    Some((hashes, title))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_context() -> BTreeMap<String, CaptureValue> {
        let mut ctx = BTreeMap::new();
        ctx.insert("client".to_string(), "web".into());
        ctx.insert("clientVersion".to_string(), "0.2.0".into());
        ctx
    }

    fn sample_config() -> CaptureConfig {
        CaptureConfig {
            rules: vec![
                CaptureRule {
                    pattern: "items/private/*".to_string(),
                    format: CaptureFormat::Off,
                    ignore_fields: vec![],
                    settle_ms: 0,
                    max_wait_ms: 0,
                },
                CaptureRule {
                    pattern: "items/*/row.toml".to_string(),
                    format: CaptureFormat::Record,
                    ignore_fields: vec!["rank".to_string()],
                    settle_ms: 0,
                    max_wait_ms: 0,
                },
                CaptureRule {
                    pattern: "items/*/doc.md".to_string(),
                    format: CaptureFormat::Markdown(MarkdownOptions {
                        heading: true,
                        sections: false,
                        list_items: false,
                        frontmatter: false,
                    }),
                    ignore_fields: vec![],
                    settle_ms: 1_500,
                    max_wait_ms: 5_000,
                },
                CaptureRule {
                    pattern: "items/*/notes/*.md".to_string(),
                    format: CaptureFormat::Blob,
                    ignore_fields: vec![],
                    settle_ms: 0,
                    max_wait_ms: 0,
                },
                CaptureRule {
                    pattern: "items/*/files/*".to_string(),
                    format: CaptureFormat::Blob,
                    ignore_fields: vec![],
                    settle_ms: 0,
                    max_wait_ms: 0,
                },
                CaptureRule {
                    pattern: "index.md".to_string(),
                    format: CaptureFormat::Markdown(MarkdownOptions {
                        heading: true,
                        sections: true,
                        list_items: false,
                        frontmatter: false,
                    }),
                    ignore_fields: vec![],
                    settle_ms: 0,
                    max_wait_ms: 0,
                },
                CaptureRule {
                    pattern: "meta.toml".to_string(),
                    format: CaptureFormat::KvToml,
                    ignore_fields: vec![],
                    settle_ms: 0,
                    max_wait_ms: 0,
                },
            ],
            context: sample_context(),
        }
    }

    #[test]
    fn glob_match_covers_single_and_recursive_wildcards() {
        assert!(glob_match("items/*/row.toml", "items/abc/row.toml"));
        assert!(!glob_match("items/*/row.toml", "items/a/b/row.toml"));
        assert!(glob_match("items/**/row.toml", "items/row.toml"));
        assert!(glob_match("items/**/row.toml", "items/a/b/row.toml"));
        assert!(glob_match("events/**", "events/dev.jsonl"));
        assert!(glob_match("events/**", "events/sub/dev.jsonl"));
        assert!(glob_match("index.md", "index.md"));
        assert!(!glob_match("index.md", "sub/index.md"));
    }

    #[test]
    fn hardcoded_exclusions_override_catchall_rules() {
        let catchall = CaptureConfig {
            rules: vec![CaptureRule {
                pattern: "**".to_string(),
                format: CaptureFormat::Blob,
                ignore_fields: vec![],
                settle_ms: 0,
                max_wait_ms: 0,
            }],
            context: BTreeMap::new(),
        };

        for excluded in [
            "",
            "events/abc.jsonl",
            "events/abc.000001.jsonl",
            "sub/events/abc.jsonl",
            "a/b/events/abc.jsonl",
            "events",
            "sub/events",
            "stream.wal",
            "dir/stream.wal",
            ".git/HEAD",
            ".riftpipe/state",
            ".riftpipe-sync/abc",
            "items/.hidden/row.toml",
            "items/abc/.secret",
            "../escape.md",
            "/leading/slash.md",
            "trailing/slash/",
            "double//slash.md",
            "win\\path.md",
        ] {
            assert!(
                is_excluded_capture_path(excluded),
                "expected excluded: {excluded:?}"
            );
            assert!(
                catchall.match_rule(excluded).is_none(),
                "catchall rule must not match excluded path: {excluded:?}"
            );
        }

        assert!(!is_excluded_capture_path("items/id1/row.toml"));
        assert!(catchall.match_rule("items/id1/row.toml").is_some());
    }

    #[test]
    fn first_matching_rule_wins_including_off() {
        let cfg = sample_config();
        assert!(cfg.match_rule("items/private/row.toml").is_none());
        assert!(cfg.match_rule("items/private/doc.md").is_none());
        assert_eq!(
            cfg.match_rule("items/id1/row.toml").map(|r| &r.format),
            Some(&CaptureFormat::Record)
        );
        assert!(cfg.match_rule("unmatched/file.txt").is_none());
    }

    #[test]
    fn record_create_update_delete_and_ignore_fields() {
        let cfg = sample_config();
        let rule = cfg.match_rule("items/id1/row.toml").unwrap();

        let v1 = extract_snapshot(
            b"status = \"open\"\nrank = 10\ndone = false\nflag_a = true\n",
            &rule.format,
        )
        .unwrap();
        let created = diff_snapshots(
            None,
            Some(&v1),
            rule,
            "",
            "items/id1/row.toml",
            Some("b1".into()),
            &cfg.context,
        )
        .unwrap();
        assert_eq!(created.kind, KIND_RECORD_CREATE);
        // `rank` is in ignore_fields so it must be absent from `fields`.
        assert_eq!(
            created.data_json(),
            r#"{"batch":"b1","client":"web","clientVersion":"0.2.0","fields":{"done":false,"flag_a":true,"status":"open"},"path":"items/id1/row.toml"}"#
        );

        // Changing ONLY an ignored field (`rank`) emits nothing.
        let v1_reranked = extract_snapshot(
            b"status = \"open\"\nrank = 99\ndone = false\nflag_a = true\n",
            &rule.format,
        )
        .unwrap();
        assert!(diff_snapshots(
            Some(&v1),
            Some(&v1_reranked),
            rule,
            "",
            "items/id1/row.toml",
            None,
            &cfg.context,
        )
        .is_none());

        // Update: modify `status`, add `owner`, remove `flag_a`, ignore `rank`.
        let v2 = extract_snapshot(
            b"status = \"active\"\nrank = 100\ndone = false\nowner = \"alice\"\n",
            &rule.format,
        )
        .unwrap();
        let updated = diff_snapshots(
            Some(&v1_reranked),
            Some(&v2),
            rule,
            "",
            "items/id1/row.toml",
            None,
            &cfg.context,
        )
        .unwrap();
        assert_eq!(updated.kind, KIND_RECORD_UPDATE);
        // Newly added key `owner` omits `from`; modified `status` has `from` + `to`; deleted `flag_a` in `removed`.
        assert_eq!(
            updated.data_json(),
            r#"{"client":"web","clientVersion":"0.2.0","path":"items/id1/row.toml","removed":{"flag_a":true},"set":{"owner":{"to":"alice"},"status":{"from":"open","to":"active"}}}"#
        );

        // Delete emits last known non-ignored fields.
        let deleted = diff_snapshots(
            Some(&v2),
            None,
            rule,
            "",
            "items/id1/row.toml",
            Some("b2".into()),
            &cfg.context,
        )
        .unwrap();
        assert_eq!(deleted.kind, KIND_RECORD_DELETE);
        assert_eq!(
            deleted.data_json(),
            r#"{"batch":"b2","client":"web","clientVersion":"0.2.0","fields":{"done":false,"owner":"alice","status":"active"},"path":"items/id1/row.toml"}"#
        );
    }

    #[test]
    fn kv_toml_parses_flat_values_and_enforces_8kib_cap() {
        let raw = br#"
# header comment
name = "Alpha #1" # inline comment
literal = 'raw\npath'
count = 1_000
ratio = 2.5
enabled = true

[nested]
name = "should_not_override"
extra = "ignored"
"#;
        let snap = extract_kv_toml_snapshot(raw);
        assert_eq!(snap.fields.get("name"), Some(&CaptureValue::Str("Alpha #1".into())));
        assert_eq!(
            snap.fields.get("literal"),
            Some(&CaptureValue::Str("raw\\npath".into()))
        );
        assert_eq!(snap.fields.get("count"), Some(&CaptureValue::Int(1000)));
        assert_eq!(snap.fields.get("ratio"), Some(&CaptureValue::Float(2.5)));
        assert_eq!(snap.fields.get("enabled"), Some(&CaptureValue::Bool(true)));
        assert!(!snap.fields.contains_key("extra"));

        // Oversized (> 8 KiB) returns empty snapshot.
        let huge = format!("name = \"{}\"\n", "a".repeat(MAX_KV_TOML_BYTES));
        assert!(huge.len() > MAX_KV_TOML_BYTES);
        assert!(extract_kv_toml_snapshot(huge.as_bytes()).fields.is_empty());
    }

    #[test]
    fn markdown_heading_sections_frontmatter_and_code_fences() {
        let opts = MarkdownOptions {
            heading: true,
            sections: true,
            list_items: false,
            frontmatter: true,
        };
        let rule = CaptureRule {
            pattern: "*.md".to_string(),
            format: CaptureFormat::Markdown(opts.clone()),
            ignore_fields: vec!["updated_at".to_string()],
            settle_ms: 0,
            max_wait_ms: 0,
        };

        let doc1 = b"---\nauthor: alice\nupdated_at: 100\npriority: 2\n---\n# Initial Title #\n\nIntro paragraph.\n\n```python\n# not a heading\n## not a section\n```\n\n## First\n\n## Second\n";
        let s1 = extract_snapshot(doc1, &rule.format).unwrap();
        let created = diff_snapshots(None, Some(&s1), &rule, "", "doc.md", None, &BTreeMap::new())
            .unwrap();
        assert_eq!(created.kind, KIND_FILE_CREATE);
        assert_eq!(
            created.payload.get("heading"),
            Some(&CaptureValue::Str("Initial Title".into()))
        );
        assert_eq!(
            created.payload.get("sections"),
            Some(&CaptureValue::List(vec!["First".into(), "Second".into()]))
        );
        assert_eq!(
            created.payload.get("bytes"),
            Some(&CaptureValue::Int(doc1.len() as i64))
        );
        let fm = match created.payload.get("frontmatter") {
            Some(CaptureValue::Map(m)) => m,
            other => panic!("expected frontmatter map, got {other:?}"),
        };
        assert_eq!(fm.get("author"), Some(&CaptureValue::Str("alice".into())));
        assert_eq!(fm.get("priority"), Some(&CaptureValue::Int(2)));
        assert!(!fm.contains_key("updated_at"));

        // Heading-only edit does NOT set bodyChanged.
        let doc2 = b"---\nauthor: alice\nupdated_at: 200\npriority: 2\n---\n# Renamed Title\n\nIntro paragraph.\n\n```python\n# not a heading\n## not a section\n```\n\n## First\n\n## Second\n";
        let s2 = extract_snapshot(doc2, &rule.format).unwrap();
        let upd_heading =
            diff_snapshots(Some(&s1), Some(&s2), &rule, "", "doc.md", None, &BTreeMap::new())
                .unwrap();
        assert_eq!(upd_heading.kind, KIND_FILE_UPDATE);
        assert!(upd_heading.payload.contains_key("heading"));
        assert!(!upd_heading.payload.contains_key("bodyChanged"));
        assert!(!upd_heading.payload.contains_key("sections"));
        assert!(!upd_heading.payload.contains_key("frontmatter"));

        // Body-only edit sets bodyChanged: true without heading/sections.
        let doc3 = b"---\nauthor: alice\nupdated_at: 200\npriority: 2\n---\n# Renamed Title\n\nUpdated paragraph.\n\n```python\n# not a heading\n## not a section\n```\n\n## First\n\n## Second\n";
        let s3 = extract_snapshot(doc3, &rule.format).unwrap();
        let upd_body =
            diff_snapshots(Some(&s2), Some(&s3), &rule, "", "doc.md", None, &BTreeMap::new())
                .unwrap();
        assert_eq!(
            upd_body.payload.get("bodyChanged"),
            Some(&CaptureValue::Bool(true))
        );
        assert!(!upd_body.payload.contains_key("heading"));

        // Sections-only edit emits sections diff without bodyChanged.
        let doc4 = b"---\nauthor: alice\nupdated_at: 200\npriority: 2\n---\n# Renamed Title\n\nUpdated paragraph.\n\n```python\n# not a heading\n## not a section\n```\n\n## First\n\n## Middle\n\n## Second\n";
        let s4 = extract_snapshot(doc4, &rule.format).unwrap();
        let upd_sec =
            diff_snapshots(Some(&s3), Some(&s4), &rule, "", "doc.md", None, &BTreeMap::new())
                .unwrap();
        assert!(upd_sec.payload.contains_key("sections"));
        assert!(!upd_sec.payload.contains_key("bodyChanged"));

        // Ignored frontmatter key only -> no-op.
        let doc5 = b"---\nauthor: alice\nupdated_at: 999\npriority: 2\n---\n# Renamed Title\n\nUpdated paragraph.\n\n```python\n# not a heading\n## not a section\n```\n\n## First\n\n## Middle\n\n## Second\n";
        let s5 = extract_snapshot(doc5, &rule.format).unwrap();
        assert!(diff_snapshots(Some(&s4), Some(&s5), &rule, "", "doc.md", None, &BTreeMap::new())
            .is_none());

        // Delete carries last-known heading and sections.
        let deleted =
            diff_snapshots(Some(&s5), None, &rule, "", "doc.md", None, &BTreeMap::new()).unwrap();
        assert_eq!(deleted.kind, KIND_FILE_DELETE);
        assert_eq!(
            deleted.payload.get("heading"),
            Some(&CaptureValue::Str("Renamed Title".into()))
        );
    }

    #[test]
    fn blob_create_update_noop_and_delete() {
        let rule = CaptureRule {
            pattern: "items/*/files/*".to_string(),
            format: CaptureFormat::Blob,
            ignore_fields: vec![],
            settle_ms: 0,
            max_wait_ms: 0,
        };
        let b1 = extract_snapshot(b"binary-v1", &rule.format).unwrap();
        let b1_same = extract_snapshot(b"binary-v1", &rule.format).unwrap();
        let b2 = extract_snapshot(b"binary-v2-longer", &rule.format).unwrap();

        let created = diff_snapshots(
            None,
            Some(&b1),
            &rule,
            "",
            "items/id1/files/a.bin",
            None,
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(created.kind, KIND_FILE_CREATE);
        assert_eq!(
            created.data_json(),
            r#"{"bytes":9,"path":"items/id1/files/a.bin"}"#
        );

        assert!(diff_snapshots(
            Some(&b1),
            Some(&b1_same),
            &rule,
            "",
            "items/id1/files/a.bin",
            None,
            &BTreeMap::new(),
        )
        .is_none());

        let updated = diff_snapshots(
            Some(&b1),
            Some(&b2),
            &rule,
            "",
            "items/id1/files/a.bin",
            None,
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(updated.kind, KIND_FILE_UPDATE);
        assert_eq!(
            updated.data_json(),
            r#"{"bytes":16,"changed":true,"path":"items/id1/files/a.bin"}"#
        );

        let deleted = diff_snapshots(
            Some(&b2),
            None,
            &rule,
            "",
            "items/id1/files/a.bin",
            None,
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(deleted.kind, KIND_FILE_DELETE);
        assert_eq!(deleted.data_json(), r#"{"path":"items/id1/files/a.bin"}"#);
    }

    #[test]
    fn payload_truncation_and_field_caps_are_enforced() {
        // Multibyte UTF-8 heading truncated cleanly at char boundary.
        let long_heading = format!("# {}\n", "é".repeat(MAX_HEADING_CHARS + 50));
        let md = extract_markdown_snapshot(
            long_heading.as_bytes(),
            &MarkdownOptions {
                heading: true,
                sections: false,
                list_items: false,
                frontmatter: false,
            },
        );
        assert_eq!(md.heading.as_ref().unwrap().chars().count(), MAX_HEADING_CHARS);

        // Sections capped at MAX_SECTIONS and each at MAX_SECTION_CHARS.
        let mut many_sections = String::new();
        for i in 0..(MAX_SECTIONS + 20) {
            let _ = writeln!(many_sections, "## s{i}_{}", "x".repeat(MAX_SECTION_CHARS + 10));
        }
        let md_sec = extract_markdown_snapshot(
            many_sections.as_bytes(),
            &MarkdownOptions {
                heading: false,
                sections: true,
                list_items: false,
                frontmatter: false,
            },
        );
        assert_eq!(md_sec.sections.len(), MAX_SECTIONS);
        assert!(md_sec
            .sections
            .iter()
            .all(|s| s.chars().count() == MAX_SECTION_CHARS));

        // Record fields capped at MAX_FIELDS_PER_EVENT and values at MAX_VALUE_CHARS.
        let mut big_row = String::new();
        for i in 0..(MAX_FIELDS_PER_EVENT + 20) {
            let _ = writeln!(big_row, "k{i:03} = \"{}\"", "v".repeat(MAX_VALUE_CHARS + 10));
        }
        let rule = CaptureRule {
            pattern: "row.toml".to_string(),
            format: CaptureFormat::Record,
            ignore_fields: vec![],
            settle_ms: 0,
            max_wait_ms: 0,
        };
        let snap = extract_snapshot(big_row.as_bytes(), &rule.format).unwrap();
        let ev = diff_snapshots(None, Some(&snap), &rule, "", "row.toml", None, &BTreeMap::new())
            .unwrap();
        let fields = match ev.payload.get("fields") {
            Some(CaptureValue::Map(m)) => m,
            other => panic!("expected fields map, got {other:?}"),
        };
        assert_eq!(fields.len(), MAX_FIELDS_PER_EVENT);
        for v in fields.values() {
            match v {
                CaptureValue::Str(s) => assert_eq!(s.chars().count(), MAX_VALUE_CHARS),
                other => panic!("expected truncated string, got {other:?}"),
            }
        }
    }

    #[test]
    fn context_strips_reserved_and_capture_owned_keys() {
        let mut ctx = BTreeMap::new();
        ctx.insert("ts".into(), "spoof".into());
        ctx.insert("device".into(), "spoof".into());
        ctx.insert("kind".into(), "spoof".into());
        ctx.insert("scope".into(), "spoof".into());
        ctx.insert("path".into(), "spoof".into());
        ctx.insert("batch".into(), "spoof".into());
        ctx.insert("bytes".into(), 999i64.into());
        ctx.insert("author".into(), "alice".into());

        let rule = CaptureRule {
            pattern: "*.bin".to_string(),
            format: CaptureFormat::Blob,
            ignore_fields: vec![],
            settle_ms: 0,
            max_wait_ms: 0,
        };
        let snap = extract_snapshot(b"hi", &rule.format).unwrap();
        let ev = diff_snapshots(None, Some(&snap), &rule, "", "a.bin", Some("b1".into()), &ctx)
            .unwrap();
        let line = ev.to_event_line("2026-12-22T00:00:00.000Z", "dev1");
        assert_eq!(
            line,
            r#"{"author":"alice","batch":"b1","bytes":2,"device":"dev1","kind":"file.create","path":"a.bin","ts":"2026-12-22T00:00:00.000Z"}"#
        );
    }

    #[test]
    fn coalescer_emits_immediately_when_settle_ms_is_zero() {
        let cfg = sample_config();
        let mut c = CaptureCoalescer::new();
        let act = c.record_write(
            &cfg,
            "scope-a",
            "",
            "items/id1/row.toml",
            None,
            b"status = \"open\"\n",
            1_000,
        );
        match act {
            CaptureAction::EmitNow(ev) => {
                assert_eq!(ev.kind, KIND_RECORD_CREATE);
                assert_eq!(ev.path, "items/id1/row.toml");
            }
            other => panic!("expected EmitNow, got {other:?}"),
        }
        assert_eq!(c.pending_len(), 0);
    }

    #[test]
    fn coalescer_merges_a_to_b_to_c_and_cancels_a_to_b_to_a() {
        let cfg = sample_config();
        let mut c = CaptureCoalescer::new();

        // A -> B -> C within settle_ms emits single A -> C.
        let a1 = c.record_write(
            &cfg,
            "s1",
            "",
            "items/id1/doc.md",
            Some(b"# Alpha\n\nBody\n"),
            b"# Beta\n\nBody\n",
            1_000,
        );
        assert_eq!(a1, CaptureAction::ScheduleWake(2_500));

        let a2 = c.record_write(
            &cfg,
            "s1",
            "",
            "items/id1/doc.md",
            Some(b"# Beta\n\nBody\n"),
            b"# Gamma\n\nBody\n",
            2_000,
        );
        assert_eq!(a2, CaptureAction::ScheduleWake(3_500));
        assert_eq!(c.next_due_ms("s1"), Some(3_500));

        assert!(c.poll_due("s1", 3_499).is_empty());
        let due = c.poll_due("s1", 3_500);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].kind, KIND_FILE_UPDATE);
        assert_eq!(
            due[0].data_json(),
            r#"{"client":"web","clientVersion":"0.2.0","heading":{"from":"Alpha","to":"Gamma"},"path":"items/id1/doc.md"}"#
        );

        // A -> B -> A within settle_ms emits nothing.
        assert_eq!(
            c.record_write(
                &cfg,
                "s1",
                "",
                "items/id1/doc.md",
                Some(b"# Gamma\n\nBody\n"),
                b"# Temp\n\nBody\n",
                4_000,
            ),
            CaptureAction::ScheduleWake(5_500)
        );
        assert_eq!(
            c.record_write(
                &cfg,
                "s1",
                "",
                "items/id1/doc.md",
                Some(b"# Temp\n\nBody\n"),
                b"# Gamma\n\nBody\n",
                4_500,
            ),
            CaptureAction::ScheduleWake(6_000)
        );
        assert!(c.poll_due("s1", 6_000).is_empty());
        assert_eq!(c.pending_len(), 0);
    }

    #[test]
    fn coalescer_respects_max_wait_ms_cap() {
        let cfg = sample_config(); // items/*/doc.md has settle_ms=1500, max_wait_ms=5000
        let mut c = CaptureCoalescer::new();
        assert_eq!(
            c.record_write(
                &cfg,
                "s1",
                "",
                "items/id1/doc.md",
                Some(b"# V0\n"),
                b"# V1\n",
                1_000,
            ),
            CaptureAction::ScheduleWake(2_500)
        );
        assert_eq!(
            c.record_write(
                &cfg,
                "s1",
                "",
                "items/id1/doc.md",
                Some(b"# V1\n"),
                b"# V2\n",
                4_000,
            ),
            CaptureAction::ScheduleWake(5_500)
        );
        // At t=5000, now+1500=6500 is clamped to first_ms(1000) + max_wait_ms(5000) = 6000.
        assert_eq!(
            c.record_write(
                &cfg,
                "s1",
                "",
                "items/id1/doc.md",
                Some(b"# V2\n"),
                b"# V3\n",
                5_000,
            ),
            CaptureAction::ScheduleWake(6_000)
        );
        let due = c.poll_due("s1", 6_000);
        assert_eq!(due.len(), 1);
        assert_eq!(
            due[0].data_json(),
            r#"{"client":"web","clientVersion":"0.2.0","heading":{"from":"V0","to":"V3"},"path":"items/id1/doc.md"}"#
        );
    }

    #[test]
    fn coalescer_delete_on_pending_path_cancels_create_or_emits_delete() {
        let cfg = sample_config();
        let mut c = CaptureCoalescer::new();

        // Create then delete within settle_ms -> cancels cleanly.
        assert_eq!(
            c.record_write(&cfg, "s1", "", "items/id1/doc.md", None, b"# Draft\n", 100),
            CaptureAction::ScheduleWake(1_600)
        );
        assert_eq!(
            c.record_delete(&cfg, "s1", "", "items/id1/doc.md", Some(b"# Draft\n"), 200),
            CaptureAction::None
        );
        assert_eq!(c.pending_len(), 0);

        // Edit existing then delete within settle_ms -> emits file.delete with latest heading.
        assert_eq!(
            c.record_write(
                &cfg,
                "s1",
                "",
                "items/id1/doc.md",
                Some(b"# Old\n"),
                b"# Edited\n",
                300,
            ),
            CaptureAction::ScheduleWake(1_800)
        );
        match c.record_delete(&cfg, "s1", "", "items/id1/doc.md", Some(b"# Edited\n"), 400) {
            CaptureAction::EmitNow(ev) => {
                assert_eq!(ev.kind, KIND_FILE_DELETE);
                assert_eq!(
                    ev.payload.get("heading"),
                    Some(&CaptureValue::Str("Edited".into()))
                );
            }
            other => panic!("expected EmitNow(file.delete), got {other:?}"),
        }
        assert_eq!(c.pending_len(), 0);
    }

    #[test]
    fn coalescer_batch_grouping_and_nesting() {
        let cfg = sample_config();
        let mut c = CaptureCoalescer::new();

        let outer = c.begin_batch("s1");
        let inner = c.begin_batch("s1");
        assert_eq!(outer, inner);

        // Both settled (doc.md) and immediate (row.toml) files buffer in the batch.
        assert_eq!(
            c.record_write(&cfg, "s1", "", "items/id1/doc.md", None, b"# New Item\n", 100),
            CaptureAction::None
        );
        assert_eq!(
            c.record_write(
                &cfg,
                "s1",
                "",
                "items/id1/row.toml",
                None,
                b"status = \"open\"\n",
                100,
            ),
            CaptureAction::None
        );

        // Wrong token is a safe no-op.
        assert!(c.end_batch("s1", "wrong-token").is_empty());
        // Closing inner batch does not flush yet.
        assert!(c.end_batch("s1", &inner).is_empty());

        // Closing outer batch flushes both events in order with the same batch id.
        let events = c.end_batch("s1", &outer);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, KIND_FILE_CREATE);
        assert_eq!(events[0].path, "items/id1/doc.md");
        assert_eq!(events[0].batch.as_deref(), Some(outer.as_str()));
        assert_eq!(events[1].kind, KIND_RECORD_CREATE);
        assert_eq!(events[1].path, "items/id1/row.toml");
        assert_eq!(events[1].batch.as_deref(), Some(outer.as_str()));
    }

    #[test]
    fn coalescer_scope_isolation_on_flush_and_switch() {
        let cfg = sample_config();
        let mut c = CaptureCoalescer::new();

        assert_eq!(
            c.record_write(
                &cfg,
                "scope-1",
                "proj1",
                "items/id1/doc.md",
                Some(b"# A\n"),
                b"# B\n",
                100,
            ),
            CaptureAction::ScheduleWake(1_600)
        );
        assert_eq!(
            c.record_write(
                &cfg,
                "scope-2",
                "proj2",
                "items/id2/doc.md",
                Some(b"# X\n"),
                b"# Y\n",
                100,
            ),
            CaptureAction::ScheduleWake(1_600)
        );

        // Explicit flush_scope drains only scope-1.
        let flushed = c.flush_scope("scope-1");
        assert_eq!(flushed.len(), 1);
        assert_eq!(flushed[0].log_dir, "proj1");
        assert_eq!(flushed[0].path, "items/id1/doc.md");
        assert_eq!(c.pending_len(), 1);

        // Switching to scope-3 via poll_due drops scope-2 without emitting it.
        assert!(c.poll_due("scope-3", 10_000).is_empty());
        assert_eq!(c.pending_len(), 0);
    }

    #[test]
    fn serde_and_context_json_round_trip() {
        // Postcard round-trip for CaptureRule / CaptureFormat / MarkdownOptions.
        let rule = CaptureRule {
            pattern: "index.md".into(),
            format: CaptureFormat::Markdown(MarkdownOptions {
                heading: true,
                sections: true,
                list_items: false,
                frontmatter: false,
            }),
            ignore_fields: vec!["rank".into()],
            settle_ms: 1_500,
            max_wait_ms: 5_000,
        };
        let bytes = postcard::to_allocvec(&rule).unwrap();
        let decoded: CaptureRule = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(decoded, rule);

        // Context JSON parser round-trip without serde_json.
        let ctx = parse_context_json(r#"{"author":"alice","client":"cli","version":2,"ok":true}"#)
            .unwrap();
        assert_eq!(ctx.get("author"), Some(&CaptureValue::Str("alice".into())));
        assert_eq!(ctx.get("version"), Some(&CaptureValue::Int(2)));
        assert_eq!(ctx.get("ok"), Some(&CaptureValue::Bool(true)));
        assert_eq!(
            CaptureValue::Map(ctx).to_json(),
            r#"{"author":"alice","client":"cli","ok":true,"version":2}"#
        );
        assert!(parse_context_json("not-json").is_none());
        assert!(parse_context_json("[1,2,3]").is_none());
    }

    #[test]
    fn golden_event_line_vectors() {
        let cfg = sample_config();
        let ts = "2026-12-22T04:00:00.000Z";
        let dev = "deadbeef";

        // Golden 1: record.create
        let r_rule = cfg.match_rule("items/id1/row.toml").unwrap();
        let r_snap = extract_snapshot(b"status = \"open\"\ndone = false\n", &r_rule.format).unwrap();
        let r_ev = diff_snapshots(
            None,
            Some(&r_snap),
            r_rule,
            "",
            "items/id1/row.toml",
            Some("b1".into()),
            &cfg.context,
        )
        .unwrap();
        assert_eq!(
            r_ev.to_event_line(ts, dev),
            r#"{"batch":"b1","client":"web","clientVersion":"0.2.0","device":"deadbeef","fields":{"done":false,"status":"open"},"kind":"record.create","path":"items/id1/row.toml","ts":"2026-12-22T04:00:00.000Z"}"#
        );

        // Golden 2: file.update with sections diff
        let i_rule = cfg.match_rule("index.md").unwrap();
        let i_before = extract_snapshot(b"# Root\n\n## A\n## B\n", &i_rule.format).unwrap();
        let i_after = extract_snapshot(b"# Root\n\n## A\n## C\n", &i_rule.format).unwrap();
        let i_ev = diff_snapshots(
            Some(&i_before),
            Some(&i_after),
            i_rule,
            "",
            "index.md",
            Some("b2".into()),
            &cfg.context,
        )
        .unwrap();
        assert_eq!(
            i_ev.to_event_line(ts, dev),
            r#"{"batch":"b2","client":"web","clientVersion":"0.2.0","device":"deadbeef","kind":"file.update","path":"index.md","sections":{"from":["A","B"],"to":["A","C"]},"ts":"2026-12-22T04:00:00.000Z"}"#
        );
    }
    #[test]
    fn drain_batches_returns_open_batch_events_for_scope() {
        let cfg = sample_config();
        let mut c = CaptureCoalescer::new();

        let tok_a = c.begin_batch("scope-a");
        let tok_b = c.begin_batch("scope-b");
        assert_eq!(
            c.record_write(
                &cfg,
                "scope-a",
                "",
                "items/1/row.toml",
                None,
                b"status = \"open\"\n",
                100,
            ),
            CaptureAction::None
        );
        assert_eq!(
            c.record_write(
                &cfg,
                "scope-b",
                "",
                "items/2/row.toml",
                None,
                b"status = \"closed\"\n",
                100,
            ),
            CaptureAction::None
        );

        let drained = c.drain_batches("scope-a");
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].path, "items/1/row.toml");
        assert_eq!(drained[0].batch.as_deref(), Some(tok_a.as_str()));
        // Draining again is empty, and scope-b's open batch is untouched.
        assert!(c.drain_batches("scope-a").is_empty());
        let b_events = c.end_batch("scope-b", &tok_b);
        assert_eq!(b_events.len(), 1);
        assert_eq!(b_events[0].path, "items/2/row.toml");
    }

    #[test]
    fn markdown_list_items_disabled_by_default_and_serde_omitted() {
        let default_opts = MarkdownOptions::default();
        assert!(!default_opts.list_items);

        // Deserializing MarkdownOptions without `list_items` defaults it to false.
        let entries: [(&str, bool); 1] = [("heading", true)];
        let de: serde::de::value::MapDeserializer<_, serde::de::value::Error> =
            serde::de::value::MapDeserializer::new(entries.into_iter());
        let decoded = MarkdownOptions::deserialize(de).unwrap();
        assert!(decoded.heading);
        assert!(!decoded.sections);
        assert!(!decoded.list_items);
        assert!(!decoded.frontmatter);

        // With list_items = false, bullets stay in body_hash and list_items is empty.
        let rule = CaptureRule {
            pattern: "board.md".to_string(),
            format: CaptureFormat::Markdown(decoded),
            ignore_fields: vec![],
            settle_ms: 0,
            max_wait_ms: 0,
        };
        let s1 = extract_snapshot(b"# Board\n- Todo\n- Done\n", &rule.format).unwrap();
        let s2 = extract_snapshot(b"# Board\n- Todo\n- Doing\n- Done\n", &rule.format).unwrap();
        let Snapshot::Markdown(m1) = &s1 else {
            panic!("expected markdown snapshot");
        };
        assert!(m1.list_items.is_empty());
        let created =
            diff_snapshots(None, Some(&s1), &rule, "", "board.md", None, &BTreeMap::new())
                .unwrap();
        assert!(!created.payload.contains_key("listItems"));
        let updated = diff_snapshots(
            Some(&s1),
            Some(&s2),
            &rule,
            "",
            "board.md",
            None,
            &BTreeMap::new(),
        )
        .unwrap();
        assert!(!updated.payload.contains_key("listItems"));
        assert_eq!(
            updated.payload.get("bodyChanged"),
            Some(&CaptureValue::Bool(true))
        );
    }

    #[test]
    fn markdown_list_items_create_update_delete_fences_and_nesting() {
        let opts = MarkdownOptions {
            heading: true,
            sections: false,
            list_items: true,
            frontmatter: false,
        };
        let rule = CaptureRule {
            pattern: "board.md".to_string(),
            format: CaptureFormat::Markdown(opts),
            ignore_fields: vec![],
            settle_ms: 0,
            max_wait_ms: 0,
        };

        let doc1 = b"# Board\n\n- Todo\n* Doing\n  - nested sub-bullet\n\t* tabbed sub-bullet\n-   \n\n```md\n- fenced bullet\n* fenced star\n```\n\n- Done\n";
        let s1 = extract_snapshot(doc1, &rule.format).unwrap();
        let created =
            diff_snapshots(None, Some(&s1), &rule, "", "board.md", None, &BTreeMap::new())
                .unwrap();
        assert_eq!(created.kind, KIND_FILE_CREATE);
        assert_eq!(
            created.payload.get("heading"),
            Some(&CaptureValue::Str("Board".into()))
        );
        assert_eq!(
            created.payload.get("listItems"),
            Some(&CaptureValue::List(vec![
                "Todo".into(),
                "Doing".into(),
                "Done".into(),
            ]))
        );

        // List-only edit (reorder/add) emits listItems diff without bodyChanged.
        let doc2 = b"# Board\n\n- Todo\n* In Progress\n  - nested sub-bullet\n\t* tabbed sub-bullet\n-   \n\n```md\n- fenced bullet\n* fenced star\n```\n\n- Done\n- Archived\n";
        let s2 = extract_snapshot(doc2, &rule.format).unwrap();
        let upd_list = diff_snapshots(
            Some(&s1),
            Some(&s2),
            &rule,
            "",
            "board.md",
            None,
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(upd_list.kind, KIND_FILE_UPDATE);
        assert!(!upd_list.payload.contains_key("bodyChanged"));
        let expected_diff = CaptureValue::Map(BTreeMap::from([
            (
                "from".to_string(),
                CaptureValue::List(vec!["Todo".into(), "Doing".into(), "Done".into()]),
            ),
            (
                "to".to_string(),
                CaptureValue::List(vec![
                    "Todo".into(),
                    "In Progress".into(),
                    "Done".into(),
                    "Archived".into(),
                ]),
            ),
        ]));
        assert_eq!(upd_list.payload.get("listItems"), Some(&expected_diff));

        // Editing an indented sub-bullet changes bodyChanged without touching listItems.
        let doc3 = b"# Board\n\n- Todo\n* In Progress\n  - edited nested sub-bullet\n\t* tabbed sub-bullet\n-   \n\n```md\n- fenced bullet\n* fenced star\n```\n\n- Done\n- Archived\n";
        let s3 = extract_snapshot(doc3, &rule.format).unwrap();
        let upd_sub = diff_snapshots(
            Some(&s2),
            Some(&s3),
            &rule,
            "",
            "board.md",
            None,
            &BTreeMap::new(),
        )
        .unwrap();
        assert_eq!(upd_sub.kind, KIND_FILE_UPDATE);
        assert_eq!(
            upd_sub.payload.get("bodyChanged"),
            Some(&CaptureValue::Bool(true))
        );
        assert!(!upd_sub.payload.contains_key("listItems"));

        // Delete carries last-known listItems.
        let deleted =
            diff_snapshots(Some(&s3), None, &rule, "", "board.md", None, &BTreeMap::new())
                .unwrap();
        assert_eq!(deleted.kind, KIND_FILE_DELETE);
        assert_eq!(
            deleted.payload.get("listItems"),
            Some(&CaptureValue::List(vec![
                "Todo".into(),
                "In Progress".into(),
                "Done".into(),
                "Archived".into(),
            ]))
        );
    }

    #[test]
    fn markdown_list_items_caps_enforced() {
        let mut many_items = String::new();
        for i in 0..(MAX_LIST_ITEMS + 20) {
            let _ = writeln!(many_items, "- i{i}_{}", "é".repeat(MAX_LIST_ITEM_CHARS + 10));
        }
        let snap = extract_markdown_snapshot(
            many_items.as_bytes(),
            &MarkdownOptions {
                heading: false,
                sections: false,
                list_items: true,
                frontmatter: false,
            },
        );
        assert_eq!(snap.list_items.len(), MAX_LIST_ITEMS);
        assert!(snap
            .list_items
            .iter()
            .all(|s| s.chars().count() == MAX_LIST_ITEM_CHARS));
    }
}
