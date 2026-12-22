//! Local share registry (`shares.toml`) and per-share metadata (`<state_dir>/share.toml`).
//!
//! Machine-local only (never synced). Uses atomic temp-file writes (`0o600` on Unix),
//! OS advisory locking (`shares.toml.lock`), and [`crate::security::secrets`] sealing for
//! joiner reconnect tickets.

use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::security::secrets;

/// Filename of the device-local share registry under the config directory.
pub const REGISTRY_FILE: &str = "shares.toml";

/// Filename of the per-share metadata file inside each share's `state_dir`.
pub const SHARE_META_FILE: &str = "share.toml";

const REGISTRY_HEADER: &str =
    "# riftpipe share registry — this device only, never synced. Managed by `riftpipe share`.\n";
const SHARE_META_HEADER: &str =
    "# riftpipe share metadata — this device only, never synced.\n";

fn default_version() -> u32 {
    1
}

/// Path to the local share registry (`<config_dir>/shares.toml`).
///
/// Honors `$RIFTPIPE_CONFIG_DIR`, then `$XDG_CONFIG_HOME/riftpipe`, then `$HOME/.config/riftpipe`.
pub fn registry_path() -> PathBuf {
    secrets::default_config_dir().join(REGISTRY_FILE)
}

/// Path to a share's per-share metadata file (`<state_dir>/share.toml`).
pub fn share_meta_path(state_dir: &Path) -> PathBuf {
    state_dir.join(SHARE_META_FILE)
}

/// Whether this device created the share (`host`) or joined it (`joiner`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShareRole {
    Host,
    Joiner,
}

impl ShareRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Joiner => "joiner",
        }
    }
}

impl fmt::Display for ShareRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether the share syncs a directory or a single regular file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShareTargetKind {
    Dir,
    File,
}

impl ShareTargetKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dir => "dir",
            Self::File => "file",
        }
    }
}

impl fmt::Display for ShareTargetKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Per-share metadata persisted at `<state_dir>/share.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareMetadata {
    #[serde(default = "default_version")]
    pub version: u32,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub role: ShareRole,
    pub target_path: PathBuf,
    pub target_kind: ShareTargetKind,
    pub mode: String,
    pub board_id: String,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_ticket: Option<String>,
    #[serde(default)]
    pub service_installed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline_pickup_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_revoke_secret: Option<String>,
}

impl ShareMetadata {
    /// Load `<state_dir>/share.toml`. Returns `Ok(None)` when absent.
    pub fn load(state_dir: &Path) -> io::Result<Option<Self>> {
        let path = share_meta_path(state_dir);
        match std::fs::read_to_string(&path) {
            Ok(text) => parse_toml(&path, &text).map(Some),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Atomically write `<state_dir>/share.toml` with `0o600` permissions on Unix.
    pub fn save(&self, state_dir: &Path) -> io::Result<()> {
        let path = share_meta_path(state_dir);
        let body = toml::to_string(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        atomic_write_private(&path, &format!("{SHARE_META_HEADER}{body}"))
    }

    /// Seal `plain_ticket` with the device master key (`rpsealed1:…`) and store it in `sealed_ticket`.
    pub fn set_ticket(&mut self, plain_ticket: &str) -> io::Result<()> {
        self.sealed_ticket = Some(secrets::seal(plain_ticket.as_bytes())?);
        Ok(())
    }

    /// Unseal `sealed_ticket` if present.
    pub fn unseal_ticket(&self) -> io::Result<Option<String>> {
        let Some(ref sealed) = self.sealed_ticket else {
            return Ok(None);
        };
        let bytes = secrets::unseal(sealed)?;
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("sealed ticket is not valid UTF-8: {e}")))
    }
}

/// Summary entry stored under `[[shares]]` in `<config_dir>/shares.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareRegistryEntry {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub role: ShareRole,
    pub target_path: PathBuf,
    pub target_kind: ShareTargetKind,
    pub state_dir: PathBuf,
    pub mode: String,
    pub board_id: String,
    pub created_at_ms: u64,
}

