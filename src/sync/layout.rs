//! Separates synced content (`ContentTarget`) from riftpipe's machine-local state (`state_dir`).
//!
//! Legacy in-tree sessions keep `state_dir == content_root` with `ContentTarget::Dir`.
//! External-state sessions (including single-file `ContentTarget::File` shares) keep all
//! `.riftpipe-*` files, `.device`, `.riftpipe-sync/`, and `invites/` inside `state_dir`
//! so `content_root` stays completely free of dotfiles.

use std::io;
use std::path::{Path, PathBuf};

use riftpipe_core::security::invite::INVITES_DIR;

use crate::net::{anyerr, Result};
use crate::sync::tree::{prepare_dir, SYNC_DIR};

/// What local filesystem content a share syncs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContentTarget {
    /// Sync all non-hidden files under this directory.
    Dir(PathBuf),
    /// Sync only this single regular file (wire path = its basename).
    File(PathBuf),
}

impl ContentTarget {
    /// Directory containing the synced content (the directory itself for `Dir`,
    /// or the file's parent directory for `File`).
    pub fn content_root(&self) -> &Path {
        match self {
            ContentTarget::Dir(d) => d.as_path(),
            ContentTarget::File(f) => f
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new(".")),
        }
    }

    /// For `ContentTarget::File`, the basename used as the sole relative wire path.
    pub fn single_file_name(&self) -> Option<&str> {
        match self {
            ContentTarget::Dir(_) => None,
            ContentTarget::File(f) => f.file_name().and_then(|n| n.to_str()),
        }
    }

    /// Whether relative wire path `rel` is permitted by this target.
    pub fn allows_rel(&self, rel: &str) -> bool {
        if crate::sync::tree::atomic::is_riftpipe_temp_path(Path::new(rel)) {
            return false;
        }
        match self {
            ContentTarget::Dir(_) => true,
            ContentTarget::File(_) => self.single_file_name() == Some(rel),
        }
    }

    /// Validate the target path, create/canonicalize its content root directory,
    /// and return the canonicalized target.
    pub fn validate_and_prepare(&self) -> Result<ContentTarget> {
        match self {
            ContentTarget::Dir(d) => Ok(ContentTarget::Dir(prepare_dir(d)?)),
            ContentTarget::File(f) => {
                let name = f
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| anyerr(io::Error::new(io::ErrorKind::InvalidInput, "file target must have a valid UTF-8 filename")))?;
                if name.is_empty()
                    || name == "."
                    || name == ".."
                    || name.starts_with('.')
                    || name.contains('/')
                    || name.contains('\\')
                {
                    return Err(anyerr(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("invalid single-file target name: {name:?}"),
                    )));
                }
                if f.is_dir() {
                    return Err(anyerr(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("file target is a directory: {}", f.display()),
                    )));
                }
                let canon_parent = prepare_dir(self.content_root())?;
                Ok(ContentTarget::File(canon_parent.join(name)))
            }
        }
    }
}

/// Separates synced content (`target`) from riftpipe's machine-local state (`state_dir`).
/// Legacy in-tree layout has `state_dir == content_root` with `ContentTarget::Dir`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StateLayout {
    target: ContentTarget,
    state_dir: PathBuf,
}

impl StateLayout {
    /// Legacy in-tree layout: `state_dir == dir` and `target == ContentTarget::Dir(dir)`.
    pub fn in_tree(dir: impl Into<PathBuf>) -> Self {
        let d = dir.into();
        Self { target: ContentTarget::Dir(d.clone()), state_dir: d }
    }

    /// External-state layout: synced content at `target`, machine-local state at `state_dir`.
    pub fn external(target: ContentTarget, state_dir: impl Into<PathBuf>) -> Self {
        Self { target, state_dir: state_dir.into() }
    }

