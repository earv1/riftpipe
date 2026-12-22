//! Local sync policy: normal read-write vs read-only sink with optional outbound path allow-list.
//!
//! Wire protocol is unchanged (`PROTOCOL_VERSION` stays identical): sink mode is purely local
//! policy controlling which outbound [`SyncMsg`]s may leave this peer and which paths count as
//! `we_ahead` during anti-entropy comparison.

use serde::{Deserialize, Serialize};

use super::wire::SyncMsg;

/// Maximum total rules (`exact.len() + prefixes.len()`) accepted in a wire [`WirePathFilter`].
pub const WIRE_FILTER_MAX_RULES: usize = 256;
/// Maximum byte length of any single path pattern in a wire [`WirePathFilter`].
pub const WIRE_FILTER_MAX_PATH_LEN: usize = 512;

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

    /// Encode this allow-list as a wire-serializable [`WirePathFilter`].
    pub fn to_wire_filter(&self) -> WirePathFilter {
        if self.rules.is_empty() {
            return WirePathFilter::None;
        }
        let mut exact = Vec::new();
        let mut prefixes = Vec::new();
        for rule in &self.rules {
            match rule {
                AllowRule::Exact(p) => exact.push(p.clone()),
                AllowRule::DirPrefix(p) => prefixes.push(p.clone()),
            }
        }
        WirePathFilter::Allow { exact, prefixes }
    }
}

/// Bounded wire representation of a peer's inbound path filter, carried inside
/// [`SyncMsg::ScopedHello`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WirePathFilter {
    /// Peer accepts all inbound paths (unscoped).
    All,
    /// Peer accepts zero inbound paths (upstream-only).
    None,
    /// Peer accepts only exact paths and/or directory prefixes (ending with `'/'`).
    Allow {
        exact: Vec<String>,
        prefixes: Vec<String>,
    },
}

/// Validated inbound path filter decoded from a [`SyncMsg::Hello`] or [`SyncMsg::ScopedHello`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboundFilter {
    /// All inbound paths are accepted.
    All,
    /// Only paths matching this allow-list are accepted.
    Allow(PathAllowList),
}

impl InboundFilter {
    /// Whether `path` is accepted by this inbound filter.
    pub fn allows(&self, path: &str) -> bool {
        match self {
            Self::All => true,
            Self::Allow(list) => list.allows(path),
        }
    }
}

impl WirePathFilter {
    /// Validate bounds and normalize into an [`InboundFilter`].
    ///
    /// Returns `None` if the filter exceeds [`WIRE_FILTER_MAX_RULES`], contains an empty /
    /// oversized / NUL-containing / traversal pattern, or puts a directory prefix in `exact`
    /// (or vice versa).
    pub fn into_inbound_filter(self) -> Option<InboundFilter> {
        match self {
            Self::All => Some(InboundFilter::All),
            Self::None => Some(InboundFilter::Allow(PathAllowList::empty())),
            Self::Allow { exact, prefixes } => {
                if exact.len().saturating_add(prefixes.len()) > WIRE_FILTER_MAX_RULES {
                    return None;
                }
                let mut rules = Vec::with_capacity(exact.len() + prefixes.len());
                for raw in exact {
                    if raw.is_empty() || raw.len() > WIRE_FILTER_MAX_PATH_LEN || raw.contains('\0')
                    {
                        return None;
                    }
                    let Some(rule @ AllowRule::Exact(_)) = normalize_rule(&raw) else {
                        return None;
                    };
                    if !rules.contains(&rule) {
                        rules.push(rule);
                    }
                }
                for raw in prefixes {
                    if raw.is_empty() || raw.len() > WIRE_FILTER_MAX_PATH_LEN || raw.contains('\0')
                    {
                        return None;
                    }
                    let Some(rule @ AllowRule::DirPrefix(_)) = normalize_rule(&raw) else {
                        return None;
                    };
                    if !rules.contains(&rule) {
                        rules.push(rule);
                    }
                }
                Some(InboundFilter::Allow(PathAllowList { rules }))
            }
        }
    }

    /// Approximate serialized byte footprint for pacing estimates.
    pub fn estimated_bytes(&self) -> usize {
        match self {
            Self::All | Self::None => 4,
            Self::Allow { exact, prefixes } => {
                16 + exact.iter().map(|s| s.len() + 4).sum::<usize>()
                    + prefixes.iter().map(|s| s.len() + 4).sum::<usize>()
            }
        }
    }
}

/// Normalized relative-path allow-list used by [`SyncMode::Sink`] and [`SyncMode::Scoped`].
pub type PathAllowList = OutboundAllowList;