impl ShareRegistryEntry {
    /// Build a registry entry from per-share [`ShareMetadata`] and its `state_dir`.
    pub fn from_metadata(meta: &ShareMetadata, state_dir: &Path) -> Self {
        Self {
            id: meta.id.clone(),
            name: meta.name.clone(),
            role: meta.role,
            target_path: meta.target_path.clone(),
            target_kind: meta.target_kind,
            state_dir: state_dir.to_path_buf(),
            mode: meta.mode.clone(),
            board_id: meta.board_id.clone(),
            created_at_ms: meta.created_at_ms,
        }
    }

    fn display_label(&self) -> String {
        match &self.name {
            Some(n) if !n.is_empty() => format!("{} ({n})", self.id),
            _ => self.id.clone(),
        }
    }
}

/// Device-local registry of known shares (`shares.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareRegistry {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub shares: Vec<ShareRegistryEntry>,
}

impl Default for ShareRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ShareRegistry {
    pub fn new() -> Self {
        Self {
            version: 1,
            shares: Vec::new(),
        }
    }

    /// Load `shares.toml`; returns an empty registry when the file does not exist.
    pub fn load(path: &Path) -> io::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => parse_toml(path, &text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::new()),
            Err(e) => Err(e),
        }
    }

    /// Atomically write `shares.toml` with `0o600` permissions on Unix.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let body = toml::to_string(self)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        atomic_write_private(path, &format!("{REGISTRY_HEADER}{body}"))
    }

    /// Insert or update an entry matching by `id` or `state_dir`.
    pub fn upsert(&mut self, entry: ShareRegistryEntry) {
        if let Some(existing) = self
            .shares
            .iter_mut()
            .find(|e| e.id == entry.id || e.state_dir == entry.state_dir)
        {
            *existing = entry;
        } else {
            self.shares.push(entry);
        }
    }

    /// Remove and return the entry with matching `id`, if present.
    pub fn remove(&mut self, id: &str) -> Option<ShareRegistryEntry> {
        let idx = self.shares.iter().position(|e| e.id == id)?;
        Some(self.shares.remove(idx))
    }
}

/// OS advisory lock (`flock`) on `<registry_path>.lock`.
///
/// The kernel releases the lock automatically when the process exits; the lock file
/// itself is never deleted so concurrent waiters always lock the same inode.
pub struct ShareRegistryLock {
    _file: std::fs::File,
}

impl ShareRegistryLock {
    /// Acquire the exclusive advisory lock for `registry_path`, retrying briefly if busy.
    pub fn acquire(registry_path: &Path) -> io::Result<Self> {
        ensure_private_parent(registry_path)?;
        let mut lock_os = registry_path.as_os_str().to_os_string();
        lock_os.push(".lock");
        let lock_path = PathBuf::from(lock_os);
        let file = crate::sync::control::hold_lock_retrying(&lock_path)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("timed out waiting for share registry lock {}", lock_path.display()),
            )
        })?;
        Ok(Self { _file: file })
    }
}

/// Persist `<state_dir>/share.toml` and upsert the share into `<config_dir>/shares.toml`
/// under [`ShareRegistryLock`].
pub fn register_share(meta: &ShareMetadata, state_dir: &Path) -> io::Result<()> {
    register_share_at(&registry_path(), meta, state_dir)
}

/// Same as [`register_share`], targeting an explicit `reg_path`.
pub fn register_share_at(
    reg_path: &Path,
    meta: &ShareMetadata,
    state_dir: &Path,
) -> io::Result<()> {
    meta.save(state_dir)?;
    let _lock = ShareRegistryLock::acquire(reg_path)?;
    let mut reg = ShareRegistry::load(reg_path)?;
    reg.upsert(ShareRegistryEntry::from_metadata(meta, state_dir));
    reg.save(reg_path)
}

/// Errors returned by [`resolve_share`].
#[derive(Debug)]
pub enum ResolveError {
    NotFound(String),
    Ambiguous { query: String, matches: Vec<String> },
    NoShares,
    Io(io::Error),
}

