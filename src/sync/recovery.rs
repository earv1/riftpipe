//! Checked native storage for write-ahead recovery.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;

use riftpipe_core::recovery::{Lookup, RecoveryState};

pub(super) const RECOVERY_FILE: &str = "recovery.bin";
const LOCK_FILE: &str = "late.lock";

pub(super) fn storage_error(error: impl Into<String>) -> io::Error {
    io::Error::other(error.into())
}

pub(super) fn parent(path: &Path) -> io::Result<&Path> {
    path.parent().filter(|p| !p.as_os_str().is_empty()).ok_or_else(|| storage_error("missing parent directory"))
}

#[cfg(unix)]
pub(super) fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

#[cfg(not(unix))]
pub(super) fn sync_dir(_path: &Path) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "native recovery requires directory sync and identity"))
}

fn ensure_dir(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => Ok(()),
        Ok(_) => Err(storage_error(format!("{} is not a directory", path.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let parent = parent(path)?;
            ensure_dir(parent)?;
            fs::create_dir(path)?;
            sync_dir(parent)
        }
        Err(e) => Err(e),
    }
}

pub(super) fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = parent(path)?;
    ensure_dir(dir)?;
    // Reconfirm the directory entry even when a previous creation was ambiguous.
    if let Ok(ancestor) = parent(dir) {
        sync_dir(ancestor)?;
    }
    let tmp = crate::secrets::unique_tmp_path(path);
    crate::secrets::create_owner_only(&tmp, bytes)?;
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    sync_dir(dir)
}

pub(super) fn lock(records: &Path) -> io::Result<File> {
    ensure_dir(records)?;
    let path = records.join(LOCK_FILE);
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(&path)?;
    file.try_lock().map_err(|e| match e {
        fs::TryLockError::WouldBlock => storage_error(format!("another process holds {}", path.display())),
        fs::TryLockError::Error(e) => e,
    })?;
    sync_dir(records)?;
    Ok(file)
}

fn read_checked<T>(path: &Path, read: impl FnOnce(&Path) -> io::Result<T>) -> Lookup<T> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => match read(path) {
            Ok(value) => Lookup::Found(value),
            Err(e) => Lookup::Unreadable(format!("{}: {e}", path.display())),
        },
        Ok(_) => Lookup::Unreadable(format!("{} is not a regular file", path.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Lookup::Missing,
        Err(e) => Lookup::Unreadable(format!("{}: {e}", path.display())),
    }
}

pub(super) fn load(records: &Path, topic: [u8; 32], device: [u8; 32]) -> io::Result<RecoveryState> {
    match read_checked(&records.join(RECOVERY_FILE), |path| {
        RecoveryState::decode(&fs::read(path)?, &topic, &device).map_err(storage_error)
    }) {
        Lookup::Found(state) => Ok(state),
        Lookup::Missing => Ok(RecoveryState::new(topic, device)),
        Lookup::Unreadable(error) => Err(storage_error(error)),
    }
}

pub(super) fn save(records: &Path, state: &RecoveryState) -> io::Result<()> {
    write_private(&records.join(RECOVERY_FILE), &state.encode())
}

#[cfg(all(unix, test))]
pub(super) use projection::Stage;

#[cfg(all(unix, test))]
mod projection {
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::path::PathBuf;

    use riftpipe_core::recovery::{NativeParent, ProjectionId, ProjectionWitness};

    use super::*;

    pub(in crate::sync) struct Stage {
        full: PathBuf,
        tmp: PathBuf,
        parent: NativeParent,
        delete: bool,
        absent: bool,
    }

    impl Stage {
        pub(crate) fn prepare(full: &Path, id: ProjectionId, before: Option<&str>, after: Option<&str>) -> io::Result<Self> {
            ensure_dir(parent(full)?)?;
            let stage = Self::open(full, id, identity(parent(full)?)?, before, after)?;
            if let Some(text) = after {
                match read_checked(&stage.tmp, |p| fs::read_to_string(p)) {
                    Lookup::Found(saved) if saved == text => File::open(&stage.tmp)?.sync_all()?,
                    Lookup::Missing => {
                        let mode = match fs::symlink_metadata(full) {
                            Ok(m) if m.is_file() => Some(m.permissions()),
                            Ok(_) => return Err(storage_error("projection destination is not a regular file")),
                            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                            Err(e) => return Err(e),
                        };
                        let mut f = OpenOptions::new().write(true).create_new(true).mode(0o666).open(&stage.tmp)?;
                        let result = (|| {
                            if let Some(mode) = mode {
                                f.set_permissions(mode)?;
                            }
                            f.write_all(text.as_bytes())?;
                            f.sync_all()
                        })();
                        if result.is_err() {
                            let _ = fs::remove_file(&stage.tmp);
                        }
                        result?;
                    }
                    Lookup::Found(_) => return Err(storage_error("projection stage contains different bytes")),
                    Lookup::Unreadable(e) => return Err(storage_error(e)),
                }
            } else if stage.exists()? {
                return Err(storage_error("projection delete stage already exists"));
            }
            stage.checked_dir()?;
            Ok(stage)
        }

