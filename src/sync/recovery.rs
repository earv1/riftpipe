//! Checked native storage for write-ahead recovery.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use riftpipe_core::recovery::{
    next_text_effect, stage_text, valid_text_path, Lookup, NativeParent, ProjectionId, ProjectionPhase,
    ProjectionWitness, ReadyAck, ReadyFence, RecoveryState, TextEffect, TextIntent, VisibleAck,
};
use riftpipe_core::sync::DurablePath;

pub(super) const RECOVERY_FILE: &str = "recovery.bin";
const LOCK_FILE: &str = "late.lock";
const CUT_RECONCILIATION_FILE: &str = "cut-reconciliation.bin";
const CUT_RECONCILIATION_V1: &str = "riftpipe-native-cut-reconciliation-v1";
const CUT_RECONCILIATION_MAGIC: &str = "riftpipe-native-cut-reconciliation-v2";
const CUT_RECONCILIATION_STAMPED: &str = "riftpipe-native-cut-reconciliation-v3";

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
        Ok(m) if m.is_dir() => {
            // An earlier attempt may have created this directory but failed to sync its entry.
            if let Ok(parent) = parent(path) {
                sync_dir(parent)?;
            }
            Ok(())
        }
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
        Lookup::Found(state) => {
            // A prior replace may have returned an ambiguous directory-sync error.
            // Confirm the observed phase before acting on it, especially before Project.
            sync_dir(records)?;
            Ok(state)
        }
        Lookup::Missing => Ok(RecoveryState::new(topic, device)),
        Lookup::Unreadable(error) => Err(storage_error(error)),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
struct FileIdentity {
    dev: u64,
    ino: u64,
}

impl FileIdentity {
    #[cfg(unix)]
    fn of(meta: &fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        meta.is_file().then(|| Self {
            dev: meta.dev(), ino: meta.ino(),
        })
    }

    #[cfg(not(unix))]
    fn of(_: &fs::Metadata) -> Option<Self> { None }

    fn at(path: &Path) -> Option<Self> {
        Self::of(&fs::metadata(path).ok()?)
    }
}

#[cfg(unix)]
fn has_hard_links(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.is_file() && meta.nlink() > 1
}

#[cfg(not(unix))]
fn has_hard_links(_: &fs::Metadata) -> bool { false }

#[derive(Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct CheckoutHold {
    pending: bool,
    projections: BTreeSet<FileIdentity>,
}

/// Adapter-only hold under the same journal lock as the core envelope. Resolved paths
/// may still hold displaced projection inodes, without reserving the reconciled path.
#[derive(Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct CheckoutHolds(BTreeMap<String, CheckoutHold>);

impl CheckoutHolds {
    pub(super) fn pending_paths(&self) -> impl Iterator<Item = &String> {
        self.0.iter().filter_map(|(path, hold)| hold.pending.then_some(path))
    }

    pub(super) fn has_resolved(&self) -> bool {
        self.0.values().any(|hold| !hold.pending)
    }

    fn has_projections(&self) -> bool {
        self.0.values().any(|hold| !hold.projections.is_empty())
    }

    fn contains_inode(&self, inode: FileIdentity) -> bool {
        self.0.values().any(|hold| hold.projections.contains(&inode))
    }

    fn blocks_file(&self, meta: &fs::Metadata) -> bool {
        has_hard_links(meta) || FileIdentity::of(meta).is_some_and(|id| self.contains_inode(id))
    }

    fn aliases_projection(&self, path: &str, meta: &fs::Metadata) -> bool {
        FileIdentity::of(meta).is_some_and(|id| self.0.iter().any(|(name, hold)| {
            (name != path || !hold.pending) && hold.projections.contains(&id)
        }))
    }
}