impl From<io::Error> for ResolveError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(q) => write!(f, "no share matching '{q}'"),
            Self::Ambiguous { query, matches } => {
                if query.is_empty() {
                    write!(
                        f,
                        "multiple shares exist ({}); specify a share id, name, or --state-dir",
                        matches.join(", ")
                    )
                } else {
                    write!(
                        f,
                        "ambiguous share '{query}'; matches: {}",
                        matches.join(", ")
                    )
                }
            }
            Self::NoShares => write!(f, "no shares registered on this device"),
            Self::Io(e) => write!(f, "share registry I/O error: {e}"),
        }
    }
}

impl std::error::Error for ResolveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

/// Deterministically resolve a share from optional `id_or_name`, `state_dir`, and `cwd`.
///
/// Resolution order:
/// 1. Explicit `state_dir`: loads `<state_dir>/share.toml`, else searches `shares.toml` by `state_dir`.
/// 2. Explicit `id_or_name`: exact match on `id` or `name`, else unique case-insensitive prefix
///    match on `id` or `name`, else exact canonical path match on `target_path`.
/// 3. Implicit (`id_or_name == None`): unique share whose `target_path` contains or equals `cwd`,
///    else the sole registered share when `shares.len() == 1`.
pub fn resolve_share(
    id_or_name: Option<&str>,
    state_dir: Option<&Path>,
    cwd: Option<&Path>,
) -> Result<(ShareRegistryEntry, Option<ShareMetadata>), ResolveError> {
    resolve_share_at(&registry_path(), id_or_name, state_dir, cwd)
}

