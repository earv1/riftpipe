//! This device's board list: which boards it keeps in sync and where. Local, never synced.
//! `<config>/boards.toml`, mode 0600.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Host,
    Join,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardEntry {
    pub slug: String,
    pub dir: PathBuf, // absolute
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<String>, // host: "restricted" | "viewer" | "editor"
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub restricted: bool, // join: sign writes, ask to join
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_name: Option<String>, // join + restricted: name on the join request
    /// join: the mesh ticket (hex), a secret. Stored sealed (`rpsealed1:…`, `secrets::seal`);
    /// read with `secrets::unseal`, which also passes a plaintext ticket from before sealing.
    /// `add`'s SameLink check compares the stored text; `boards join` compares unsealed links.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>, // last synced name seen (display cache only)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardList {
    pub version: u32, // 1
    #[serde(default, rename = "board")]
    pub boards: Vec<BoardEntry>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AddError {
    InvalidSlug(String),
    Taken(String),
    DirInUse { slug: String },
    SameLink { slug: String },
}

impl std::fmt::Display for AddError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AddError::InvalidSlug(s) => write!(
                f,
                "“{s}” can't name a board folder — use a-z, 0-9 and inner dashes, at most {MAX_SLUG}"
            ),
            AddError::Taken(s) => {
                write!(f, "a board “{s}” is already on this device — pass --as <label>")
            }
            AddError::DirInUse { slug } => {
                write!(f, "that folder already belongs to board “{slug}”")
            }
            AddError::SameLink { slug } => {
                write!(f, "this board is already on this device as “{slug}”")
            }
        }
    }
}

impl std::error::Error for AddError {}

pub const LIST_FILE: &str = "boards.toml";
pub const MAX_SLUG: usize = 40;

const LIST_HEADER: &str =
    "# riftpipe board list — this device only, never synced. Managed by `riftpipe boards`.\n";

