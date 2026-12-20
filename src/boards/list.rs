//! This device's board list: which boards it keeps in sync and where. Local, never synced.
//! `<config>/boards.toml`, mode 0600.

use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};
use crate::security::secrets::{seal, unseal, SEALED_PREFIX};

pub use riftpipe_core::sync::board_meta::{fallback_slug, is_valid_slug, slugify, MAX_SLUG};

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
    /// Opt-in per-board telemetry (`docs/telemetry.md` §2.3). Off by default.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub telemetry: bool,
    /// Local telemetry WAL retention cap in bytes (default: `DEFAULT_LOCAL_WAL_CAP_BYTES` = 1 GiB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub telemetry_cap_bytes: Option<u64>,
}

impl BoardEntry {
    /// Effective local telemetry WAL retention cap in bytes.
    pub fn effective_telemetry_cap_bytes(&self) -> u64 {
        self.telemetry_cap_bytes
            .unwrap_or(riftpipe_core::file_types::wal::segments::DEFAULT_LOCAL_WAL_CAP_BYTES)
    }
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
    crate::security::secrets::default_config_dir()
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

    pub fn get_mut(&mut self, slug: &str) -> Option<&mut BoardEntry> {
        self.boards.iter_mut().find(|b| b.slug == slug)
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

/// An OS advisory lock (`flock`) on `boards.toml.lock`. The kernel drops it when the holder
/// dies, so a lock file left behind by a crashed process never blocks anyone. The file itself
/// is never deleted (deleting it would let two holders lock different inodes).
pub struct BoardListLock {
    _file: std::fs::File,
}

impl BoardListLock {
    pub fn acquire(list_path: &Path) -> std::io::Result<Self> {
        Self::acquire_with_timeout(list_path, std::time::Duration::from_secs(5))
    }

    pub fn acquire_with_timeout(
        list_path: &Path,
        timeout: std::time::Duration,
    ) -> std::io::Result<Self> {
        if let Some(parent) = list_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
            }
        }
        let mut os = list_path.as_os_str().to_os_string();
        os.push(".lock");
        let lock_path = PathBuf::from(os);
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(&lock_path)?;
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { _file: file }),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= deadline {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            format!("timed out waiting for lock {}", lock_path.display()),
                        ));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(std::fs::TryLockError::Error(e)) => return Err(e),
            }
        }
    }
}

/// Seal every plaintext `link` (a join from before sealing) in the list at `path`, under the
/// list lock. The sealed list goes to `<path>.sealed-tmp` first; it is reloaded, each link
/// unsealed and compared, and only then renamed over the plaintext. Returns the list as it now
/// is on disk.
pub fn seal_list_links(path: &Path) -> std::io::Result<BoardList> {
    let _lock = BoardListLock::acquire(path)?;
    let list = BoardList::load(path)?;
    let is_plain = |link: &Option<String>| link.as_deref().is_some_and(|l| !l.starts_with(SEALED_PREFIX));
    if !list.boards.iter().any(|b| is_plain(&b.link)) {
        return Ok(list);
    }
    let mut sealed = list.clone();
    for entry in &mut sealed.boards {
        if let Some(link) = entry.link.as_mut().filter(|l| !l.starts_with(SEALED_PREFIX)) {
            *link = seal(link.as_bytes())?;
        }
    }
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".sealed-tmp");
    let tmp = PathBuf::from(tmp);
    let _ = std::fs::remove_file(&tmp);
    let verified = sealed.save(&tmp).and_then(|()| {
        let back = BoardList::load(&tmp)?;
        let same = back == sealed
            && back.boards.len() == list.boards.len()
            && back.boards.iter().zip(&list.boards).all(|(b, orig)| match (&b.link, &orig.link) {
                (Some(s), Some(o)) if is_plain(&orig.link) => {
                    s.starts_with(SEALED_PREFIX) && unseal(s).is_ok_and(|plain| plain == o.as_bytes())
                }
                (s, o) => s == o,
            });
        if same {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "{}: the sealed copy didn't read back to the original — left the links in plaintext",
                path.display()
            )))
        }
    });
    if let Err(e) = verified.and_then(|()| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(sealed)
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
            telemetry: false,
            telemetry_cap_bytes: None,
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
            telemetry: false,
            telemetry_cap_bytes: None,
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

    #[test]
    fn board_list_lock_blocks_and_releases() {
        let dir = temp_dir("lock-test");
        let lp = dir.join("boards.toml");

        let guard = BoardListLock::acquire(&lp).unwrap();
        assert!(dir.join("boards.toml.lock").exists());

        // Second acquire times out while held
        let err = BoardListLock::acquire_with_timeout(
            &lp,
            std::time::Duration::from_millis(60),
        )
        .err()
        .expect("should time out while lock held");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);

        drop(guard);
        assert!(dir.join("boards.toml.lock").exists(), "the lock file is never deleted");

        // Re-acquire succeeds after drop
        let _guard2 = BoardListLock::acquire(&lp).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stale_lock_file_from_a_crashed_holder_does_not_block() {
        let dir = temp_dir("lock-stale");
        std::fs::create_dir_all(&dir).unwrap();
        let lp = dir.join("boards.toml");
        // What a SIGKILLed holder leaves: the file exists, nobody holds the lock.
        std::fs::write(dir.join("boards.toml.lock"), "12345\n").unwrap();
        let _guard =
            BoardListLock::acquire_with_timeout(&lp, std::time::Duration::from_millis(200))
                .expect("a leftover lock file must not block");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