/// Same as [`resolve_share`], reading from an explicit `reg_path`.
pub fn resolve_share_at(
    reg_path: &Path,
    id_or_name: Option<&str>,
    state_dir: Option<&Path>,
    cwd: Option<&Path>,
) -> Result<(ShareRegistryEntry, Option<ShareMetadata>), ResolveError> {
    if let Some(sd) = state_dir {
        if let Some(meta) = ShareMetadata::load(sd)? {
            let entry = ShareRegistryEntry::from_metadata(&meta, sd);
            return Ok((entry, Some(meta)));
        }
        let reg = ShareRegistry::load(reg_path)?;
        let sd_canon = canonical_or_owned(sd);
        if let Some(entry) = reg
            .shares
            .into_iter()
            .find(|e| e.state_dir == sd || canonical_or_owned(&e.state_dir) == sd_canon)
        {
            let meta = ShareMetadata::load(&entry.state_dir)?;
            return Ok((entry, meta));
        }
        return Err(ResolveError::NotFound(sd.display().to_string()));
    }

    let reg = ShareRegistry::load(reg_path)?;

    if let Some(q) = id_or_name {
        // 1. Exact match on id or name.
        let exact: Vec<&ShareRegistryEntry> = reg
            .shares
            .iter()
            .filter(|e| e.id == q || e.name.as_deref() == Some(q))
            .collect();
        if exact.len() == 1 {
            let entry = exact[0].clone();
            let meta = ShareMetadata::load(&entry.state_dir)?;
            return Ok((entry, meta));
        }
        if exact.len() > 1 {
            // If an exact `id` uniquely matches among name collisions, prefer the exact id.
            let exact_id: Vec<&ShareRegistryEntry> =
                exact.iter().copied().filter(|e| e.id == q).collect();
            if exact_id.len() == 1 {
                let entry = exact_id[0].clone();
                let meta = ShareMetadata::load(&entry.state_dir)?;
                return Ok((entry, meta));
            }
            return Err(ResolveError::Ambiguous {
                query: q.to_string(),
                matches: exact.iter().map(|e| e.display_label()).collect(),
            });
        }

        // 2. Unique case-insensitive prefix match on id or name.
        let q_lower = q.to_ascii_lowercase();
        let prefix: Vec<&ShareRegistryEntry> = reg
            .shares
            .iter()
            .filter(|e| {
                e.id.to_ascii_lowercase().starts_with(&q_lower)
                    || e.name
                        .as_deref()
                        .is_some_and(|n| n.to_ascii_lowercase().starts_with(&q_lower))
            })
            .collect();
        if prefix.len() == 1 {
            let entry = prefix[0].clone();
            let meta = ShareMetadata::load(&entry.state_dir)?;
            return Ok((entry, meta));
        }
        if prefix.len() > 1 {
            return Err(ResolveError::Ambiguous {
                query: q.to_string(),
                matches: prefix.iter().map(|e| e.display_label()).collect(),
            });
        }

        // 3. Exact canonical path match on target_path.
        let q_path = Path::new(q);
        let q_canon = canonical_or_owned(q_path);
        let by_path: Vec<&ShareRegistryEntry> = reg
            .shares
            .iter()
            .filter(|e| e.target_path == q_path || canonical_or_owned(&e.target_path) == q_canon)
            .collect();
        if by_path.len() == 1 {
            let entry = by_path[0].clone();
            let meta = ShareMetadata::load(&entry.state_dir)?;
            return Ok((entry, meta));
        }
        if by_path.len() > 1 {
            return Err(ResolveError::Ambiguous {
                query: q.to_string(),
                matches: by_path.iter().map(|e| e.display_label()).collect(),
            });
        }

        return Err(ResolveError::NotFound(q.to_string()));
    }

    if reg.shares.is_empty() {
        return Err(ResolveError::NoShares);
    }

    // No explicit query: check if CWD matches or lies inside a single share's target_path.
    if let Some(c) = cwd {
        let c_canon = canonical_or_owned(c);
        let cwd_matches: Vec<&ShareRegistryEntry> = reg
            .shares
            .iter()
            .filter(|e| {
                let t_canon = canonical_or_owned(&e.target_path);
                c == e.target_path
                    || c.starts_with(&e.target_path)
                    || c_canon == t_canon
                    || c_canon.starts_with(&t_canon)
            })
            .collect();
        if cwd_matches.len() == 1 {
            let entry = cwd_matches[0].clone();
            let meta = ShareMetadata::load(&entry.state_dir)?;
            return Ok((entry, meta));
        }
    }

    if reg.shares.len() == 1 {
        let entry = reg.shares[0].clone();
        let meta = ShareMetadata::load(&entry.state_dir)?;
        return Ok((entry, meta));
    }

    Err(ResolveError::Ambiguous {
        query: String::new(),
        matches: reg.shares.iter().map(ShareRegistryEntry::display_label).collect(),
    })
}