fn decode_checkout_holds(bytes: &[u8]) -> io::Result<CheckoutHolds> {
    if let Ok((CUT_RECONCILIATION_MAGIC, holds)) = postcard::from_bytes::<(&str, CheckoutHolds)>(bytes) {
        if holds.0.iter().all(|(path, hold)| valid_text_path(path) && (hold.pending || !hold.projections.is_empty()))
            && postcard::to_allocvec(&(CUT_RECONCILIATION_MAGIC, &holds)).expect("encode checkout holds") == bytes
        {
            return Ok(holds);
        }
    }
    #[derive(PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
    struct StampedIdentity {
        dev: u64,
        ino: u64,
        stamp: Option<(u64, i64, i64)>,
    }
    #[derive(serde::Serialize, serde::Deserialize)]
    struct StampedHold {
        pending: bool,
        projections: BTreeSet<StampedIdentity>,
    }
    if let Ok((CUT_RECONCILIATION_STAMPED, holds)) = postcard::from_bytes::<(&str, BTreeMap<String, StampedHold>)>(bytes) {
        if holds.iter().all(|(path, hold)| valid_text_path(path) && (hold.pending || !hold.projections.is_empty()))
            && postcard::to_allocvec(&(CUT_RECONCILIATION_STAMPED, &holds)).expect("encode stamped inode holds") == bytes
        {
            return Ok(CheckoutHolds(holds.into_iter().map(|(path, hold)| (path, CheckoutHold {
                pending: hold.pending,
                projections: hold.projections.into_iter().map(|id| FileIdentity { dev: id.dev, ino: id.ino }).collect(),
            })).collect()));
        }
    }
    if let Ok((CUT_RECONCILIATION_V1, paths)) = postcard::from_bytes::<(&str, BTreeSet<String>)>(bytes) {
        if paths.iter().all(|path| valid_text_path(path))
            && postcard::to_allocvec(&(CUT_RECONCILIATION_V1, &paths)).expect("encode legacy checkout holds") == bytes
        {
            return Ok(CheckoutHolds(paths.into_iter().map(|path| (path, CheckoutHold {
                pending: true, ..CheckoutHold::default()
            })).collect()));
        }
    }
    Err(storage_error("invalid checkout holds"))
}

pub(super) fn load_checkout_holds(records: &Path) -> io::Result<CheckoutHolds> {
    match read_checked(&records.join(CUT_RECONCILIATION_FILE), |path| {
        let holds = decode_checkout_holds(&fs::read(path)?)?;
        sync_dir(records)?;
        Ok(holds)
    }) {
        Lookup::Found(holds) => Ok(holds),
        Lookup::Missing => Ok(CheckoutHolds::default()),
        Lookup::Unreadable(error) => Err(storage_error(error)),
    }
}

