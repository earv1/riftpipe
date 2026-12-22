//! Native filesystem auto-capture shell built on [`riftpipe_core::sync::capture`]
//! and [`crate::sync::events`].
//!
//! [`CaptureStore`] wraps a local filesystem tree (`root_dir`) and event-log
//! root (`log_dir`), snapshotting existing bytes before each local write or
//! delete, feeding [`CaptureCoalescer`] only after the disk mutation succeeds,
//! and appending emitted [`CapturedEvent`] lines through
//! [`crate::sync::events::append_event`] (reusing its segment rotation and
//! cross-process file locking).
//!
//! App-agnostic: all file classification and field-filtering policy comes from
//! the caller-supplied [`CaptureConfig`].

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use riftpipe_core::sync::capture::{
    CaptureAction, CaptureCoalescer, CaptureConfig, CaptureValue, CapturedEvent,
};
use riftpipe_core::sync::events::valid_log_dir;

use crate::sync::events::append_event;

/// Native filesystem wrapper that auto-captures local file and record mutations
/// into `[<scope>/]events/<device_id>.jsonl`.
#[derive(Debug)]
pub struct CaptureStore {
    root_dir: PathBuf,
    log_dir: PathBuf,
    scope: String,
    device_id: String,
    config: CaptureConfig,
    coalescer: CaptureCoalescer,
}

impl CaptureStore {
    /// Create a [`CaptureStore`] rooted at `root_dir`, writing events to
    /// `<root_dir>/events/<device_id>.jsonl` (`scope = ""`).
    pub fn new(
        root_dir: impl Into<PathBuf>,
        device_id: impl Into<String>,
        config: CaptureConfig,
    ) -> io::Result<Self> {
        let root_dir = root_dir.into();
        let log_dir = root_dir.clone();
        Self::with_log_dir(root_dir, log_dir, "", device_id, config)
    }

