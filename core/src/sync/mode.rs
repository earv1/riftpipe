//! Local sync policy: normal read-write vs read-only sink with optional outbound path allow-list.
//!
//! Wire protocol is unchanged (`PROTOCOL_VERSION` stays identical): sink mode is purely local
//! policy controlling which outbound [`SyncMsg`]s may leave this peer and which paths count as
//! `we_ahead` during anti-entropy comparison.

use super::wire::SyncMsg;

/// One normalized allow-list entry.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AllowRule {
    /// Directory prefix ending with `'/'` (e.g. `"checkpoints/"`), matching any descendant path.
    DirPrefix(String),
    /// Exact relative file path (e.g. `"checkpoints/cursor.json"`).
    Exact(String),
}

impl AllowRule {
    fn as_str(&self) -> &str {
        match self {
            Self::DirPrefix(p) | Self::Exact(p) => p.as_str(),
        }
    }

    fn matches(&self, normalized_path: &str) -> bool {
        match self {
            Self::DirPrefix(prefix) => normalized_path.starts_with(prefix.as_str()),
            Self::Exact(exact) => normalized_path == exact.as_str(),
        }
    }
}

/// Normalize a user-supplied allow-list pattern into a clean relative POSIX rule.
///
/// Rejects empty patterns, absolute paths (leading `/` or `\`), and any `..` traversal segment.
fn normalize_rule(raw: &str) -> Option<AllowRule> {
    if raw.is_empty() {
        return None;
    }
    let slash = raw.replace('\\', "/");
    if slash.starts_with('/') {
        return None;
    }
    let is_dir = slash.ends_with('/');
    let mut parts = Vec::new();
    for seg in slash.split('/') {
        if seg == ".." {
            return None;
        }
        if seg.is_empty() || seg == "." {
            continue;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return None;
    }
    let mut joined = parts.join("/");
    if is_dir {
        joined.push('/');
        Some(AllowRule::DirPrefix(joined))
    } else {
        Some(AllowRule::Exact(joined))
    }
}

/// Normalize a candidate relative sync path for matching against [`AllowRule`]s.
///
/// Rejects empty paths, absolute paths, and any `..` segment.
fn normalize_path(raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let slash = raw.replace('\\', "/");
    if slash.starts_with('/') {
        return None;
    }
    let mut parts = Vec::new();
    for seg in slash.split('/') {
        if seg == ".." {
            return None;
        }
        if seg.is_empty() || seg == "." {
            continue;
        }
        parts.push(seg);
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// Relative-path allow-list for outbound mutations from a [`SyncMode::Sink`] peer.
///
/// Patterns are normalized to clean forward-slash relative paths:
/// - A trailing `'/'` (e.g. `"checkpoints/"`) matches any file underneath that directory
///   (`"checkpoints/a.json"`, `"checkpoints/sub/b.json"`), and never a sibling prefix like
///   `"checkpoints2/a.json"`.
/// - Without a trailing `'/'` (e.g. `"checkpoints/cursor.json"`), the rule matches only that
///   exact relative path.
/// - Empty patterns, absolute paths, and patterns containing `..` are safely ignored.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutboundAllowList {
    rules: Vec<AllowRule>,
}

impl OutboundAllowList {
    /// An empty allow-list: no outbound data paths are permitted (strict read-only sink).
    pub fn empty() -> Self {
        Self { rules: Vec::new() }
    }

    /// Build an allow-list from relative path patterns (directories end with `'/'`).
    /// Invalid patterns (empty, absolute, or containing `..`) are ignored; duplicates are dropped.
    pub fn new<I, S>(patterns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut rules = Vec::new();
        for pat in patterns {
            if let Some(rule) = normalize_rule(pat.as_ref()) {
                if !rules.contains(&rule) {
                    rules.push(rule);
                }
            }
        }
        Self { rules }
    }

    /// True when no outbound data paths are permitted.
    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Whether `path` is permitted to be published outbound.
    pub fn allows(&self, path: &str) -> bool {
        if self.rules.is_empty() {
            return false;
        }
        let Some(norm) = normalize_path(path) else {
            return false;
        };
        self.rules.iter().any(|r| r.matches(&norm))
    }

    /// Normalized pattern strings currently in this allow-list.
    pub fn patterns(&self) -> Vec<&str> {
        self.rules.iter().map(AllowRule::as_str).collect()
    }
}

/// Outbound publication mode for a sync peer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SyncMode {
    /// Normal bidirectional sync: local edits and replies for all paths are published.
    #[default]
    ReadWrite,
    /// Read-only / sink peer: receives all inbound updates, but suppresses outbound data
    /// mutations, deletes, tombstones, and state replies except for paths matching the
    /// [`OutboundAllowList`].
    Sink(OutboundAllowList),
}

impl SyncMode {
    /// Normal bidirectional read-write mode.
    pub fn read_write() -> Self {
        Self::ReadWrite
    }

    /// Strict read-only sink: accepts all inbound sync data and emits zero outbound data mutations.
    pub fn sink() -> Self {
        Self::Sink(OutboundAllowList::empty())
    }

    /// Sink peer that may also publish outbound changes under the given relative path patterns
    /// (for example `["checkpoints/"]` for consumer checkpoints).
    pub fn sink_allowing<I, S>(patterns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self::Sink(OutboundAllowList::new(patterns))
    }

    /// True when in [`Self::ReadWrite`] mode.
    pub fn is_read_write(&self) -> bool {
        matches!(self, Self::ReadWrite)
    }

    /// True when in [`Self::Sink`] mode (strict or allow-listed).
    pub fn is_sink(&self) -> bool {
        matches!(self, Self::Sink(_))
    }

    /// True when in [`Self::Sink`] mode with an empty allow-list (zero outbound data paths).
    pub fn is_strict_sink(&self) -> bool {
        matches!(self, Self::Sink(allow) if allow.is_empty())
    }

    /// The outbound allow-list when in [`Self::Sink`] mode, or `None` in [`Self::ReadWrite`].
    pub fn allow_list(&self) -> Option<&OutboundAllowList> {
        match self {
            Self::ReadWrite => None,
            Self::Sink(allow) => Some(allow),
        }
    }

    /// Whether outbound data mutations/replies for `path` are permitted in this mode.
    pub fn allows_outbound_path(&self, path: &str) -> bool {
        match self {
            Self::ReadWrite => true,
            Self::Sink(allow) => allow.allows(path),
        }
    }

    /// Pure outbound filter over every [`SyncMsg`] variant.
    ///
    /// Non-data protocol / read-request messages (`Hello`, `Resync`, `Version`) are always
    /// allowed so sinks can advertise what they already hold on disk and recover missing state.
    /// Every data mutation, delete, tombstone, or strategy advertisement is allowed in
    /// [`Self::ReadWrite`] and otherwise only when its path matches the sink's allow-list.
    pub fn filter_outbound(&self, msg: SyncMsg) -> Option<SyncMsg> {
        if self.is_read_write() {
            return Some(msg);
        }
        match &msg {
            SyncMsg::Hello { .. } | SyncMsg::Resync { .. } | SyncMsg::Version { .. } => Some(msg),
            SyncMsg::TextDelta { path, .. }
            | SyncMsg::Lww { path, .. }
            | SyncMsg::StratAdvert { path, .. }
            | SyncMsg::StratDelta { path, .. }
            | SyncMsg::StratDelete { path, .. }
            | SyncMsg::Delete { path, .. }
            | SyncMsg::Restore { path, .. }
            | SyncMsg::WalFrames { path, .. }
            | SyncMsg::Record { path, .. } => self.allows_outbound_path(path).then_some(msg),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_types::wal::Frame;
    use crate::sync::antientropy::AntiEntropy;
    use crate::sync::session::{auth_complete_answer_in_mode, neighbor_up_catchup_in_mode};
    use crate::sync::{MeshMsg, Syncer};
    use crate::security::auth_session::{AuthConfig, AuthSession};

    #[test]
    fn allow_list_normalization_and_matching() {
        let allow = OutboundAllowList::new([
            "checkpoints/",
            "./checkpoints//",
            "state\\cursor.json",
            "nested\\sub\\",
            "",
            "/",
            ".",
            "./",
            "..",
            "../escape.txt",
            "checkpoints/../escape.txt",
            "/abs/path.txt",
            "\\abs\\win.txt",
        ]);
        assert!(!allow.is_empty());
        assert_eq!(allow.patterns(), vec!["checkpoints/", "state/cursor.json", "nested/sub/"]);

        // Directory prefix matching
        assert!(allow.allows("checkpoints/a.json"));
        assert!(allow.allows("checkpoints/deep/b.wal"));
        assert!(allow.allows("./checkpoints/a.json"));
        assert!(allow.allows("checkpoints\\a.json"));
        assert!(allow.allows("nested/sub/item.md"));
        // Prefix boundary: sibling directory or bare dir name must NOT match
        assert!(!allow.allows("checkpoints2/a.json"));
        assert!(!allow.allows("checkpoints"));
        assert!(!allow.allows("other/checkpoints/a.json"));

        // Exact file matching
        assert!(allow.allows("state/cursor.json"));
        assert!(!allow.allows("state/cursor.json/extra"));
        assert!(!allow.allows("state/cursor.json2"));
        assert!(!allow.allows("state/other.json"));

        // Unsafe / invalid candidate paths
        assert!(!allow.allows(""));
        assert!(!allow.allows("/checkpoints/a.json"));
        assert!(!allow.allows("checkpoints/../secret.txt"));
        assert!(!allow.allows(".."));
    }

    #[test]
    fn strict_sink_allows_nothing_outbound() {
        let mode = SyncMode::sink();
        assert!(mode.is_sink());
        assert!(mode.is_strict_sink());
        assert!(!mode.is_read_write());
        assert!(!mode.allows_outbound_path("checkpoints/a.json"));
        assert!(!mode.allows_outbound_path("notes.md"));
    }

    fn all_sync_msg_variants(path: &str) -> Vec<(&'static str, SyncMsg)> {
        vec![
            (
                "Hello",
                SyncMsg::Hello {
                    versions: vec![(path.into(), vec![("a".into(), 1)])],
                    lww_versions: vec![(path.into(), 10)],
                },
            ),
            (
                "TextDelta",
                SyncMsg::TextDelta {
                    path: path.into(),
                    ops: vec![1, 2],
                    vv: vec![("a".into(), 1)],
                    origin: Some(("a".into(), 1)),
                },
            ),
            ("Resync", SyncMsg::Resync { path: path.into() }),
            ("Lww", SyncMsg::Lww { path: path.into(), version: 5, bytes: b"hi".to_vec() }),
            ("StratAdvert", SyncMsg::StratAdvert { path: path.into(), sv: vec![1], reply: true }),
            ("StratDelta", SyncMsg::StratDelta { path: path.into(), bytes: vec![2] }),
            ("Version", SyncMsg::Version { proto: 9 }),
            ("StratDelete", SyncMsg::StratDelete { path: path.into(), ids: vec![1], seen: vec![] }),
            (
                "Delete",
                SyncMsg::Delete {
                    path: path.into(),
                    ids: vec![1],
                    seen: vec![],
                    origin: None,
                    vv: vec![],
                    version: 5,
                },
            ),
            ("Restore", SyncMsg::Restore { path: path.into(), ids: vec![1] }),
            (
                "WalFrames",
                SyncMsg::WalFrames {
                    path: path.into(),
                    frames: vec![Frame {
                        writer: "w".into(),
                        seq: 1,
                        deps: Vec::new(),
                        payload: "x".into(),
                    }],
                },
            ),
            ("Record", SyncMsg::Record { path: path.into(), fields: vec![] }),
        ]
    }

    #[test]
    fn filter_outbound_covers_every_sync_msg_variant() {
        let rw = SyncMode::read_write();
        for (name, msg) in all_sync_msg_variants("notes.md") {
            assert!(rw.filter_outbound(msg).is_some(), "ReadWrite must pass {name}");
        }

        let strict = SyncMode::sink();
        for (name, msg) in all_sync_msg_variants("checkpoints/c.json") {
            let kept = strict.filter_outbound(msg).is_some();
            let expected = matches!(name, "Hello" | "Resync" | "Version");
            assert_eq!(kept, expected, "strict sink filter mismatch for {name}");
        }

        let allowed = SyncMode::sink_allowing(["checkpoints/"]);
        for (name, msg) in all_sync_msg_variants("checkpoints/c.json") {
            assert!(
                allowed.filter_outbound(msg).is_some(),
                "allow-listed sink must pass {name} for checkpoints/c.json"
            );
        }
        for (name, msg) in all_sync_msg_variants("checkpoints2/c.json") {
            let kept = allowed.filter_outbound(msg).is_some();
            let expected = matches!(name, "Hello" | "Resync" | "Version");
            assert_eq!(
                kept, expected,
                "allow-listed sink must block {name} for checkpoints2/c.json"
            );
        }
    }

    #[test]
    fn compare_hello_in_mode_avoids_sink_anti_entropy_churn() {
        let mut writer = Syncer::new("writer");
        let mut sink = Syncer::new("sink");

        // Shared baseline synced from writer to sink.
        let m_md = writer.local_text("notes.md", "hello").unwrap();
        let m_lww = writer.local_lww("data.bin", b"v1".to_vec(), 100);
        let m_wal = writer.wal_observe("events.wal", "line1\n").msg.unwrap();
        for m in [m_md, m_lww, m_wal] {
            sink.receive(m);
        }

        // Sink makes local edits/deletes outside allow_outbound AND an edit inside checkpoints/.
        sink.local_text("notes.md", "hello local-only");
        sink.local_lww("scratch.bin", b"local".to_vec(), 200);
        sink.local_delete("data.bin");
        sink.wal_observe("events.wal", "line1\nlocal-line\n");

        let writer_hello = writer.hello();

        // Strict sink: we_ahead must be FALSE despite local edits/deletes, so AE stays consistent.
        let strict = SyncMode::sink();
        let cmp = sink.compare_hello_in_mode(&writer_hello, &strict).unwrap();
        assert!(!cmp.we_ahead, "strict sink must not claim we_ahead for suppressed paths");
        assert!(!cmp.they_ahead, "writer has nothing newer than sink");
        assert!(cmp.consistent());

        // Feed into AntiEntropy: neighbor is confirmed, no inconsistent reset churn.
        let mut ae = AntiEntropy::new(0, 42);
        let peer_id = [9u8; 32];
        ae.on_neighbor_up(0, peer_id);
        let resets_before = ae.stats().resets;
        ae.on_hello(1_000, peer_id, cmp);
        assert_eq!(ae.stats().resets, resets_before, "consistent sink Hello must not reset AE");

        // When writer advances, strict sink STILL observes they_ahead = true.
        writer.local_lww("fresh.bin", b"from-writer".to_vec(), 300);
        let cmp2 = sink.compare_hello_in_mode(&writer.hello(), &strict).unwrap();
        assert!(!cmp2.we_ahead);
        assert!(cmp2.they_ahead, "sink must still notice when writer is ahead");

        // Allow-listed sink: local edit under checkpoints/ DOES set we_ahead = true.
        let allow = SyncMode::sink_allowing(["checkpoints/"]);
        let cmp_before_cp = sink.compare_hello_in_mode(&writer_hello, &allow).unwrap();
        assert!(!cmp_before_cp.we_ahead);

        sink.local_lww("checkpoints/cursor.json", b"{\"seq\":5}".to_vec(), 400);
        let cmp_after_cp = sink.compare_hello_in_mode(&writer_hello, &allow).unwrap();
        assert!(cmp_after_cp.we_ahead, "allow-listed sink must report we_ahead for checkpoints/");
    }

    #[test]
    fn neighbor_up_catchup_and_auth_complete_respect_sync_mode() {
        let auth = AuthSession::new(AuthConfig::native());
        let mut syncer = Syncer::new("sink");
        syncer.local_text("notes.md", "inbound");
        syncer.local_lww("data.bin", b"inbound".to_vec(), 100);
        syncer.local_lww("checkpoints/c.json", b"{\"n\":1}".to_vec(), 100);
        syncer.wal_observe("events.wal", "e1\n");

        // Strict sink: Version + AuthComplete + Hello, ZERO full_state data messages.
        let strict_msgs = neighbor_up_catchup_in_mode(
            &auth,
            &syncer,
            [1u8; 32],
            false,
            true,
            false,
            true,
            |_| false,
            &SyncMode::sink(),
        );
        assert!(strict_msgs.iter().any(|(_, _, m)| matches!(m, MeshMsg::Version { .. })));
        assert!(strict_msgs.iter().any(|(_, _, m)| matches!(m, MeshMsg::AuthComplete { .. })));
        assert!(strict_msgs
            .iter()
            .any(|(_, _, m)| matches!(m, MeshMsg::Sync(SyncMsg::Hello { .. }))));
        let data_paths: Vec<String> = strict_msgs
            .iter()
            .filter_map(|(_, _, m)| match m {
                MeshMsg::Sync(s) if !s.is_read_request() => s.path().map(str::to_owned),
                _ => None,
            })
            .collect();
        assert!(data_paths.is_empty(), "strict sink emitted data on NeighborUp: {data_paths:?}");

        // Allow-listed sink: Version + AuthComplete + Hello + ONLY checkpoints/c.json.
        let allow_msgs = neighbor_up_catchup_in_mode(
            &auth,
            &syncer,
            [1u8; 32],
            false,
            true,
            false,
            true,
            |_| false,
            &SyncMode::sink_allowing(["checkpoints/"]),
        );
        let allow_data_paths: Vec<String> = allow_msgs
            .iter()
            .filter_map(|(_, _, m)| match m {
                MeshMsg::Sync(s) if !s.is_read_request() => s.path().map(str::to_owned),
                _ => None,
            })
            .collect();
        assert_eq!(allow_data_paths, vec!["checkpoints/c.json".to_string()]);

        // auth_complete_answer_in_mode preserves AuthComplete + Hello in strict sink mode.
        let ans = auth_complete_answer_in_mode(
            &auth,
            &syncer,
            [1u8; 32],
            false,
            true,
            false,
            |_| false,
            &SyncMode::sink(),
        );
        assert!(ans.iter().any(|(_, _, m)| matches!(m, MeshMsg::AuthComplete { .. })));
        assert!(ans.iter().any(|(_, _, m)| matches!(m, MeshMsg::Sync(SyncMsg::Hello { .. }))));
    }
}