    /// Default XDG-compliant state directory for `share_id`:
    /// `<base>/riftpipe/shares/<share_id>`.
    ///
    /// Rejects path-traversal or malformed `share_id` values with `InvalidInput`.
    pub fn default_state_dir(share_id: &str) -> io::Result<PathBuf> {
        if !is_valid_share_id(share_id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid share_id: {share_id:?}"),
            ));
        }
        if let Some(cfg) = std::env::var_os("RIFTPIPE_CONFIG_DIR") {
            if !cfg.is_empty() {
                return Ok(PathBuf::from(cfg).join("shares").join(share_id));
            }
        }
        let base = default_data_home()?;
        Ok(base.join("riftpipe").join("shares").join(share_id))
    }

    /// Deterministic 16-hex-char BLAKE3 prefix derived from the target's canonical path.
    pub fn derive_share_id(target: &ContentTarget) -> String {
        let canon = match target {
            ContentTarget::Dir(d) => std::fs::canonicalize(d).unwrap_or_else(|_| d.clone()),
            ContentTarget::File(f) => {
                let parent = target.content_root();
                let canon_parent = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
                match f.file_name() {
                    Some(name) => canon_parent.join(name),
                    None => f.clone(),
                }
            }
        };
        let hash = blake3::hash(canon.to_string_lossy().as_bytes());
        hash.as_bytes()[..8].iter().map(|b| format!("{b:02x}")).collect()
    }

    pub fn target(&self) -> &ContentTarget {
        &self.target
    }

    pub fn content_root(&self) -> &Path {
        self.target.content_root()
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn is_external(&self) -> bool {
        self.state_dir != self.content_root()
    }

    pub fn sync_dir(&self) -> PathBuf {
        self.state_dir.join(SYNC_DIR)
    }

    pub fn invites_dir(&self) -> PathBuf {
        self.state_dir.join(INVITES_DIR)
    }

    /// Ensure `state_dir` exists on disk, setting `0o700` on Unix when newly created.
    pub fn ensure_state_dir(&self) -> io::Result<()> {
        let existed = self.state_dir.exists();
        std::fs::create_dir_all(&self.state_dir)?;
        #[cfg(unix)]
        if !existed {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&self.state_dir, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }
}

fn is_valid_share_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s != "."
        && s != ".."
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

fn default_data_home() -> io::Result<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
        if !xdg.is_empty() {
            let p = PathBuf::from(&xdg);
            if p.is_absolute() {
                return Ok(p);
            }
        }
    }
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            if !local.is_empty() {
                return Ok(PathBuf::from(local));
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return Ok(PathBuf::from(home).join(".local").join("share"));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "cannot determine default data directory (neither XDG_DATA_HOME nor HOME is set)",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use riftpipe_core::security::identity::{BoardBinding, DeviceKey};

    fn tmp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("riftpipe-layout-{tag}-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn default_state_dir_respects_xdg_and_rejects_traversal() {
        let _guard = crate::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old_cfg = std::env::var_os("RIFTPIPE_CONFIG_DIR");
        let old_xdg = std::env::var_os("XDG_DATA_HOME");
        let old_home = std::env::var_os("HOME");
        std::env::remove_var("RIFTPIPE_CONFIG_DIR");

        // RIFTPIPE_CONFIG_DIR takes precedence over XDG_DATA_HOME and HOME.
        let cfg_root = tmp_dir("cfg-override");
        let xdg_root = tmp_dir("xdg-abs");
        std::env::set_var("RIFTPIPE_CONFIG_DIR", &cfg_root);
        std::env::set_var("XDG_DATA_HOME", &xdg_root);
        let cfg_dir = StateLayout::default_state_dir("share_cfg").expect("valid share_id");
        assert_eq!(cfg_dir, cfg_root.join("shares").join("share_cfg"));

        // Empty RIFTPIPE_CONFIG_DIR falls back to XDG_DATA_HOME.
        std::env::set_var("RIFTPIPE_CONFIG_DIR", "");
        let dir = StateLayout::default_state_dir("share_1.test-ok").expect("valid share_id");
        assert_eq!(dir, xdg_root.join("riftpipe").join("shares").join("share_1.test-ok"));

        // Relative XDG_DATA_HOME is ignored per XDG spec -> falls back to $HOME/.local/share.
        let home_root = tmp_dir("home-fallback");
        std::env::set_var("XDG_DATA_HOME", "relative/path");
        std::env::set_var("HOME", &home_root);
        let fallback = StateLayout::default_state_dir("share2").expect("fallback");
        assert_eq!(fallback, home_root.join(".local/share/riftpipe/shares/share2"));

        // Traversal / malformed share_id values are rejected.
        for bad in ["", ".", "..", "../foo", "a/b", "a\\b", "has space", &"x".repeat(129)] {
            let err = StateLayout::default_state_dir(bad).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "expected InvalidInput for {bad:?}");
        }

        // Restore env.
        match old_cfg {
            Some(v) => std::env::set_var("RIFTPIPE_CONFIG_DIR", v),
            None => std::env::remove_var("RIFTPIPE_CONFIG_DIR"),
        }
        match old_xdg {
            Some(v) => std::env::set_var("XDG_DATA_HOME", v),
            None => std::env::remove_var("XDG_DATA_HOME"),
        }
        match old_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        std::fs::remove_dir_all(&cfg_root).ok();
        std::fs::remove_dir_all(&xdg_root).ok();
        std::fs::remove_dir_all(&home_root).ok();
    }

    #[test]
    fn external_state_dir_keeps_content_dir_clean() {
        let content_dir = tmp_dir("content");
        let state_dir = tmp_dir("state");
        std::fs::write(content_dir.join("notes.md"), "hello\n").unwrap();

        let layout = StateLayout::external(ContentTarget::Dir(content_dir.clone()), state_dir.clone());
        assert!(layout.is_external());
        layout.ensure_state_dir().unwrap();

        let mut peer = crate::sync::tree::TreePeer::new();
        peer.set_layout(layout.clone());
        let key = DeviceKey::from_seed(&[42; 32]);
        let board = [0xab; 32];
        peer.set_identity(key, true);
        peer.set_board(BoardBinding::legacy(board));
        assert_eq!(peer.content_target(), Some(layout.target()));
        peer.lock_mesh_tree(&content_dir).unwrap();
        peer.recover_auth(&content_dir).unwrap();
        let _ = peer.claim_self(&content_dir);
        let _ = peer.startup();
        peer.seed(&content_dir);
        peer.save_auth(&content_dir);

        let mut sync = crate::sync::status::SyncTracker::start(
            layout.state_dir(),
            peer.mesh_status_lock().unwrap(),
            1_700_000_000,
            0,
            peer.write_block(),
        );
        sync.save();
        let _ctl = crate::sync::control::Control::open(layout.state_dir());

        // Content directory must contain ONLY `notes.md` — zero dotfiles!
        let content_entries: Vec<String> = std::fs::read_dir(&content_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(content_entries, vec!["notes.md".to_string()]);

        // State directory holds auth.state and sync status files.
        assert!(crate::security::auth_store::auth_path(&state_dir, &board).exists());
        assert!(state_dir.join(SYNC_DIR).is_dir());

        drop(sync);
        drop(peer);
        std::fs::remove_dir_all(&content_dir).ok();
        std::fs::remove_dir_all(&state_dir).ok();
    }
}