    /// Create a [`CaptureStore`] with explicit `root_dir`, `log_dir`, and `scope`.
    ///
    /// File mutations operate under `root_dir`, while captured events are
    /// appended via [`crate::sync::events::append_event`] under
    /// `<log_dir>/<events_dir(scope)>/<device_id>.jsonl`.
    pub fn with_log_dir(
        root_dir: impl Into<PathBuf>,
        log_dir: impl Into<PathBuf>,
        scope: impl Into<String>,
        device_id: impl Into<String>,
        config: CaptureConfig,
    ) -> io::Result<Self> {
        let scope = scope.into();
        if !valid_log_dir(&scope) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid capture scope / log_dir: {scope:?}"),
            ));
        }
        let device_id = device_id.into();
        if device_id.is_empty()
            || device_id.starts_with('.')
            || device_id.contains('/')
            || device_id.contains('\\')
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid device_id: {device_id:?}"),
            ));
        }
        Ok(Self {
            root_dir: root_dir.into(),
            log_dir: log_dir.into(),
            scope,
            device_id,
            config,
            coalescer: CaptureCoalescer::new(),
        })
    }

    /// Filesystem root where relative paths are read, written, and removed.
    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Event-log root directory passed to [`crate::sync::events::append_event`].
    pub fn log_dir(&self) -> &Path {
        &self.log_dir
    }

    /// Active scope / log-dir segment (`""` for tree root or `"<subdir>"`).
    pub fn scope(&self) -> &str {
        &self.scope
    }

    /// Device identifier stamped on emitted events.
    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// Active [`CaptureConfig`].
    pub fn config(&self) -> &CaptureConfig {
        &self.config
    }

    /// Replace the active [`CaptureConfig`].
    pub fn set_config(&mut self, config: CaptureConfig) {
        self.config = config;
    }

    /// Replace the provenance context map on the active [`CaptureConfig`].
    pub fn set_context(&mut self, context: BTreeMap<String, CaptureValue>) {
        self.config.context = context;
    }

    /// Number of currently unsettled pending paths in the coalescer.
    pub fn pending_len(&self) -> usize {
        self.coalescer.pending_len()
    }

    /// Earliest `due_ms` among unsettled pending paths in this store's scope.
    pub fn next_due_ms(&self) -> Option<u64> {
        self.coalescer.next_due_ms(&self.scope)
    }

    /// Write UTF-8 `content` to `rel_path` under `root_dir`, capturing an event
    /// if `rel_path` matches [`CaptureConfig`].
    ///
    /// Returns the number of events persisted immediately (`0` when unmatched,
    /// ignored, no-op, buffered in a batch, or deferred by `settle_ms`).
    pub fn write_text(&mut self, rel_path: &str, content: &str, now_ms: u64) -> io::Result<usize> {
        self.write_bytes(rel_path, content.as_bytes(), now_ms)
    }

    /// Write raw `bytes` to `rel_path` under `root_dir`, creating parent
    /// directories as needed, and capture an event if `rel_path` matches
    /// [`CaptureConfig`].
    ///
    /// Rejects path traversal (`..`, leading `/`, backslashes, absolute paths)
    /// before touching the filesystem.
    pub fn write_bytes(&mut self, rel_path: &str, bytes: &[u8], now_ms: u64) -> io::Result<usize> {
        let full_path = resolve_safe_path(&self.root_dir, rel_path)?;
        let should_capture = self.config.match_rule(rel_path).is_some();
        let before = if should_capture {
            read_optional(&full_path)?
        } else {
            None
        };

        if let Some(parent) = full_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        fs::write(&full_path, bytes)?;

        if !should_capture {
            return Ok(0);
        }

        let action = self.coalescer.record_write(
            &self.config,
            &self.scope,
            &self.scope,
            rel_path,
            before.as_deref(),
            bytes,
            now_ms,
        );
        match action {
            CaptureAction::EmitNow(ev) => self.persist_events(&[ev], now_ms),
            CaptureAction::None | CaptureAction::ScheduleWake(_) => Ok(0),
        }
    }

    /// Remove `rel_path` under `root_dir`, capturing a delete event if
    /// `rel_path` matches [`CaptureConfig`].
    ///
    /// Rejects path traversal before touching the filesystem. If `fs::remove_file`
    /// fails, the coalescer is not updated and no event is emitted.
    pub fn remove_file(&mut self, rel_path: &str, now_ms: u64) -> io::Result<usize> {
        let full_path = resolve_safe_path(&self.root_dir, rel_path)?;
        let should_capture = self.config.match_rule(rel_path).is_some();
        let before = if should_capture {
            read_optional(&full_path)?
        } else {
            None
        };

        fs::remove_file(&full_path)?;

        if !should_capture {
            return Ok(0);
        }

        let action = self.coalescer.record_delete(
            &self.config,
            &self.scope,
            &self.scope,
            rel_path,
            before.as_deref(),
            now_ms,
        );
        match action {
            CaptureAction::EmitNow(ev) => self.persist_events(&[ev], now_ms),
            CaptureAction::None | CaptureAction::ScheduleWake(_) => Ok(0),
        }
    }

    /// Begin a re-entrant multi-file batch and return its batch token.
    pub fn begin_batch(&mut self) -> String {
        self.coalescer.begin_batch(&self.scope)
    }

    /// End a batch opened by [`Self::begin_batch`], persisting all buffered
    /// events when the outermost batch closes.
    pub fn end_batch(&mut self, token: &str, now_ms: u64) -> io::Result<usize> {
        let events = self.coalescer.end_batch(&self.scope, token);
        self.persist_events(&events, now_ms)
    }

    /// Execute `f` inside a batch scope that always closes on return.
    ///
    /// On `Ok(val)`, closes the batch and propagates any persistence error.
    /// On `Err(err)`, still closes the batch and attempts to persist any
    /// mutations that already landed on disk before `f` failed so the batch
    /// stack never leaks and on-disk changes remain truthfully logged.
    pub fn batch<T, E, F>(&mut self, now_ms: u64, f: F) -> Result<T, E>
    where
        F: FnOnce(&mut Self) -> Result<T, E>,
        E: From<io::Error>,
    {
        let token = self.begin_batch();
        match f(self) {
            Ok(val) => {
                self.end_batch(&token, now_ms)?;
                Ok(val)
            }
            Err(err) => {
                let _ = self.end_batch(&token, now_ms);
                Err(err)
            }
        }
    }

    /// Drain and persist all unsettled entries whose `due_ms <= now_ms`.
    pub fn poll_due(&mut self, now_ms: u64) -> io::Result<usize> {
        let events = self.coalescer.poll_due(&self.scope, now_ms);
        self.persist_events(&events, now_ms)
    }

    /// Immediately drain and persist all unsettled entries in this store's scope.
    pub fn flush(&mut self, now_ms: u64) -> io::Result<usize> {
        let events = self.coalescer.flush_scope(&self.scope);
        self.persist_events(&events, now_ms)
    }

    fn persist_events(&self, events: &[CapturedEvent], now_ms: u64) -> io::Result<usize> {
        if events.is_empty() {
            return Ok(0);
        }
        let ts = format_iso_utc_ms(now_ms);
        for ev in events {
            let data: serde_json::Value = serde_json::from_str(&ev.data_json()).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid captured event payload JSON: {e}"),
                )
            })?;
            append_event(&self.log_dir, &ev.log_dir, &self.device_id, ev.kind, &data, &ts)?;
        }
        Ok(events.len())
    }
}