/// Check only displaced projection identities, without keeping an inode index of the tree.
/// Do not recurse through directory symlinks; ordinary file symlinks still resolve.
fn find_visible_projections(dir: &Path, missing: &mut BTreeSet<FileIdentity>) -> io::Result<()> {
    if missing.is_empty() { return Ok(()); }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with('.') { continue; }
        let kind = match entry.file_type() {
            Ok(kind) => kind,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if kind.is_dir() {
            find_visible_projections(&entry.path(), missing)?;
        } else if kind.is_file() || kind.is_symlink() {
            match fs::metadata(entry.path()) {
                Ok(meta) => {
                    if let Some(inode) = FileIdentity::of(&meta) { missing.remove(&inode); }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        if missing.is_empty() { break; }
    }
    Ok(())
}

fn other_namespace_work(checkout: &Path, records: &Path, topic: &[u8; 32]) -> io::Result<(BTreeSet<String>, bool)> {
    if !fs::symlink_metadata(records)?.is_dir() {
        return Err(storage_error(format!("{} is not a real recovery directory", records.display())));
    }
    let (journal_paths, revoke) = match read_checked(&records.join(RECOVERY_FILE), |path| {
        let pending = RecoveryState::pending_for_topic(&fs::read(path)?, topic).map_err(storage_error)?;
        sync_dir(records)?;
        Ok(pending)
    }) {
        Lookup::Found(pending) => pending,
        Lookup::Missing => (Vec::new(), false),
        Lookup::Unreadable(error) => return Err(storage_error(error)),
    };
    let holds = load_checkout_holds(records)?;
    let mut paths: BTreeSet<String> = holds.pending_paths().cloned().chain(journal_paths).collect();
    let mut missing = holds.0.values().filter(|hold| !hold.pending)
        .flat_map(|hold| hold.projections.iter().copied()).collect();
    find_visible_projections(checkout, &mut missing)?;
    paths.extend(holds.0.into_iter().filter_map(|(path, hold)| {
        hold.projections.iter().any(|id| !missing.contains(id)).then_some(path)
    }));
    Ok((paths, revoke))
}

/// Check the other scoped journals under the checkout writer lock, before opening the tree.
/// No current namespace means a fresh host, which would replace its original resumption key.
pub(super) fn check_other_namespaces(root: &Path, current: Option<&Path>) -> io::Result<()> {
    match fs::symlink_metadata(root) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(storage_error(format!("{} is not a real recovery directory", root.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    let mut namespaces = vec![(root.to_path_buf(), [0; 32], "link sync".to_owned())];
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some((label, topic)) = name.to_str().and_then(|n| super::mesh::parse_hex32(n).map(|t| (n, t))) {
            namespaces.push((entry.path(), topic, format!("mesh board {label}")));
        }
    }
    namespaces.sort_by(|(_, _, a), (_, _, b)| a.cmp(b));
    let mut pending = Vec::new();
    let mut unreadable = Vec::new();
    for (records, topic, label) in namespaces {
        if current == Some(records.as_path()) {
            continue;
        }
        match other_namespace_work(parent(root).unwrap_or(Path::new(".")), &records, &topic) {
            Ok((paths, revoke)) if !paths.is_empty() || revoke => {
                let mut work = Vec::new();
                if !paths.is_empty() {
                    work.push(format!("pending paths: {}", paths.into_iter().collect::<Vec<_>>().join(", ")));
                }
                if revoke { work.push("prepared revoke".into()); }
                pending.push(format!("{label} ({})", work.join("; ")));
            }
            Ok(_) => {}
            Err(e) => unreadable.push(format!("{label}: {e}")),
        }
    }
    let mut reasons = Vec::new();
    if !unreadable.is_empty() {
        reasons.push(format!(
            "unreadable recovery journal: {}. Repair access or restore from a verified backup.",
            unreadable.join("; "),
        ));
    }
    if !pending.is_empty() {
        reasons.push(format!(
            "pending recovery: {}. To resolve, resume the original link or mesh board in this checkout \
             (using its original device, if any) and let recovery finish, then retry.",
            pending.join("; "),
        ));
    }
    if reasons.is_empty() { return Ok(()); }
    Err(storage_error(format!(
        "cannot switch sync namespace for {}: {} To switch now, use a clean checkout.",
        root.display(), reasons.join(" "),
    )))
}

pub(super) fn save(records: &Path, state: &RecoveryState) -> io::Result<()> {
    write_private(&records.join(RECOVERY_FILE), &state.encode())
}

/// Check directories separately: a symlink or wrong type is not a missing checkout.
pub(super) fn tree_path(root: &Path, rel: &str) -> io::Result<PathBuf> {
    if !valid_text_path(rel) {
        return Err(storage_error("invalid text recovery path"));
    }
    let mut full = root.to_path_buf();
    let mut names = rel.split('/').peekable();
    while let Some(name) = names.next() {
        full.push(name);
        if names.peek().is_some() {
            match fs::symlink_metadata(&full) {
                Ok(m) if m.is_dir() => {}
                Ok(_) => return Err(storage_error(format!("{} is not a directory", full.display()))),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(full)
}

pub(super) fn resembles_text_path(path: &str) -> bool {
    path.as_bytes().last_chunk::<3>().is_some_and(|ext| ext.eq_ignore_ascii_case(b".md"))
}

fn same_folded_path(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() { a.eq_ignore_ascii_case(b) } else { a.to_lowercase() == b.to_lowercase() }
}

fn safe_alias_path(candidate: &str) -> bool {
    Path::new(candidate).components().all(|component| {
        matches!(component, std::path::Component::Normal(name) if !name.to_string_lossy().starts_with('.'))
    })
}

fn traverses_symlink(root: &Path, candidate: &str) -> bool {
    let mut path = root.to_path_buf();
    Path::new(candidate).components().any(|component| {
        path.push(component.as_os_str());
        fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_symlink())
    })
}

/// Sync supports symlinks; compare the resolved file, regardless of the alias's extension.
/// If a dangling link cannot be resolved, don't read through it or write through it while held.
pub(super) fn checkout_alias(root: &Path, candidate: &str, held: &str) -> bool {
    if candidate == held || !safe_alias_path(candidate) { return false; }
    if same_folded_path(candidate, held) { return true; }
    match fs::metadata(root.join(candidate)) {
        Ok(meta) => same_checkout_file(&meta, &root.join(held)),
        Err(_) => traverses_symlink(root, candidate),
    }
}

#[cfg(unix)]
fn same_checkout_file(file: &fs::Metadata, held: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    file.is_file() && fs::metadata(held).is_ok_and(|meta| {
        meta.is_file() && file.dev() == meta.dev() && file.ino() == meta.ino()
    })
}

#[cfg(not(unix))]
fn same_checkout_file(_: &fs::Metadata, _: &Path) -> bool { false }

pub(super) fn read_text(path: &Path) -> Lookup<String> {
    read_checked(path, |p| fs::read_to_string(p))
}

pub(super) fn file_missing(path: &Path) -> bool {
    fs::symlink_metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

pub(super) fn read_record(path: &Path, rel: &str) -> Lookup<DurablePath> {
    read_checked(path, |p| {
        let record: DurablePath = postcard::from_bytes(&fs::read(p)?).map_err(|e| storage_error(e.to_string()))?;
        if record.path != rel {
            return Err(storage_error("canonical record names another path"));
        }
        Ok(record)
    })
}

fn projection_path(full: &Path, id: ProjectionId) -> PathBuf {
    let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
    full.with_file_name(format!(".riftpipe-projection-{hex}.tmp"))
}

fn remove_orphan_stage(full: &Path, id: ProjectionId) -> io::Result<()> {
    let tmp = projection_path(full, id);
    match fs::symlink_metadata(&tmp) {
        Ok(m) if m.is_file() => {
            fs::remove_file(tmp)?;
            sync_dir(parent(full)?)
        }
        Ok(_) => Err(storage_error("orphan projection stage is not a regular file")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[derive(Default)]
pub(super) struct TextRecovery {
    pub(super) checkout_root: Option<PathBuf>,
    pub(super) unknown: bool,
    pub(super) rescan_records: bool,
    pub(super) reserved: HashSet<String>,
    pub(super) checkout_holds: CheckoutHolds,
    pub(super) drafts: HashMap<String, TextIntent>,
    pub(super) blocked: HashSet<String>,
    pub(super) deferred: HashSet<String>,
    pub(super) follow_up: HashSet<String>,
    pub(super) confirmed_missing: HashSet<String>,
    /// Confirmed removals not yet drafted, even if the checkout has since reappeared.
    pub(super) confirmed_deletes: HashSet<String>,
    pub(super) releases: u64,
    #[cfg(test)]
    pub(super) faults: HashSet<(String, Barrier)>,
    #[cfg(test)]
    pub(super) save_after_projection_hold: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Barrier {
    WriteIntent,
    Planned,
    Staged,
    WriteRecord,
    Record,
    Ready,
    Project,
    Projected,
    Visible,
    Finish,
    Finished,
}

pub(super) struct CommittedText {
    pub(super) record: DurablePath,
    pub(super) projection: Option<InstalledText>,
}

pub(super) struct InstalledText {
    pub(super) text: Option<String>,
    pub(super) observe_again: bool,
}

impl TextRecovery {
    pub(super) fn blocks(&self, path: &str) -> bool {
        let root = self.checkout_root.as_deref().filter(|_| safe_alias_path(path));
        if self.unknown && (resembles_text_path(path) || root.is_some_and(|r| traverses_symlink(r, path))) {
            return true;
        }
        self.held_paths().any(|held| {
            same_folded_path(path, held) || root.is_some_and(|root| checkout_alias(root, path, held))
        }) || (self.checkout_holds.has_projections() && root.and_then(|root| fs::metadata(root.join(path)).ok())
            .is_some_and(|meta| self.checkout_holds.blocks_file(&meta)))
    }

    pub(super) fn read_unheld_file(&self, root: &Path, full: &Path) -> io::Result<Vec<u8>> {
        use std::io::Read;
        let mut held = self.held_paths().peekable();
        let has_projections = self.checkout_holds.has_projections();
        if held.peek().is_none() && !has_projections { return fs::read(full); }
        let mut file = File::open(full)?;
        let meta = file.metadata()?;
        if (has_projections && self.checkout_holds.blocks_file(&meta))
            || held.any(|name| same_checkout_file(&meta, &root.join(name)))
        {
            return Err(storage_error("file aliases a checkout held for recovery"));
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    pub(super) fn held_paths(&self) -> impl Iterator<Item = &String> {
        self.reserved.iter().chain(self.blocked.iter()).chain(self.drafts.keys())
            .chain(self.confirmed_deletes.iter()).chain(self.checkout_holds.pending_paths())
    }

    pub(super) fn held_projection_alias(&self, root: &Path, path: &str) -> bool {
        if !self.checkout_holds.has_projections() || !safe_alias_path(path) { return false; }
        let Ok(meta) = fs::metadata(root.join(path)) else { return false };
        has_hard_links(&meta) || self.checkout_holds.aliases_projection(path, &meta)
    }

    pub(super) fn read_checkout_text(&self, path: &str, full: &Path, expected: Option<&str>) -> Lookup<String> {
        use std::io::Read;
        if !self.checkout_holds.has_projections() { return read_text(full); }
        read_checked(full, |full| {
            let mut file = File::open(full)?;
            let meta = file.metadata()?;
            if self.checkout_holds.aliases_projection(path, &meta) {
                return Err(storage_error("file aliases a checkout held for recovery"));
            }
            let linked = has_hard_links(&meta);
            let held_error = || storage_error("hard-linked checkout is held for recovery");
            if linked && expected.is_none() { return Err(held_error()); }
            let mut text = String::new();
            file.read_to_string(&mut text)?;
            // Redo may verify an exact base, but must not turn changed linked
            // bytes into a new local edit while a projection identity is held.
            if linked && Some(text.as_str()) != expected { return Err(held_error()); }
            Ok(text)
        })
    }

    fn hold_checkout(&mut self, records: &Path, path: &str, projection: Option<FileIdentity>) -> io::Result<()> {
        let mut holds = self.checkout_holds.clone();
        let hold = holds.0.entry(path.into()).or_default();
        hold.pending = true;
        hold.projections.extend(projection);
        self.save_checkout_holds(records, holds)
    }

    pub(super) fn complete_checkout_hold(&mut self, records: &Path, root: &Path, path: &str) -> io::Result<()> {
        let mut holds = self.checkout_holds.clone();
        let Some(hold) = holds.0.get_mut(path) else { return Ok(()) };
        hold.pending = false;
        // The final reconciled projection is not displaced. For every other
        // projection, only a checked sweep can prove its inode is no longer visible.
        if let Some(current) = FileIdentity::at(&root.join(path)) {
            hold.projections.remove(&current);
        }
        let mut missing = hold.projections.clone();
        if find_visible_projections(root, &mut missing).is_ok() {
            hold.projections.retain(|id| !missing.contains(id));
        }
        // An inconclusive sweep retains the inode holds, not the reservation on
        // the already reconciled canonical path.
        if hold.projections.is_empty() { holds.0.remove(path); }
        self.save_checkout_holds(records, holds)
    }

    pub(super) fn prune_resolved_checkout_holds(&mut self, records: &Path, root: &Path) -> io::Result<()> {
        let mut missing: BTreeSet<_> = self.checkout_holds.0.values().filter(|hold| !hold.pending)
            .flat_map(|hold| hold.projections.iter().copied()).collect();
        if find_visible_projections(root, &mut missing).is_err() || missing.is_empty() {
            return Ok(()); // no proved absence to act on
        }
        let mut holds = self.checkout_holds.clone();
        holds.0.retain(|_, hold| {
            if hold.pending { return true; }
            hold.projections.retain(|id| !missing.contains(id));
            !hold.projections.is_empty()
        });
        self.save_checkout_holds(records, holds)
    }

    fn save_checkout_holds(&mut self, records: &Path, holds: CheckoutHolds) -> io::Result<()> {
        if self.checkout_holds == holds { return Ok(()); }
        let file = records.join(CUT_RECONCILIATION_FILE);
        if holds.0.is_empty() {
            fs::remove_file(&file)?;
            sync_dir(records)?;
        } else {
            write_private(&file, &postcard::to_allocvec(&(CUT_RECONCILIATION_MAGIC, &holds))
                .expect("encode checkout holds"))?;
        }
        if self.checkout_holds.has_projections() && !holds.has_projections() {
            self.releases += 1; // re-advertise unchanged paths that were withheld
        }
        self.checkout_holds = holds;
        Ok(())
    }

    pub(super) fn checkpoint(&mut self, path: &str, barrier: Barrier) -> io::Result<()> {
        #[cfg(test)]
        if self.faults.remove(&(path.to_owned(), barrier)) {
            return Err(storage_error(format!("injected at {barrier:?}")));
        }
        let _ = (path, barrier);
        Ok(())
    }

    #[cfg(unix)]
    pub(super) fn resume(
        &mut self, records: &Path, record_path: &Path, full: &Path, path: &str, state: &mut RecoveryState,
        writer: &str, fence: &ReadyFence<'_>,
    ) -> io::Result<Option<CommittedText>> {
        for _ in 0..16 {
            let Some(intent) = state.text_intents().get(path).cloned() else { return Ok(None) };
            let record = read_record(record_path, path);
            let mut effect = next_text_effect(Some(&intent), record.clone(), None, None);
            let mut ready = None;
            if let (ProjectionPhase::Ready { projection, native_parent }, Lookup::Found(rec)) = (intent.phase(), &record) {
                if !matches!(effect, TextEffect::Finish)
                    && riftpipe_core::recovery::record_proves_intent(rec, &intent, projection)
                {
                    let before = intent.checkout(projection.before(), projection.candidate()).map_err(storage_error)?;
                    let after = intent.checkout(projection.after(), projection.candidate()).map_err(storage_error)?;
                    let parent = native_parent.ok_or_else(|| storage_error("Ready lacks its native parent identity"))?;
                    let stage = Stage::open(full, projection.id(), parent, before.as_deref(), after.as_deref())?;
                    let witness = stage.witness()?;
                    effect = next_text_effect(Some(&intent), record.clone(), Some(witness), None);
                    ready = Some((stage, witness, before));
                }
            }
            let observe = |recovery: &Self, before: &Option<String>| -> io::Result<Lookup<String>> {
                let observed = recovery.read_checkout_text(path, full, before.as_deref());
                let confirmed = recovery.confirmed_missing.contains(path);
                if matches!(observed, Lookup::Missing) && before.is_some() && !confirmed {
                    return Err(storage_error("waiting for a second observation of the missing checkout"));
                }
                Ok(observed)
            };
            let mut observation = None;
            if matches!(effect, TextEffect::CheckBefore) {
                let p = intent.phase().projection().ok_or_else(|| storage_error("missing staged projection"))?;
                let before = intent.checkout(p.before(), p.candidate()).map_err(storage_error)?;
                let checked = observe(self, &before)?;
                effect = next_text_effect(Some(&intent), record.clone(), None, Some((&checked, fence)));
                observation = Some(checked);
            }
            let projection = || intent.phase().projection().ok_or_else(|| storage_error("missing staged projection"));
            let checked_record = || match &record {
                Lookup::Found(r) => Ok(r),
                _ => Err(storage_error("missing checked canonical text record")),
            };
            match effect {
                TextEffect::CheckBefore => unreachable!("checked before in this operation"),
                TextEffect::Stage => {
                    let previous = intent.phase().projection();
                    let observation = if let Some(observation) = observation {
                        observation
                    } else {
                        let before = intent.checkout(intent.initial_visible(), intent.initial()).map_err(storage_error)?;
                        observe(self, &before)?
                    };
                    let staged = stage_text(&intent, observation, rand::random(), writer).map_err(storage_error)?;
                    if let Some(old) = previous {
                        remove_orphan_stage(full, old.id())?;
                    }
                    state.stage(path, intent.id(), staged).map_err(storage_error)?;
                    save(records, state)?;
                    self.checkpoint(path, Barrier::Staged)?;
                }
                TextEffect::WriteRecord => {
                    let p = projection()?;
                    self.checkpoint(path, Barrier::WriteRecord)?;
                    write_private(record_path, &postcard::to_allocvec(p.candidate()).expect("encode canonical text record"))?;
                    self.checkpoint(path, Barrier::Record)?;
                }
                TextEffect::MarkReady(checked_before) => {
                    let p = projection()?;
                    // A matching record from an ambiguous replacement still needs confirmation.
                    File::open(record_path)?.sync_all()?;
                    sync_dir(records)?;
                    let before = intent.checkout(p.before(), p.candidate()).map_err(storage_error)?;
                    let after = intent.checkout(p.after(), p.candidate()).map_err(storage_error)?;
                    let stage = Stage::prepare(full, p.id(), before.as_deref(), after.as_deref())?;
                    state.ready(path, intent.id(), p.id(), ReadyAck {
                        record: checked_record()?, native_parent: Some(stage.parent_identity()), before: checked_before,
                    }).map_err(storage_error)?;
                    save(records, state)?;
                    self.checkpoint(path, Barrier::Ready)?;
                }
                TextEffect::Project => {
                    let p = projection()?;
                    let (stage, witness, before) = ready.ok_or_else(|| storage_error("missing native witness"))?;
                    self.checkpoint(path, Barrier::Project)?;
                    stage.prepare_project()?;
                    // The staged identity and all preflight syncs must precede
                    // the final observation so they cannot hide a later save.
                    if let Some(inode) = stage.projection_identity()? {
                        self.hold_checkout(records, path, Some(inode))?;
                        #[cfg(test)]
                        if let Some(text) = self.save_after_projection_hold.take() {
                            let save = full.with_extension("editor-save");
                            fs::write(&save, text)?;
                            fs::rename(save, full)?;
                        }
                    }
                    let observed = observe(self, &before)?;
                    if observed_text(observed)? != before {
                        state.reset_ready(path, intent.id(), p.id(), witness).map_err(storage_error)?;
                        save(records, state)?;
                        stage.cleanup()?;
                        continue;
                    }
                    stage.project()?;
                    self.checkpoint(path, Barrier::Projected)?;
                }
                TextEffect::MarkVisible => {
                    let p = projection()?;
                    observed_text(read_text(full))?; // a later save is allowed, a read error is not
                    let (_, witness, _) = ready.ok_or_else(|| storage_error("missing native witness"))?;
                    state.visible(path, intent.id(), p.id(), VisibleAck { record: checked_record()?, witness }).map_err(storage_error)?;
                    save(records, state)?;
                    self.checkpoint(path, Barrier::Visible)?;
                }
                TextEffect::Finish => {
                    let p = projection()?;
                    let record = checked_record()?.clone();
                    let projection = if matches!(intent.phase(), ProjectionPhase::Visible(_)) {
                        let text = intent.checkout(p.after(), p.candidate()).map_err(storage_error)?;
                        let observe_again = observed_text(read_text(full))? != text;
                        Some(InstalledText { text, observe_again })
                    } else {
                        // No file was installed. Confirm the canonical record before committing metadata.
                        File::open(record_path)?.sync_all()?;
                        sync_dir(records)?;
                        None
                    };
                    self.checkpoint(path, Barrier::Finish)?;
                    if projection.is_some() {
                        remove_orphan_stage(full, p.id())?;
                    }
                    // A revoke may snapshot the old committed view after an ambiguous
                    // Finish. Hold even without cuts until import and reconciliation.
                    self.hold_checkout(records, path, None)?;
                    state.finish(path, intent.id(), p.id(), &record).map_err(storage_error)?;
                    save(records, state)?;
                    self.checkpoint(path, Barrier::Finished)?;
                    return Ok(Some(CommittedText { record, projection }));
                }
                TextEffect::Blocked(e) => return Err(storage_error(e)),
                TextEffect::Done => return Ok(None),
            }
        }
        Err(storage_error("checkout kept changing during recovery; retrying on the next tick"))
    }

    #[cfg(not(unix))]
    pub(super) fn resume(
        &mut self, _records: &Path, _record_path: &Path, _full: &Path, _path: &str, _state: &mut RecoveryState,
        _writer: &str, _fence: &ReadyFence<'_>,
    ) -> io::Result<Option<CommittedText>> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "native text recovery requires UNIX projection witnesses"))
    }
}

#[cfg(unix)]
pub(super) fn installed_text_checkout(full: &Path, intent: &TextIntent) -> io::Result<bool> {
    let (projection, parent) = match intent.phase() {
        ProjectionPhase::Visible(projection) => (projection, None),
        ProjectionPhase::Ready { projection, native_parent: Some(parent) } => (projection, Some(*parent)),
        _ => return Ok(false),
    };
    let after = intent.checkout(projection.after(), projection.candidate()).map_err(storage_error)?;
    if after.is_none() { return Ok(false); }
    let Some(parent) = parent else { return Ok(true) };
    let before = intent.checkout(projection.before(), projection.candidate()).map_err(storage_error)?;
    let stage = Stage::open(full, projection.id(), parent, before.as_deref(), after.as_deref())?;
    Ok(stage.witness()? == ProjectionWitness::Installed)
}

#[cfg(not(unix))]
pub(super) fn installed_text_checkout(_full: &Path, _intent: &TextIntent) -> io::Result<bool> { Ok(false) }

pub(super) fn observed_text(observed: Lookup<String>) -> io::Result<Option<String>> {
    match observed {
        Lookup::Found(text) => Ok(Some(text)),
        Lookup::Missing => Ok(None),
        Lookup::Unreadable(e) => Err(storage_error(e)),
    }
}

#[cfg(unix)]
use projection::Stage;

#[cfg(unix)]
mod projection {
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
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
                let write_stage = match read_checked(&stage.tmp, |p| fs::read(p)) {
                    Lookup::Found(saved) if saved == text.as_bytes() => {
                        File::open(&stage.tmp)?.sync_all()?;
                        false
                    }
                    Lookup::Found(_) => {
                        // Only Staged can prepare a witness. A crash during its initial
                        // write may leave a partial regular file; Ready only opens it.
                        fs::remove_file(&stage.tmp)?;
                        true
                    }
                    Lookup::Missing => true,
                    Lookup::Unreadable(e) => return Err(storage_error(e)),
                };
                if write_stage {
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
            } else if stage.exists()? {
                return Err(storage_error("projection delete stage already exists"));
            }
            stage.checked_dir()?;
            Ok(stage)
        }

        pub(crate) fn open(full: &Path, id: ProjectionId, parent: NativeParent, before: Option<&str>, after: Option<&str>) -> io::Result<Self> {
            let tmp = projection_path(full, id);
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

        pub(super) fn projection_identity(&self) -> io::Result<Option<FileIdentity>> {
            if self.delete { return Ok(None); }
            FileIdentity::of(&fs::symlink_metadata(&self.tmp)?)
                .map(Some).ok_or_else(|| storage_error("projection stage is not a regular file"))
        }

        pub(super) fn prepare_project(&self) -> io::Result<()> {
            self.checked_dir()?;
            if !self.delete {
                match fs::symlink_metadata(&self.full) {
                    Ok(m) if m.is_file() => {
                        let staged = File::open(&self.tmp)?;
                        if staged.metadata()?.permissions() != m.permissions() {
                            staged.set_permissions(m.permissions())?;
                            staged.sync_all()?;
                        }
                    }
                    Ok(_) => return Err(storage_error("projection destination is not a regular file")),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        }

        /// Rename after the final checkout read, with no pre-rename durability work.
        pub(crate) fn project(&self) -> io::Result<()> {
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
    fn recovery_native_incomplete_stage_retries_without_projecting() {
        let dir = std::env::temp_dir().join(format!("riftpipe-partial-stage-{:032x}", rand::random::<u128>()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("card.md");
        fs::write(&path, "before").unwrap();
        let id = [17; 16];
        // Power loss after create_new and the first bytes of a multi-byte character.
        fs::write(projection_path(&path, id), [0xf0, 0x9f]).unwrap();
        let stage = Stage::prepare(&path, id, Some("before"), Some("after 🌲"))
            .expect("partial Staged temp must be replaceable");
        assert_eq!(stage.witness().unwrap(), NotInstalled);
        assert_eq!(fs::read_to_string(&path).unwrap(), "before");
        stage.prepare_project().unwrap();
        stage.project().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "after 🌲");
        fs::remove_dir_all(dir).unwrap();
    }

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
        reopened.prepare_project().unwrap();
        reopened.project().unwrap();
        assert_eq!(stage.witness().unwrap(), Installed, "rename consumes the stage");
        assert_eq!(fs::read_to_string(&path).unwrap(), "same bytes");

        let delete = Stage::prepare(&path, [2; 16], Some("same bytes"), None).unwrap();
        assert_eq!(delete.witness().unwrap(), NotInstalled);
        delete.prepare_project().unwrap();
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