        pub(crate) fn open(full: &Path, id: ProjectionId, parent: NativeParent, before: Option<&str>, after: Option<&str>) -> io::Result<Self> {
            let id: String = id.iter().map(|b| format!("{b:02x}")).collect();
            let tmp = full.with_file_name(format!(".riftpipe-projection-{id}.tmp"));
            let stage = Self { full: full.into(), tmp, parent, delete: after.is_none(), absent: before.is_none() };
            stage.checked_dir()?;
            Ok(stage)
        }

        pub(crate) fn parent_identity(&self) -> NativeParent {
            self.parent
        }

        fn exists(&self) -> io::Result<bool> {
            match fs::symlink_metadata(&self.tmp) {
                Ok(m) if m.is_file() => Ok(true),
                Ok(_) => Err(storage_error("projection stage is not a regular file")),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
                Err(e) => Err(e),
            }
        }

        fn checked_dir(&self) -> io::Result<()> {
            let path = parent(&self.full)?;
            if !fs::symlink_metadata(path)?.is_dir() {
                return Err(storage_error("projection parent is not a directory"));
            }
            let dir = File::open(path)?;
            if file_identity(&dir)? != self.parent {
                return Err(storage_error("projection parent was replaced; restore the original directory to recover"));
            }
            dir.sync_all()
        }

        pub(crate) fn witness(&self) -> io::Result<ProjectionWitness> {
            let exists = self.exists()?;
            self.checked_dir()?;
            let installed = if self.delete { self.absent || exists } else { !exists };
            Ok(if installed { ProjectionWitness::Installed } else { ProjectionWitness::NotInstalled })
        }

        pub(crate) fn project(&self) -> io::Result<()> {
            self.checked_dir()?;
            if self.delete {
                fs::rename(&self.full, &self.tmp)?;
            } else {
                fs::rename(&self.tmp, &self.full)?;
            }
            self.checked_dir()
        }

        pub(crate) fn cleanup(&self) -> io::Result<()> {
            self.checked_dir()?;
            if self.exists()? {
                fs::remove_file(&self.tmp)?;
                self.checked_dir()?;
            }
            Ok(())
        }
    }

    fn file_identity(dir: &File) -> io::Result<NativeParent> {
        let m = dir.metadata()?;
        if !m.is_dir() {
            return Err(storage_error("projection parent is not a directory"));
        }
        Ok(NativeParent { dev: m.dev(), ino: m.ino() })
    }

    fn identity(path: &Path) -> io::Result<NativeParent> {
        file_identity(&File::open(path)?)
    }
}

#[cfg(all(unix, test))]
mod tests {
    use super::*;
    use riftpipe_core::recovery::ProjectionWitness::{Installed, NotInstalled};

    #[test]
    fn recovery_native_stage_witness() {
        let root = std::env::temp_dir().join(format!("riftpipe-stage-{:032x}", rand::random::<u128>()));
        let dir = root.join("cards");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("card.md");
        assert_eq!(read_checked(&path, |p| fs::read_to_string(p)), Lookup::Missing);
        fs::create_dir(&path).unwrap();
        assert!(matches!(read_checked(&path, |p| fs::read_to_string(p)), Lookup::Unreadable(_)));
        fs::remove_dir(&path).unwrap();

        fs::write(&path, "same bytes").unwrap();
        let stage = Stage::prepare(&path, [1; 16], Some("same bytes"), Some("same bytes")).unwrap();
        let reopened = Stage::open(&path, [1; 16], stage.parent_identity(), Some("same bytes"), Some("same bytes")).unwrap();
        assert_eq!(reopened.witness().unwrap(), NotInstalled, "matching bytes are not a rename");
        reopened.project().unwrap();
        assert_eq!(stage.witness().unwrap(), Installed, "rename consumes the stage");
        assert_eq!(fs::read_to_string(&path).unwrap(), "same bytes");

        let delete = Stage::prepare(&path, [2; 16], Some("same bytes"), None).unwrap();
        assert_eq!(delete.witness().unwrap(), NotInstalled);
        delete.project().unwrap();
        assert_eq!(delete.witness().unwrap(), Installed, "delete creates its witness");
        delete.cleanup().unwrap();
        let absent = Stage::prepare(&path, [3; 16], None, None).unwrap();
        assert_eq!(absent.witness().unwrap(), Installed, "already absent is a no-op");

        fs::rename(&dir, root.join("old-cards")).unwrap();
        assert!(reopened.witness().is_err(), "missing parent is not evidence");
        fs::create_dir(&dir).unwrap();
        assert!(reopened.witness().is_err(), "replacement parent is not evidence");
        fs::remove_dir_all(root).unwrap();
    }
}
