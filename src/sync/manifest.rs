//! The workspace manifest — `riftpipe.toml` (DESIGN.md §17). Maps resource
//! paths to sync algorithms ([`Kind`]) by glob, with a fallback `default`. This
//! is how "different algorithms for different things" is expressed:
//!
//! ```toml
//! default = "rsync-file"        # anything not matched below
//!
//! [[rule]]
//! glob = "**/*.md"              # prose merges char-by-char
//! algo = "text-crdt"
//!
//! [[rule]]
//! glob = "state/**"            # game/db state: append-only log
//! algo = "wal-db"
//! ```
//!
//! Globs are matched against the resource's `/`-separated relative path. `*`
//! matches within a path segment, `**` crosses segments, `?` is one non-`/`
//! char. First matching rule wins; otherwise `default`.
//!
//! `[[table]]` entries are query hints for rows as documents (DESIGN.md §17.8;
//! `<dir>/<id>/row.toml`) — read by `riftpipe query`, never by sync:
//!
//! ```toml
//! [[table]]
//! name = "contacts"                 # rows live in <dir or name>/<id>/row.toml
//! fields = { name = "string", age = "int", vip = "bool" }
//! text = ["notes"]                  # <id>/notes.md — a text-CRDT field
//! index = ["vip"]
//! ```

use serde::Deserialize;

use crate::file_types::strategy::Kind;

#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    #[serde(default = "default_kind")]
    pub default: Kind,
    #[serde(default, rename = "rule")]
    pub rules: Vec<Rule>,
    /// Query hints only, parsed leniently ([`lenient_tables`]): a malformed `[[table]]` is dropped,
    /// never an error — a hint must not stop a sync session from starting.
    #[serde(default, rename = "table", deserialize_with = "lenient_tables")]
    pub tables: Vec<TableSpec>,
}

/// A row field's type hint (`[[table]] fields`). A type this build doesn't know (e.g. one a later
/// version adds) is `Unknown`, read as untyped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FieldType {
    String,
    Int,
    Float,
    Bool,
    #[serde(other)]
    Unknown,
}

/// `[[table]]` entries that parse as a [`TableSpec`]; anything else (a missing `name`, a non-string
/// type, `table` not being an array of tables) is skipped.
fn lenient_tables<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<TableSpec>, D::Error> {
    let value = toml::Value::deserialize(d)?;
    let toml::Value::Array(entries) = value else { return Ok(Vec::new()) };
    Ok(entries.into_iter().filter_map(|e| e.try_into::<TableSpec>().ok()).collect())
}

/// Query hints for a table of rows (`<dir>/<id>/row.toml`) — never affect sync.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TableSpec {
    pub name: String,
    #[serde(default)]
    pub dir: Option<String>,
    #[serde(default)]
    pub fields: std::collections::BTreeMap<String, FieldType>,
    #[serde(default)]
    pub text: Vec<String>,
    #[serde(default)]
    pub index: Vec<String>,
}

impl TableSpec {
    /// A table with no hints: rows under `<name>/`, every field untyped.
    pub fn new(name: &str) -> Self {
        TableSpec {
            name: name.to_string(),
            dir: None,
            fields: Default::default(),
            text: Vec::new(),
            index: Vec::new(),
        }
    }

    /// The directory holding the rows: `dir`, else the table's name.
    pub fn dir(&self) -> &str {
        self.dir.as_deref().unwrap_or(&self.name)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Rule {
    pub glob: String,
    pub algo: Kind,
    /// Where matching resources keep their bytes. Absent → inherit the run's
    /// global mode (`--memory` or the default file mirror).
    #[serde(default)]
    pub backing: Option<BackingChoice>,
}

/// A rule's explicit byte-store choice (DESIGN.md §17.5): RAM (surfaced via the
/// `process` sidecar) or a file on disk. Rule-level wins over the global flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackingChoice {
    Memory,
    File,
}

fn default_kind() -> Kind {
    // rsync works on any bytes, so it's the safe catch-all; opt specific globs
    // into text-crdt / wal-db / image as needed.
    Kind::RsyncFile
}

impl Default for Manifest {
    fn default() -> Self {
        Manifest {
            default: default_kind(),
            rules: Vec::new(),
            tables: Vec::new(),
        }
    }
}

impl Manifest {
    /// Parse a manifest from TOML source.
    pub fn parse(src: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(src)
    }

    /// Load `riftpipe.toml` from `path`; fall back to the default manifest
    /// (all-rsync) if it's missing. A present-but-broken file is a hard error.
    pub fn load_or_default(path: &std::path::Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(src) => Self::parse(&src).map_err(|e| format!("{}: {e}", path.display())),
            Err(_) => Ok(Self::default()),
        }
    }