/// Validate `rel_path` against path traversal and resolve it under `root_dir`.
fn resolve_safe_path(root_dir: &Path, rel_path: &str) -> io::Result<PathBuf> {
    if rel_path.is_empty()
        || rel_path.starts_with('/')
        || rel_path.ends_with('/')
        || rel_path.contains('\\')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid relative path: {rel_path:?}"),
        ));
    }
    let path = Path::new(rel_path);
    if path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("absolute path rejected: {rel_path:?}"),
        ));
    }
    let mut resolved = root_dir.to_path_buf();
    for seg in rel_path.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("path traversal segment rejected: {rel_path:?}"),
            ));
        }
        // Extra guard against platform prefixes (e.g. drive letters).
        let mut comps = Path::new(seg).components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(_)), None) => resolved.push(seg),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid path component in {rel_path:?}"),
                ));
            }
        }
    }
    ensure_no_symlink_components(root_dir, rel_path)?;
    Ok(resolved)
}

/// Fail closed if `root_dir` itself, any existing intermediate prefix component
/// of `rel_path` under `root_dir`, or the final target path is a symlink.
fn ensure_no_symlink_components(root_dir: &Path, rel_path: &str) -> io::Result<()> {
    match fs::symlink_metadata(root_dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("symlinked root directory rejected: {}", root_dir.display()),
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }

    let mut cur = root_dir.to_path_buf();
    for seg in rel_path.split('/') {
        cur.push(seg);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("symlink path component rejected: {}", cur.display()),
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Format Unix epoch milliseconds as an RFC 3339 / ISO-8601 UTC string
/// (`YYYY-MM-DDTHH:MM:SS.mmmZ`), matching JS `Date.prototype.toISOString()`.
pub(crate) fn format_iso_utc_ms(now_ms: u64) -> String {
    let total_secs = now_ms / 1_000;
    let millis = now_ms % 1_000;
    let days = (total_secs / 86_400) as i64;
    let rem = total_secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;

    // Howard Hinnant's civil-from-days algorithm (proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{millis:03}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use riftpipe_core::sync::capture::{CaptureFormat, CaptureRule, MarkdownOptions};
    use crate::sync::events::read_events;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "riftpipe-capture-fs-{label}-{}-{:016x}",
                std::process::id(),
                rand::random::<u64>()
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn test_config() -> CaptureConfig {
        let mut context = BTreeMap::new();
        context.insert("client".to_string(), "cli".into());
        context.insert("clientVersion".to_string(), "1.0.0".into());
        CaptureConfig {
            rules: vec![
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
                    pattern: "items/*/files/*".to_string(),
                    format: CaptureFormat::Blob,
                    ignore_fields: vec![],
                    settle_ms: 0,
                    max_wait_ms: 0,
                },
                CaptureRule {
                    pattern: "meta.toml".to_string(),
                    format: CaptureFormat::KvToml,
                    ignore_fields: vec!["internal_rev".to_string()],
                    settle_ms: 0,
                    max_wait_ms: 0,
                },
            ],
            context,
        }
    }

    #[test]
    fn format_iso_utc_ms_matches_known_dates() {
        assert_eq!(format_iso_utc_ms(0), "1970-01-01T00:00:00.000Z");
        // 2000-02-29T23:59:59.999Z (leap day)
        assert_eq!(format_iso_utc_ms(951_868_799_999), "2000-02-29T23:59:59.999Z");
        // 2026-12-22T04:00:00.123Z
        assert_eq!(format_iso_utc_ms(1_797_912_000_123), "2026-12-22T04:00:00.123Z");
    }

    #[test]
    fn single_writes_emit_record_and_file_lifecycle_events() {
        let tmp = TempDir::new("lifecycle");
        let mut store = CaptureStore::new(tmp.path(), "dev01", test_config()).unwrap();

        // Record create -> update -> delete
        assert_eq!(
            store
                .write_text("items/a/row.toml", "status = \"open\"\nrank = 1\n", 1_000)
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .write_text("items/a/row.toml", "status = \"closed\"\nrank = 1\n", 2_000)
                .unwrap(),
            1
        );
        assert_eq!(store.remove_file("items/a/row.toml", 3_000).unwrap(), 1);

        // Blob create -> update -> delete
        assert_eq!(
            store.write_bytes("items/a/files/img.bin", b"v1", 4_000).unwrap(),
            1
        );
        assert_eq!(
            store.write_bytes("items/a/files/img.bin", b"v2-longer", 5_000).unwrap(),
            1
        );
        assert_eq!(store.remove_file("items/a/files/img.bin", 6_000).unwrap(), 1);

        // KvToml create
        assert_eq!(
            store.write_text("meta.toml", "name = \"workspace\"\n", 7_000).unwrap(),
            1
        );

        let events = read_events(tmp.path(), Some("")).unwrap();
        let kinds: Vec<&str> = events
            .iter()
            .map(|e| e["kind"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            vec![
                "record.create",
                "record.update",
                "record.delete",
                "file.create",
                "file.update",
                "file.delete",
                "record.create",
            ]
        );
        assert_eq!(events[0]["path"], "items/a/row.toml");
        assert_eq!(events[0]["fields"]["status"], "open");
        assert!(events[0]["fields"].get("rank").is_none());
        assert_eq!(events[0]["client"], "cli");
        assert_eq!(events[1]["set"]["status"]["from"], "open");
        assert_eq!(events[1]["set"]["status"]["to"], "closed");
        assert_eq!(events[4]["bytes"], 9);
        assert_eq!(events[4]["changed"], true);
        assert_eq!(events[6]["fields"]["name"], "workspace");
    }

    #[test]
    fn ignore_fields_suppresses_ignored_only_updates() {
        let tmp = TempDir::new("ignore-fields");
        let mut store = CaptureStore::new(tmp.path(), "dev01", test_config()).unwrap();

        assert_eq!(
            store
                .write_text("items/a/row.toml", "status = \"open\"\nrank = 1\n", 1_000)
                .unwrap(),
            1
        );
        // Updating only ignored `rank` emits zero events.
        assert_eq!(
            store
                .write_text("items/a/row.toml", "status = \"open\"\nrank = 99\n", 2_000)
                .unwrap(),
            0
        );
        // Same for KvToml `internal_rev`.
        assert_eq!(
            store
                .write_text("meta.toml", "name = \"alpha\"\ninternal_rev = 1\n", 3_000)
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .write_text("meta.toml", "name = \"alpha\"\ninternal_rev = 2\n", 4_000)
                .unwrap(),
            0
        );

        let events = read_events(tmp.path(), Some("")).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["kind"], "record.create");
        assert_eq!(events[1]["kind"], "record.create");
    }

    #[test]
    fn settle_ms_coalesces_rapid_edits_and_drops_roundtrip_noop() {
        let tmp = TempDir::new("settle");
        let mut store = CaptureStore::new(tmp.path(), "dev01", test_config()).unwrap();

        // Create initial doc and flush so baseline is A.
        assert_eq!(
            store
                .write_text("items/a/doc.md", "# Title A\n\nBody A\n", 1_000)
                .unwrap(),
            0
        );
        assert_eq!(store.pending_len(), 1);
        assert_eq!(store.flush(1_000).unwrap(), 1);
        assert_eq!(store.pending_len(), 0);

        // Rapid A -> B -> C within settle_ms (1500ms) coalesces to single A -> C.
        assert_eq!(
            store
                .write_text("items/a/doc.md", "# Title B\n\nBody B\n", 2_000)
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .write_text("items/a/doc.md", "# Title C\n\nBody C\n", 2_500)
                .unwrap(),
            0
        );
        assert_eq!(store.poll_due(3_999).unwrap(), 0);
        assert_eq!(store.poll_due(4_000).unwrap(), 1);

        // Round-trip C -> D -> C within settle_ms emits 0 events.
        assert_eq!(
            store
                .write_text("items/a/doc.md", "# Title D\n\nBody D\n", 10_000)
                .unwrap(),
            0
        );
        assert_eq!(
            store
                .write_text("items/a/doc.md", "# Title C\n\nBody C\n", 10_500)
                .unwrap(),
            0
        );
        assert_eq!(store.poll_due(12_000).unwrap(), 0);

        let events = read_events(tmp.path(), Some("")).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["kind"], "file.create");
        assert_eq!(events[0]["heading"], "Title A");
        assert_eq!(events[1]["kind"], "file.update");
        assert_eq!(events[1]["heading"]["from"], "Title A");
        assert_eq!(events[1]["heading"]["to"], "Title C");
        assert_eq!(events[1]["bodyChanged"], true);
    }

    #[test]
    fn batch_groups_nested_writes_and_cleans_up_on_error() {
        let tmp = TempDir::new("batch");
        let mut store = CaptureStore::new(tmp.path(), "dev01", test_config()).unwrap();

        let res: io::Result<()> = store.batch(10_000, |s| {
            assert_eq!(
                s.write_text("items/x/row.toml", "status = \"new\"\n", 10_000)?,
                0
            );
            // Nested batch shares the outer batch token and does not flush early.
            s.batch(10_000, |inner| -> io::Result<()> {
                assert_eq!(
                    inner.write_text("items/x/doc.md", "# Hello\n\nWorld\n", 10_000)?,
                    0
                );
                Ok(())
            })?;
            // Still buffered until outer batch closes.
            assert!(read_events(tmp.path(), Some(""))?.is_empty());
            Ok(())
        });
        res.unwrap();

        let events = read_events(tmp.path(), Some("")).unwrap();
        assert_eq!(events.len(), 2);
        let batch_id = events[0]["batch"].as_str().unwrap();
        assert!(!batch_id.is_empty());
        assert_eq!(events[1]["batch"].as_str().unwrap(), batch_id);

        // Failing batch must close the batch stack cleanly so subsequent writes emit normally.
        let err: Result<(), io::Error> = store.batch(20_000, |s| {
            s.write_text("items/y/row.toml", "status = \"partial\"\n", 20_000)?;
            Err(io::Error::other("simulated failure"))
        });
        assert!(err.is_err());

        // Partial write landed on disk and was flushed; next write outside batch emits immediately without batch tag.
        assert_eq!(
            store
                .write_text("items/z/row.toml", "status = \"after\"\n", 30_000)
                .unwrap(),
            1
        );
        let all = read_events(tmp.path(), Some("")).unwrap();
        assert_eq!(all.len(), 4);
        assert!(all[2]["batch"].as_str().is_some());
        assert!(all[3].get("batch").is_none());
    }

    #[test]
    fn hardcoded_exclusions_and_path_traversal_safety() {
        let tmp = TempDir::new("safety");
        let mut cfg = test_config();
        // Even with a catch-all rule, hardcoded exclusions must never emit.
        cfg.rules.push(CaptureRule {
            pattern: "**".to_string(),
            format: CaptureFormat::Blob,
            ignore_fields: vec![],
            settle_ms: 0,
            max_wait_ms: 0,
        });
        let mut store = CaptureStore::new(tmp.path(), "dev01", cfg).unwrap();

        // Excluded paths still write to disk but emit 0 events.
        assert_eq!(store.write_text("events/other.jsonl", "not-json\n", 1_000).unwrap(), 0);
        assert_eq!(store.write_text("sub/events/other.jsonl", "not-json\n", 1_000).unwrap(), 0);
        assert_eq!(store.write_text("data.wal", "line\n", 1_000).unwrap(), 0);
        assert_eq!(store.write_text(".hidden", "secret", 1_000).unwrap(), 0);
        assert_eq!(store.write_text("dir/.dotfile", "secret", 1_000).unwrap(), 0);

        // Path traversal / invalid paths are rejected before touching disk.
        for bad in [
            "",
            "../escape.txt",
            "a/../../escape.txt",
            "/etc/passwd",
            "a\\b.txt",
            "a//b.txt",
            "./a.txt",
            "a/",
        ] {
            let err = store.write_text(bad, "x", 1_000).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "write bad: {bad}");
            let err = store.remove_file(bad, 1_000).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "remove bad: {bad}");
        }

        // No events emitted by any excluded or rejected path.
        assert_eq!(read_events(tmp.path(), Some("")).unwrap().len(), 0);
    }

    #[test]
    fn scoped_store_writes_to_separate_log_dir_and_parses_back() {
        let tmp = TempDir::new("scoped");
        let content_root = tmp.path().join("alpha");
        let mut store = CaptureStore::with_log_dir(
            &content_root,
            tmp.path(),
            "alpha",
            "dev99",
            test_config(),
        )
        .unwrap();

        assert_eq!(
            store
                .write_text("items/1/row.toml", "status = \"active\"\n", 5_000)
                .unwrap(),
            1
        );
        assert!(content_root.join("items/1/row.toml").exists());

        let events = read_events(tmp.path(), Some("alpha")).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["scope"], "alpha");
        assert_eq!(events[0]["device"], "dev99");
        assert_eq!(events[0]["kind"], "record.create");
        assert_eq!(events[0]["path"], "items/1/row.toml");
    }
    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_target_and_parent_directory() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new("symlink");
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(root.join("items/1")).unwrap();
        fs::create_dir_all(&outside).unwrap();

        let outside_file = outside.join("secret.txt");
        fs::write(&outside_file, b"original").unwrap();
        let outside_dir_file = outside.join("row.toml");
        fs::write(&outside_dir_file, b"status = \"untouched\"\n").unwrap();

        // Symlinked target file inside root pointing outside.
        let linked_file = root.join("items/1/row.toml");
        symlink(&outside_file, &linked_file).unwrap();

        // Symlinked parent directory inside root pointing outside.
        let linked_dir = root.join("items/linked");
        symlink(&outside, &linked_dir).unwrap();

        let mut store = CaptureStore::new(&root, "dev01", test_config()).unwrap();

        let err = store
            .write_bytes("items/1/row.toml", b"status = \"pwned\"\n", 1_000)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read(&outside_file).unwrap(), b"original");

        let err = store.remove_file("items/1/row.toml", 1_100).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(outside_file.exists());
        assert!(fs::symlink_metadata(&linked_file).unwrap().file_type().is_symlink());

        let err = store
            .write_bytes("items/linked/row.toml", b"status = \"pwned\"\n", 1_200)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        let err = store
            .write_bytes("items/linked/new.toml", b"status = \"new\"\n", 1_300)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            fs::read(&outside_dir_file).unwrap(),
            b"status = \"untouched\"\n"
        );
        assert!(!outside.join("new.toml").exists());

        let err = store.remove_file("items/linked/row.toml", 1_400).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(outside_dir_file.exists());

        // Symlinked root_dir itself is also rejected.
        let linked_root = tmp.path().join("linked_root");
        symlink(&outside, &linked_root).unwrap();
        let mut root_store = CaptureStore::new(&linked_root, "dev01", test_config()).unwrap();
        let err = root_store
            .write_bytes("row.toml", b"status = \"pwned\"\n", 1_500)
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            fs::read(&outside_dir_file).unwrap(),
            b"status = \"untouched\"\n"
        );

        assert_eq!(read_events(&root, Some("")).unwrap().len(), 0);
    }
}