/// Local inbound/outbound replication policy for a sync peer.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SyncMode {
    /// Normal bidirectional sync: receives all inbound paths and publishes local edits/replies
    /// for all paths.
    #[default]
    ReadWrite,
    /// Read-only / sink peer: receives all inbound updates, but suppresses outbound data
    /// mutations, deletes, tombstones, and state replies except for paths matching the
    /// [`OutboundAllowList`].
    Sink(OutboundAllowList),
    /// Scoped / hub-and-spoke peer: accepts inbound data only for paths matching `inbound`, and
    /// publishes outbound data only for paths matching `outbound`.
    ///
    /// Example for an upstream metrics writer (node A) composing with a sink running
    /// `SyncMode::sink_allowing(["checkpoints/"])`:
    /// `SyncMode::scoped(["checkpoints/node-a.json"], ["metrics/node-a/"])`.
    Scoped {
        inbound: PathAllowList,
        outbound: PathAllowList,
    },
    /// Write-only / source peer (e.g. `Role::Drop`): publishes all outbound paths and applies
    /// zero inbound data mutations from other peers.
    Source,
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

    /// Write-only source peer: publishes all outbound paths and accepts zero inbound data mutations.
    pub fn source() -> Self {
        Self::Source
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

    /// Scoped peer with explicit `inbound` and `outbound` relative path allow-lists.
    pub fn scoped<I1, S1, I2, S2>(inbound: I1, outbound: I2) -> Self
    where
        I1: IntoIterator<Item = S1>,
        S1: AsRef<str>,
        I2: IntoIterator<Item = S2>,
        S2: AsRef<str>,
    {
        Self::Scoped {
            inbound: PathAllowList::new(inbound),
            outbound: PathAllowList::new(outbound),
        }
    }

    /// Upstream-only writer peer: publishes only paths matching `outbound` and applies zero
    /// inbound data mutations from other peers.
    pub fn upstream_only<I, S>(outbound: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self::Scoped {
            inbound: PathAllowList::empty(),
            outbound: PathAllowList::new(outbound),
        }
    }

    /// True when in [`Self::ReadWrite`] mode.
    pub fn is_read_write(&self) -> bool {
        matches!(self, Self::ReadWrite)
    }

    /// True when in [`Self::Sink`] mode (strict or allow-listed).
    pub fn is_sink(&self) -> bool {
        matches!(self, Self::Sink(_))
    }

    /// True when in [`Self::Scoped`] mode.
    pub fn is_scoped(&self) -> bool {
        matches!(self, Self::Scoped { .. })
    }

    /// True when in [`Self::Source`] mode.
    pub fn is_source(&self) -> bool {
        matches!(self, Self::Source)
    }

    /// True when in [`Self::Sink`] mode with an empty allow-list (zero outbound data paths).
    pub fn is_strict_sink(&self) -> bool {
        matches!(self, Self::Sink(allow) if allow.is_empty())
    }

    /// True when this mode can publish at least one outbound path (false for strict sink or a
    /// scoped peer with an empty outbound allow-list).
    pub fn has_outbound(&self) -> bool {
        match self {
            Self::ReadWrite | Self::Source => true,
            Self::Sink(allow) => !allow.is_empty(),
            Self::Scoped { outbound, .. } => !outbound.is_empty(),
        }
    }

    /// The outbound allow-list when restricted (`Sink` or `Scoped`), or `None` in [`Self::ReadWrite`] or [`Self::Source`].
    pub fn allow_list(&self) -> Option<&OutboundAllowList> {
        match self {
            Self::ReadWrite | Self::Source => None,
            Self::Sink(allow) => Some(allow),
            Self::Scoped { outbound, .. } => Some(outbound),
        }
    }

    /// The inbound allow-list when in [`Self::Scoped`] or [`Self::Source`] mode, or `None` when
    /// all inbound paths are accepted (`ReadWrite` or `Sink`).
    pub fn inbound_allow_list(&self) -> Option<&PathAllowList> {
        static EMPTY_INBOUND: PathAllowList = PathAllowList { rules: Vec::new() };
        match self {
            Self::ReadWrite | Self::Sink(_) => None,
            Self::Source => Some(&EMPTY_INBOUND),
            Self::Scoped { inbound, .. } => Some(inbound),
        }
    }

    /// True when this mode accepts all inbound paths (`ReadWrite` or `Sink`).
    pub fn allows_all_inbound(&self) -> bool {
        self.inbound_allow_list().is_none()
    }

    /// Whether inbound data mutations/deletes for `path` are accepted in this mode.
    pub fn allows_inbound_path(&self, path: &str) -> bool {
        match self {
            Self::ReadWrite | Self::Sink(_) => true,
            Self::Source => false,
            Self::Scoped { inbound, .. } => inbound.allows(path),
        }
    }

    /// Whether outbound data mutations/replies for `path` are permitted in this mode.
    pub fn allows_outbound_path(&self, path: &str) -> bool {
        match self {
            Self::ReadWrite | Self::Source => true,
            Self::Sink(allow) => allow.allows(path),
            Self::Scoped { outbound, .. } => outbound.allows(path),
        }
    }

    /// Pure inbound filter over every [`SyncMsg`] variant.
    ///
    /// Non-data protocol messages (`Hello`, `Resync`, `Version`) always pass through so peers can
    /// compare digests and answer allowed resyncs. Every data mutation, delete, tombstone, or
    /// strategy advertisement is accepted when [`Self::allows_inbound_path`] permits its path.
    pub fn filter_inbound(&self, msg: SyncMsg) -> Option<SyncMsg> {
        if self.allows_all_inbound() {
            return Some(msg);
        }
        match &msg {
            SyncMsg::Hello { .. }
            | SyncMsg::ScopedHello { .. }
            | SyncMsg::Resync { .. }
            | SyncMsg::Version { .. }
            | SyncMsg::StateDigest { .. }
            | SyncMsg::ResyncRequest => Some(msg),
            SyncMsg::TextDelta { path, .. }
            | SyncMsg::Lww { path, .. }
            | SyncMsg::StratAdvert { path, .. }
            | SyncMsg::StratDelta { path, .. }
            | SyncMsg::StratDelete { path, .. }
            | SyncMsg::Delete { path, .. }
            | SyncMsg::Restore { path, .. }
            | SyncMsg::WalFrames { path, .. }
            | SyncMsg::Record { path, .. } | SyncMsg::BlobManifest { path, .. } => self.allows_inbound_path(path).then_some(msg),
        }
    }

    /// Pure outbound filter over every [`SyncMsg`] variant.
    ///
    /// Non-data protocol / read-request messages (`Hello`, `Resync`, `Version`) are always
    /// allowed so peers can advertise state and recover missing files.
    /// Every data mutation, delete, tombstone, or strategy advertisement is allowed in
    /// [`Self::ReadWrite`] and otherwise only when [`Self::allows_outbound_path`] permits it.
    pub fn filter_outbound(&self, msg: SyncMsg) -> Option<SyncMsg> {
        if self.is_read_write() || self.is_source() {
            return Some(msg);
        }
        match &msg {
            SyncMsg::Hello { .. }
            | SyncMsg::ScopedHello { .. }
            | SyncMsg::Resync { .. }
            | SyncMsg::Version { .. }
            | SyncMsg::StateDigest { .. }
            | SyncMsg::ResyncRequest => Some(msg),
            SyncMsg::TextDelta { path, .. }
            | SyncMsg::Lww { path, .. }
            | SyncMsg::StratAdvert { path, .. }
            | SyncMsg::StratDelta { path, .. }
            | SyncMsg::StratDelete { path, .. }
            | SyncMsg::Delete { path, .. }
            | SyncMsg::Restore { path, .. }
            | SyncMsg::WalFrames { path, .. }
            | SyncMsg::Record { path, .. } | SyncMsg::BlobManifest { path, .. } => self.allows_outbound_path(path).then_some(msg),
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

        // Allow-listed sink: Hello-first NeighborUp emits Version + AuthComplete + Hello and zero
        // blind full_state() data messages.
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
        assert!(allow_msgs.iter().any(|(_, _, m)| matches!(m, MeshMsg::Version { .. })));
        assert!(allow_msgs.iter().any(|(_, _, m)| matches!(m, MeshMsg::AuthComplete { .. })));
        assert!(allow_msgs
            .iter()
            .any(|(_, _, m)| matches!(m, MeshMsg::Sync(SyncMsg::Hello { .. }))));
        let allow_data_paths: Vec<String> = allow_msgs
            .iter()
            .filter_map(|(_, _, m)| match m {
                MeshMsg::Sync(s) if !s.is_read_request() => s.path().map(str::to_owned),
                _ => None,
            })
            .collect();
        assert!(
            allow_data_paths.is_empty(),
            "Hello-first NeighborUp must not emit blind full_state data: {allow_data_paths:?}"
        );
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

    #[test]
    fn scoped_mode_filters_inbound_and_outbound_independently_and_gates_hello() {
        let mode = SyncMode::scoped(["checkpoints/node-a.json"], ["metrics/node-a/"]);
        assert!(mode.is_scoped());
        assert!(mode.has_outbound());
        assert!(mode.allows_inbound_path("checkpoints/node-a.json"));
        assert!(!mode.allows_inbound_path("checkpoints/node-b.json"));
        assert!(!mode.allows_inbound_path("metrics/node-b/day.wal"));
        assert!(mode.allows_outbound_path("metrics/node-a/day.wal"));
        assert!(!mode.allows_outbound_path("metrics/node-b/day.wal"));
        assert!(!mode.allows_outbound_path("checkpoints/node-a.json"));

        let upstream = SyncMode::upstream_only(["metrics/node-a/"]);
        assert!(upstream.is_scoped());
        assert!(upstream.has_outbound());
        assert!(!upstream.allows_inbound_path("checkpoints/node-a.json"));
        assert!(upstream.allows_outbound_path("metrics/node-a/day.wal"));

        // Inbound filter drops every data variant outside `inbound` while keeping Hello/Resync/Version.
        for (name, msg) in all_sync_msg_variants("metrics/node-b/day.wal") {
            let kept = mode.filter_inbound(msg).is_some();
            let expected = matches!(name, "Hello" | "Resync" | "Version");
            assert_eq!(kept, expected, "scoped filter_inbound mismatch for {name}");
        }
        for (name, msg) in all_sync_msg_variants("checkpoints/node-a.json") {
            assert!(mode.filter_inbound(msg).is_some(), "inbound allow-listed {name} must pass");
        }

        // compare_hello_in_mode: peer B's WAL and checkpoint must NOT trigger `they_ahead` on A,
        // while A's own checkpoint from the sink DOES trigger `they_ahead` on A.
        let mut peer_a = Syncer::new("node-a");
        let _ = peer_a.local_wal("metrics/node-a/day.wal", &["a0"]);

        let mut peer_b = Syncer::new("node-b");
        let _ = peer_b.local_wal("metrics/node-b/day.wal", &["b0"]);
        let _ = peer_b.local_lww("checkpoints/node-b.json", b"{}".to_vec(), 10);

        let cmp_b = peer_a.compare_hello_in_mode(&peer_b.hello(), &mode).unwrap();
        assert!(!cmp_b.they_ahead, "node-a must ignore node-b's out-of-scope paths in Hello");
        assert!(cmp_b.we_ahead, "node-a still sees its own outbound WAL ahead of peer_b");

        let mut sink = Syncer::new("sink");
        for m in peer_a.full_state() {
            sink.receive(m);
        }
        for m in peer_b.full_state() {
            sink.receive(m);
        }
        let _ = sink.local_lww("checkpoints/node-a.json", b"{\"seq\":0}".to_vec(), 20);
        let cmp_sink_before = peer_a.compare_hello_in_mode(&sink.hello(), &mode).unwrap();
        assert!(!cmp_sink_before.we_ahead, "sink already holds node-a's WAL");
        assert!(cmp_sink_before.they_ahead, "node-a must notice its allow-listed inbound checkpoint");

        for m in sink.full_state() {
            if let Some(allowed) = mode.filter_inbound(m) {
                peer_a.receive(allowed);
            }
        }
        let cmp_sink_after = peer_a.compare_hello_in_mode(&sink.hello(), &mode).unwrap();
        assert!(cmp_sink_after.consistent(), "node-a and sink must settle consistent with zero churn");
    }

    #[test]
    fn source_mode_publishes_all_outbound_and_drops_all_inbound_mutations() {
        let mode = SyncMode::source();
        assert!(mode.is_source());
        assert!(!mode.is_sink());
        assert!(mode.has_outbound());
        assert!(!mode.allows_all_inbound());
        assert!(mode.allows_outbound_path("drop-1/file.bin"));
        assert!(!mode.allows_inbound_path("drop-1/file.bin"));

        // All outbound variants pass through unchanged.
        for (name, msg) in all_sync_msg_variants("drop-1/file.bin") {
            assert!(
                mode.filter_outbound(msg).is_some(),
                "source mode must publish outbound {name}"
            );
        }

        // Only control messages (Hello, Resync, Version) pass inbound; all data mutations are dropped.
        for (name, msg) in all_sync_msg_variants("host/secret.txt") {
            let kept = mode.filter_inbound(msg).is_some();
            let expected = matches!(name, "Hello" | "Resync" | "Version");
            assert_eq!(kept, expected, "source filter_inbound mismatch for {name}");
        }

        // compare_hello_in_mode: remote peer's files must NEVER trigger `they_ahead`.
        let mut dropper = Syncer::new("dropper");
        let _ = dropper.local_lww("drop-1/receipt.bin", b"ok".to_vec(), 1);
        let mut host = Syncer::new("host");
        let _ = host.local_lww("host/private.txt", b"secret".to_vec(), 1);

        let cmp = dropper.compare_hello_in_mode(&host.hello(), &mode).unwrap();
        assert!(!cmp.they_ahead, "source mode must never request inbound files from remote Hello");
        assert!(cmp.we_ahead, "source mode still sees its own outbound files ahead of remote");
    }
}