fn env_non_empty(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn home_dir() -> PathBuf {
    env_non_empty("HOME").unwrap_or_else(|| PathBuf::from("."))
}

/// $RIFTPIPE_CONFIG_DIR, else $XDG_CONFIG_HOME/riftpipe, else $HOME/.config/riftpipe.
pub fn config_dir() -> PathBuf {
    if let Some(dir) = env_non_empty("RIFTPIPE_CONFIG_DIR") {
        return dir;
    }
    if let Some(xdg) = env_non_empty("XDG_CONFIG_HOME") {
        return xdg.join("riftpipe");
    }
    home_dir().join(".config").join("riftpipe")
}

/// $RIFTPIPE_BOARDS_DIR, else $HOME/boards.
pub fn boards_root() -> PathBuf {
    if let Some(dir) = env_non_empty("RIFTPIPE_BOARDS_DIR") {
        return dir;
    }
    home_dir().join("boards")
}

pub fn list_path() -> PathBuf {
    config_dir().join(LIST_FILE)
}

/// ^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?$ and at most MAX_SLUG chars (the web app's rule).
pub fn is_valid_slug(s: &str) -> bool {
    if s.is_empty() || s.len() > MAX_SLUG {
        return false;
    }
    let bytes = s.as_bytes();
    let is_alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if !is_alnum(bytes[0]) || !is_alnum(bytes[bytes.len() - 1]) {
        return false;
    }
    bytes.iter().all(|&b| is_alnum(b) || b == b'-')
}

/// ASCII-lowercase; every run of non-[a-z0-9] chars → one '-'; trim '-'; cut to MAX_SLUG; trim '-'.
pub fn slugify(name: &str) -> String {
    let mut out = String::with_capacity(name.len().min(MAX_SLUG));
    let mut prev_dash = true; // suppresses leading dashes
    for b in name.to_ascii_lowercase().bytes() {
        if b.is_ascii_lowercase() || b.is_ascii_digit() {
            out.push(b as char);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    let cut = &trimmed[..trimmed.len().min(MAX_SLUG)];
    cut.trim_matches('-').to_string()
}

/// The default slug for a link that carries none: `board-<first 8 hex chars of topic>`.
pub fn fallback_slug(topic: &[u8; 32]) -> String {
    format!(
        "board-{:02x}{:02x}{:02x}{:02x}",
        topic[0], topic[1], topic[2], topic[3]
    )
}

/// A `<dir|slug>` argument: an existing directory as given; else the dir of the list entry `slug`;
/// else the argument unchanged.
pub fn resolve_dir(arg: &str) -> PathBuf {
    let p = Path::new(arg);
    if p.is_dir() {
        return p.to_path_buf();
    }
    if let Ok(list) = BoardList::load(&list_path()) {
        if let Some(entry) = list.get(arg) {
            return entry.dir.clone();
        }
    }
    p.to_path_buf()
}

impl Default for BoardList {
    fn default() -> Self {
        Self::new()
    }
}

impl BoardList {
    pub fn new() -> Self {
        Self {
            version: 1,
            boards: Vec::new(),
        }
    }

    /// Absent file → empty list. Unparseable → io::ErrorKind::InvalidData naming file and line only.
    pub fn load(path: &Path) -> std::io::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|e| {
                let msg = match e.span() {
                    Some(span) => {
                        let offset = span.start.min(text.len());
                        let line = text[..offset].bytes().filter(|&b| b == b'\n').count() + 1;
                        format!("invalid {} at line {line}", path.display())
                    }
                    None => format!("invalid {}", path.display()),
                };
                std::io::Error::new(std::io::ErrorKind::InvalidData, msg)
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::new()),
            Err(e) => Err(e),
        }
    }

    /// Create the parent dir (0700), write a unique temp file with mode 0600, sync, rename over `path`.
    /// The text is "# riftpipe board list — this device only, never synced. Managed by `riftpipe boards`.\n" +
    /// toml::to_string(self).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(parent)?;
        }

        let body = toml::to_string(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let text = format!("{LIST_HEADER}{body}");

        let mut tmp_os = path.as_os_str().to_os_string();
        tmp_os.push(format!(".{}.{}.tmp", std::process::id(), rand::random::<u64>()));
        let tmp_path = PathBuf::from(tmp_os);

        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        let write_res = (|| -> std::io::Result<()> {
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);
        if let Err(e) = write_res {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
        if let Err(e) = std::fs::rename(&tmp_path, path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
        Ok(())
    }

    pub fn get(&self, slug: &str) -> Option<&BoardEntry> {
        self.boards.iter().find(|b| b.slug == slug)
    }

    /// Checks in this order: InvalidSlug, Taken (same slug), DirInUse (same dir), SameLink (same Some(link)).
    pub fn add(&mut self, e: BoardEntry) -> Result<(), AddError> {
        if !is_valid_slug(&e.slug) {
            return Err(AddError::InvalidSlug(e.slug));
        }
        if self.boards.iter().any(|b| b.slug == e.slug) {
            return Err(AddError::Taken(e.slug));
        }
        if let Some(existing) = self.boards.iter().find(|b| b.dir == e.dir) {
            return Err(AddError::DirInUse {
                slug: existing.slug.clone(),
            });
        }
        if let Some(ref link) = e.link {
            if let Some(existing) = self
                .boards
                .iter()
                .find(|b| b.link.as_deref() == Some(link.as_str()))
            {
                return Err(AddError::SameLink {
                    slug: existing.slug.clone(),
                });
            }
        }
        self.boards.push(e);
        Ok(())
    }

    pub fn remove(&mut self, slug: &str) -> Option<BoardEntry> {
        let idx = self.boards.iter().position(|b| b.slug == slug)?;
        Some(self.boards.remove(idx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TEST_ENV_LOCK as ENV_LOCK;

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "riftpipe-boards-list-test-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn host_entry(slug: &str, dir: &str) -> BoardEntry {
        BoardEntry {
            slug: slug.to_string(),
            dir: PathBuf::from(dir),
            role: Role::Host,
            access: None,
            restricted: false,
            request_name: None,
            link: None,
            name: None,
        }
    }

    fn join_entry(slug: &str, dir: &str, link: &str) -> BoardEntry {
        BoardEntry {
            slug: slug.to_string(),
            dir: PathBuf::from(dir),
            role: Role::Join,
            access: None,
            restricted: true,
            request_name: Some("alice".to_string()),
            link: Some(link.to_string()),
            name: Some("Alpha".to_string()),
        }
    }

    #[test]
    fn save_load_round_trip_and_optional_omission() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("nested").join(LIST_FILE);

        let mut list = BoardList::new();
        list.add(host_entry("alpha", "/tmp/alpha")).unwrap();
        list.add(join_entry("beta", "/tmp/beta", "deadbeef")).unwrap();
        list.save(&path).unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(LIST_HEADER));
        // Optional/default fields omitted on host entry, present on join entry:
        let first_block = text.split("[[board]]").nth(1).unwrap();
        assert!(!first_block.contains("access"));
        assert!(!first_block.contains("restricted"));
        assert!(!first_block.contains("request_name"));
        assert!(!first_block.contains("link"));
        assert!(!first_block.contains("name"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = BoardList::load(&path).unwrap();
        assert_eq!(loaded, list);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_missing_is_empty_and_invalid_is_invalid_data() {
        let dir = temp_dir("load");
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("missing.toml");
        assert_eq!(BoardList::load(&missing).unwrap(), BoardList::new());

        let bad = dir.join("bad.toml");
        std::fs::write(&bad, "version = 1\n[[board]]\nlink = \"secret-link-value\"\nslug = 3\n").unwrap();
        let err = BoardList::load(&bad).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        let msg = err.to_string();
        assert!(msg.contains("bad.toml"), "error should name file: {msg}");
        assert!(msg.contains("line 4"), "error should name line: {msg}");
        assert!(!msg.contains("secret-link-value"), "error leaked secret: {msg}");
        assert!(!msg.contains("link="), "error leaked snippet: {msg}");
        assert!(!msg.contains("link ="), "error leaked snippet: {msg}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_cleans_temp_file_on_error_and_ignores_fixed_tmp_symlink() {
        let dir = temp_dir("save-atomic");
        std::fs::create_dir_all(&dir).unwrap();

        // A pre-existing <path>.tmp symlink must not be touched or followed.
        let target = dir.join("boards.toml");
        let fixed_tmp = dir.join("boards.toml.tmp");
        let victim = dir.join("victim");
        std::fs::write(&victim, "untouched").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&victim, &fixed_tmp).unwrap();

        let mut list = BoardList::new();
        list.add(host_entry("alpha", "/tmp/alpha")).unwrap();
        list.save(&target).unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "untouched");

        // If rename fails (target is a directory), the temp file is removed.
        let bad_target = dir.join("dir_target");
        std::fs::create_dir_all(&bad_target).unwrap();
        assert!(list.save(&bad_target).is_err());
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp") && e.file_name() != "boards.toml.tmp")
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_errors_and_remove() {
        let mut list = BoardList::new();
        assert_eq!(
            list.add(host_entry("-bad", "/tmp/a")),
            Err(AddError::InvalidSlug("-bad".to_string()))
        );

        list.add(join_entry("alpha", "/tmp/a", "link1")).unwrap();
        assert_eq!(
            list.add(host_entry("alpha", "/tmp/b")),
            Err(AddError::Taken("alpha".to_string()))
        );
        assert_eq!(
            list.add(host_entry("beta", "/tmp/a")),
            Err(AddError::DirInUse {
                slug: "alpha".to_string()
            })
        );
        assert_eq!(
            list.add(join_entry("beta", "/tmp/b", "link1")),
            Err(AddError::SameLink {
                slug: "alpha".to_string()
            })
        );

        assert!(list.get("alpha").is_some());
        assert_eq!(list.remove("alpha").unwrap().slug, "alpha");
        assert!(list.get("alpha").is_none());
    }

    #[test]
    fn slug_helpers() {
        assert_eq!(slugify("Client X!"), "client-x");
        assert_eq!(slugify("---"), "");
        assert_eq!(slugify(&format!("{}--b", "a".repeat(39))), "a".repeat(39));

        assert!(is_valid_slug("a"));
        assert!(is_valid_slug("client-x"));
        assert!(is_valid_slug(&"a".repeat(40)));
        assert!(!is_valid_slug(""));
        assert!(!is_valid_slug("-a"));
        assert!(!is_valid_slug("a-"));
        assert!(!is_valid_slug("A"));
        assert!(!is_valid_slug("a_b"));
        assert!(!is_valid_slug(&"a".repeat(41)));

        assert_eq!(fallback_slug(&[0xab; 32]), "board-abababab");
    }

    #[test]
    fn resolve_dir_uses_existing_dir_or_list_entry() {
        let _guard = ENV_LOCK.lock().unwrap();
        let cfg = temp_dir("resolve-cfg");
        let existing = temp_dir("resolve-existing");
        std::fs::create_dir_all(&existing).unwrap();

        let mut list = BoardList::new();
        list.add(host_entry("alpha", "/x/alpha")).unwrap();
        list.save(&cfg.join(LIST_FILE)).unwrap();

        let prev = std::env::var_os("RIFTPIPE_CONFIG_DIR");
        std::env::set_var("RIFTPIPE_CONFIG_DIR", &cfg);

        assert_eq!(resolve_dir("alpha"), PathBuf::from("/x/alpha"));
        assert_eq!(resolve_dir(existing.to_str().unwrap()), existing);
        assert_eq!(resolve_dir("unknown-slug"), PathBuf::from("unknown-slug"));

        match prev {
            Some(v) => std::env::set_var("RIFTPIPE_CONFIG_DIR", v),
            None => std::env::remove_var("RIFTPIPE_CONFIG_DIR"),
        }
        let _ = std::fs::remove_dir_all(&cfg);
        let _ = std::fs::remove_dir_all(&existing);
    }
}