    /// The algorithm assigned to `rel_path` — first matching rule, else default.
    pub fn kind_for(&self, rel_path: &str) -> Kind {
        self.rules
            .iter()
            .find(|r| glob_match(&r.glob, rel_path))
            .map(|r| r.algo)
            .unwrap_or(self.default)
    }

    /// The backing the manifest assigns to `rel_path`, if any: the first
    /// matching rule's `backing` key (same first-match-wins rule as
    /// [`kind_for`](Self::kind_for)). `None` — no rule matched, or the matching
    /// rule has no `backing` — means "inherit the global `--memory` mode".
    pub fn backing_for(&self, rel_path: &str) -> Option<BackingChoice> {
        self.rules
            .iter()
            .find(|r| glob_match(&r.glob, rel_path))
            .and_then(|r| r.backing)
    }

    /// Whether any rule pins its resources to RAM (`backing = "memory"`).
    pub fn has_memory_rule(&self) -> bool {
        self.rules.iter().any(|r| r.backing == Some(BackingChoice::Memory))
    }

    /// Whether any rule pins its resources to disk (`backing = "file"`).
    pub fn has_file_rule(&self) -> bool {
        self.rules.iter().any(|r| r.backing == Some(BackingChoice::File))
    }

    /// The first `[[table]]` named `name`.
    pub fn table(&self, name: &str) -> Option<&TableSpec> {
        self.tables.iter().find(|t| t.name == name)
    }
}

/// Glob match against a `/`-separated path. `*` = any run of non-`/`; `**` = any
/// run including `/`; `?` = one non-`/`.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    glob_rec(pattern.as_bytes(), path.as_bytes())
}