fn canonical_or_owned(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn parse_toml<T: serde::de::DeserializeOwned>(path: &Path, text: &str) -> io::Result<T> {
    toml::from_str(text).map_err(|e| {
        let msg = match e.span() {
            Some(span) => {
                let offset = span.start.min(text.len());
                let line = text[..offset].bytes().filter(|&b| b == b'\n').count() + 1;
                format!("invalid {} at line {line}", path.display())
            }
            None => format!("invalid {}", path.display()),
        };
        io::Error::new(io::ErrorKind::InvalidData, msg)
    })
}

fn ensure_private_parent(path: &Path) -> io::Result<()> {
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
    Ok(())
}

fn atomic_write_private(path: &Path, text: &str) -> io::Result<()> {
    ensure_private_parent(path)?;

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
    let write_res = (|| -> io::Result<()> {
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

#[cfg(test)]
mod tests {
    use super::*;

    struct TestEnv {
        _guard: std::sync::MutexGuard<'static, ()>,
        prev: Vec<(&'static str, Option<std::ffi::OsString>)>,
        root: PathBuf,
    }

    impl TestEnv {
        fn new(label: &str) -> Self {
            let guard = crate::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let root = std::env::temp_dir().join(format!(
                "riftpipe-share-reg-{label}-{}-{}",
                std::process::id(),
                rand::random::<u64>()
            ));
            std::fs::create_dir_all(&root).unwrap();
            let prev = ["RIFTPIPE_CONFIG_DIR", "RIFTPIPE_KEYSTORE"]
                .into_iter()
                .map(|k| (k, std::env::var_os(k)))
                .collect();
            std::env::set_var("RIFTPIPE_CONFIG_DIR", root.join("config"));
            std::env::set_var("RIFTPIPE_KEYSTORE", "file");
            secrets::reset_cache();
            Self {
                _guard: guard,
                prev,
                root,
            }
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            for (k, v) in &self.prev {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
            secrets::reset_cache();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn sample_meta(id: &str, name: Option<&str>, target: PathBuf, role: ShareRole) -> ShareMetadata {
        ShareMetadata {
            version: 1,
            id: id.to_string(),
            name: name.map(str::to_string),
            role,
            target_path: target,
            target_kind: ShareTargetKind::Dir,
            mode: "rw".to_string(),
            board_id: "ab".repeat(32),
            created_at_ms: 1_700_000_000_000,
            sealed_ticket: None,
            service_installed: false,
            service_label: None,
            server_url: None,
            offline_pickup_id: None,
            sealed_revoke_secret: None,
        }
    }

    #[test]
    fn metadata_save_load_and_sealed_ticket_roundtrip() {
        let env = TestEnv::new("meta-ticket");
        let state_dir = env.root.join("state1");
        let target = env.root.join("docs");
        std::fs::create_dir_all(&target).unwrap();

        assert_eq!(ShareMetadata::load(&state_dir).unwrap(), None);

        let mut meta = sample_meta("abc12345", Some("docs"), target, ShareRole::Joiner);
        let plain_ticket = "riftpipe://board/secret-ticket-payload-12345";
        meta.set_ticket(plain_ticket).expect("seal ticket");
        assert!(
            meta.sealed_ticket
                .as_deref()
                .is_some_and(|s| s.starts_with(secrets::SEALED_PREFIX)),
            "ticket must be sealed with rpsealed1:"
        );
        assert!(
            !meta.sealed_ticket.as_deref().unwrap().contains(plain_ticket),
            "plaintext ticket must not appear in sealed string"
        );

        meta.save(&state_dir).expect("save share.toml");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(share_meta_path(&state_dir))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        let loaded = ShareMetadata::load(&state_dir)
            .expect("load share.toml")
            .expect("metadata present");
        assert_eq!(loaded, meta);
        assert_eq!(
            loaded.unseal_ticket().expect("unseal ticket").as_deref(),
            Some(plain_ticket)
        );
    }

    #[test]
    fn registry_upsert_remove_and_atomic_save() {
        let env = TestEnv::new("reg-crud");
        let reg_path = registry_path();

        let empty = ShareRegistry::load(&reg_path).unwrap();
        assert_eq!(empty.version, 1);
        assert!(empty.shares.is_empty());

        let mut reg = empty;
        let state1 = env.root.join("s1");
        let meta1 = sample_meta("id111111", Some("alpha"), env.root.join("a"), ShareRole::Host);
        reg.upsert(ShareRegistryEntry::from_metadata(&meta1, &state1));
        assert_eq!(reg.shares.len(), 1);

        // Upsert with same id updates in place.
        let mut meta1_updated = meta1.clone();
        meta1_updated.name = Some("alpha-renamed".to_string());
        reg.upsert(ShareRegistryEntry::from_metadata(&meta1_updated, &state1));
        assert_eq!(reg.shares.len(), 1);
        assert_eq!(reg.shares[0].name.as_deref(), Some("alpha-renamed"));

        // Upsert with second entry appends.
        let state2 = env.root.join("s2");
        let meta2 = sample_meta("id222222", Some("beta"), env.root.join("b"), ShareRole::Joiner);
        reg.upsert(ShareRegistryEntry::from_metadata(&meta2, &state2));
        assert_eq!(reg.shares.len(), 2);

        reg.save(&reg_path).unwrap();
        let reloaded = ShareRegistry::load(&reg_path).unwrap();
        assert_eq!(reloaded, reg);

        let removed = reg.remove("id111111").expect("removed");
        assert_eq!(removed.id, "id111111");
        assert_eq!(reg.shares.len(), 1);
        assert!(reg.remove("nonexistent").is_none());
    }

    #[test]
    fn resolve_share_covers_all_lookup_branches() {
        let env = TestEnv::new("resolve");

        // Empty registry -> NoShares.
        assert!(matches!(
            resolve_share(None, None, None),
            Err(ResolveError::NoShares)
        ));

        // Register a single share -> single-share default works.
        let dir_a = env.root.join("proj-alpha");
        let subdir_a = dir_a.join("nested");
        std::fs::create_dir_all(&subdir_a).unwrap();
        let state_a = env.root.join("state-a");
        let meta_a = sample_meta("aa112233", Some("notes"), dir_a.clone(), ShareRole::Host);
        register_share(&meta_a, &state_a).unwrap();

        let (entry, meta) = resolve_share(None, None, None).expect("single share default");
        assert_eq!(entry.id, "aa112233");
        assert_eq!(meta.as_ref().map(|m| m.id.as_str()), Some("aa112233"));

        // Register a second share with overlapping prefix "aa" and name prefix "not".
        let dir_b = env.root.join("proj-beta");
        std::fs::create_dir_all(&dir_b).unwrap();
        let state_b = env.root.join("state-b");
        let meta_b = sample_meta("aa998877", Some("notebooks"), dir_b.clone(), ShareRole::Joiner);
        register_share(&meta_b, &state_b).unwrap();

        // Exact id match.
        let (e, _) = resolve_share(Some("aa998877"), None, None).unwrap();
        assert_eq!(e.id, "aa998877");

        // Exact name match.
        let (e, _) = resolve_share(Some("notes"), None, None).unwrap();
        assert_eq!(e.id, "aa112233");

        // Unique case-insensitive prefix match.
        let (e, _) = resolve_share(Some("AA99"), None, None).unwrap();
        assert_eq!(e.id, "aa998877");
        let (e, _) = resolve_share(Some("NOTEBOOK"), None, None).unwrap();
        assert_eq!(e.id, "aa998877");

        // Ambiguous prefix match.
        match resolve_share(Some("aa"), None, None) {
            Err(ResolveError::Ambiguous { query, matches }) => {
                assert_eq!(query, "aa");
                assert_eq!(matches.len(), 2);
            }
            other => panic!("expected Ambiguous, got {other:?}"),
        }

        // Exact canonical path match.
        let (e, _) = resolve_share(Some(dir_b.to_str().unwrap()), None, None).unwrap();
        assert_eq!(e.id, "aa998877");

        // CWD match (inside target_path).
        let (e, _) = resolve_share(None, None, Some(&subdir_a)).unwrap();
        assert_eq!(e.id, "aa112233");

        // No query and unrelated CWD with 2 shares -> Ambiguous.
        assert!(matches!(
            resolve_share(None, None, Some(&env.root)),
            Err(ResolveError::Ambiguous { .. })
        ));

        // Explicit --state-dir works even for an unregistered state dir containing share.toml.
        let orphan_state = env.root.join("orphan-state");
        let orphan_meta = sample_meta("ff00ff00", None, env.root.join("orphan"), ShareRole::Host);
        orphan_meta.save(&orphan_state).unwrap();
        let (e, m) = resolve_share(None, Some(&orphan_state), None).unwrap();
        assert_eq!(e.id, "ff00ff00");
        assert_eq!(m.unwrap().id, "ff00ff00");

        // Missing --state-dir -> NotFound.
        assert!(matches!(
            resolve_share(None, Some(&env.root.join("missing")), None),
            Err(ResolveError::NotFound(_))
        ));

        // Unknown query -> NotFound.
        assert!(matches!(
            resolve_share(Some("does-not-exist"), None, None),
            Err(ResolveError::NotFound(_))
        ));
    }
}