fn glob_rec(p: &[u8], t: &[u8]) -> bool {
    if p.is_empty() {
        return t.is_empty();
    }
    match p[0] {
        b'*' if p.get(1) == Some(&b'*') => {
            // `**` matches any run of characters, including `/`. Consume an
            // optional trailing `/` in the pattern (so `state/**` and `**/x`
            // behave naturally).
            let rest = if p.get(2) == Some(&b'/') { &p[3..] } else { &p[2..] };
            if glob_rec(rest, t) {
                return true;
            }
            (0..t.len()).any(|i| glob_rec(rest, &t[i + 1..]))
        }
        b'*' => {
            // `*` matches any run of non-`/` characters.
            let rest = &p[1..];
            if glob_rec(rest, t) {
                return true;
            }
            let mut i = 0;
            while i < t.len() && t[i] != b'/' {
                if glob_rec(rest, &t[i + 1..]) {
                    return true;
                }
                i += 1;
            }
            false
        }
        b'?' => !t.is_empty() && t[0] != b'/' && glob_rec(&p[1..], &t[1..]),
        c => !t.is_empty() && t[0] == c && glob_rec(&p[1..], &t[1..]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_segment_wildcard() {
        assert!(glob_match("*.md", "notes.md"));
        assert!(!glob_match("*.md", "notes.txt"));
        // `*` does not cross `/`
        assert!(!glob_match("*.md", "dir/notes.md"));
        assert!(glob_match("dir/*.md", "dir/notes.md"));
        assert!(glob_match("?.txt", "a.txt"));
        assert!(!glob_match("?.txt", "ab.txt"));
    }

    #[test]
    fn glob_double_star_crosses_segments() {
        assert!(glob_match("**/*.md", "a/b/c/notes.md"));
        assert!(glob_match("**/*.md", "notes.md"));
        assert!(glob_match("state/**", "state/save1.bin"));
        assert!(glob_match("state/**", "state/deep/save.bin"));
        assert!(!glob_match("state/**", "other/save.bin"));
    }

    #[test]
    fn manifest_resolves_first_match_then_default() {
        let m = Manifest::parse(
            r#"
            default = "rsync-file"
            [[rule]]
            glob = "**/*.md"
            algo = "text-crdt"
            [[rule]]
            glob = "state/**"
            algo = "wal-db"
            "#,
        )
        .unwrap();
        assert_eq!(m.kind_for("docs/readme.md"), Kind::TextCrdt);
        assert_eq!(m.kind_for("state/save.bin"), Kind::WalDb);
        assert_eq!(m.kind_for("assets/logo.png"), Kind::RsyncFile); // default
    }

    #[test]
    fn rule_level_backing_parses_and_is_optional() {
        let m = Manifest::parse(
            r#"
            default = "rsync-file"
            [[rule]]
            glob = "state/**"
            algo = "wal-db"
            backing = "memory"
            [[rule]]
            glob = "**/*.md"
            algo = "text-crdt"
            backing = "file"
            [[rule]]
            glob = "**/*.txt"
            algo = "text-crdt"
            "#,
        )
        .unwrap();
        assert_eq!(m.backing_for("state/save.db"), Some(BackingChoice::Memory));
        assert_eq!(m.backing_for("docs/readme.md"), Some(BackingChoice::File));
        // Absent key → None (inherit the global --memory mode)…
        assert_eq!(m.backing_for("notes.txt"), None);
        // …and so does an unmatched path.
        assert_eq!(m.backing_for("blob.bin"), None);
    }

    #[test]
    fn has_memory_rule_detects_any_memory_backing() {
        assert!(!Manifest::default().has_memory_rule());
        let m = Manifest::parse("default = \"rsync-file\"\n[[rule]]\nglob = \"**/*.md\"\nalgo = \"text-crdt\"\nbacking = \"file\"\n").unwrap();
        assert!(!m.has_memory_rule());
        let m = Manifest::parse("default = \"rsync-file\"\n[[rule]]\nglob = \"state/**\"\nalgo = \"wal-db\"\nbacking = \"memory\"\n").unwrap();
        assert!(m.has_memory_rule());
    }

    #[test]
    fn has_file_rule_detects_any_file_backing() {
        assert!(!Manifest::default().has_file_rule());
        let m = Manifest::parse("default = \"rsync-file\"\n[[rule]]\nglob = \"state/**\"\nalgo = \"wal-db\"\nbacking = \"memory\"\n").unwrap();
        assert!(!m.has_file_rule());
        let m = Manifest::parse("default = \"rsync-file\"\n[[rule]]\nglob = \"**/*.md\"\nalgo = \"text-crdt\"\nbacking = \"file\"\n").unwrap();
        assert!(m.has_file_rule());
    }

    #[test]
    fn missing_manifest_defaults_to_rsync() {
        let m = Manifest::load_or_default(std::path::Path::new("/no/such/riftpipe.toml")).unwrap();
        assert_eq!(m.kind_for("anything.xyz"), Kind::RsyncFile);
    }

    #[test]
    fn tables_parse_with_defaults() {
        let m = Manifest::parse(
            "[[table]]\nname = \"contacts\"\ndir = \"people\"\nfields = { name = \"string\", age = \"int\", score = \"float\", vip = \"bool\" }\ntext = [\"notes\"]\nindex = [\"vip\"]\n\n[[table]]\nname = \"tickets\"\n",
        )
        .unwrap();
        let c = m.table("contacts").expect("contacts parsed");
        assert_eq!(c.dir(), "people");
        assert_eq!(c.fields.get("age"), Some(&FieldType::Int));
        assert_eq!(c.fields.get("score"), Some(&FieldType::Float));
        assert_eq!(c.fields.get("vip"), Some(&FieldType::Bool));
        assert_eq!(c.fields.get("name"), Some(&FieldType::String));
        assert_eq!(c.text, vec!["notes".to_string()]);
        assert_eq!(c.index, vec!["vip".to_string()]);
        let t = m.table("tickets").expect("minimal table parsed");
        assert_eq!(*t, TableSpec::new("tickets"));
        assert_eq!(t.dir(), "tickets", "dir falls back to the name");
        assert!(m.table("x").is_none());
        assert_eq!(m.kind_for("anything"), Kind::RsyncFile, "tables never touch sync rules");
    }

    #[test]
    fn example_manifest_routes_rows_to_lww_record() {
        let m = Manifest::parse(include_str!("../../riftpipe.toml")).unwrap();
        assert_eq!(m.kind_for("contacts/c1/row.toml"), Kind::LwwRecord);
        assert!(m.tables.is_empty(), "the example's [[table]] is commented out");
    }

    #[test]
    fn malformed_tables_never_break_the_sync_rules() {
        let src = "default = \"rsync-file\"\n[[rule]]\nglob = \"**/row.toml\"\nalgo = \"lww-record\"\n\
                   [[table]]\ndir = \"no-name\"\n\
                   [[table]]\nname = \"bad-type\"\nfields = { a = 5 }\n\
                   [[table]]\nname = \"future\"\nfields = { due = \"date\", n = \"int\" }\n";
        let m = Manifest::parse(src).expect("a bad hint is not a manifest error");
        assert_eq!(m.kind_for("t/r1/row.toml"), Kind::LwwRecord);
        assert_eq!(m.tables.len(), 1, "the malformed entries are dropped");
        let f = m.table("future").expect("an unknown type keeps the table");
        assert_eq!(f.fields.get("due"), Some(&FieldType::Unknown));
        assert_eq!(f.fields.get("n"), Some(&FieldType::Int));

        let m = Manifest::parse("table = 5\n[[rule]]\nglob = \"*.md\"\nalgo = \"text-crdt\"\n").unwrap();
        assert!(m.tables.is_empty());
        assert_eq!(m.kind_for("a.md"), Kind::TextCrdt);
    }
}
