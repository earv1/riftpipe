//! Checked native storage for write-ahead recovery.
//!
//! Recovery guarantees cover the board's canonical paths and its own staging
//! files; content the local user duplicates under another name (`cp`, hard link,
//! rename) is local authorship, as on main.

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
const CUT_RECONCILIATION_MAGIC: &str = "riftpipe-native-cut-reconciliation-v1";
const CUT_RECONCILIATION_INODES: &str = "riftpipe-native-cut-reconciliation-v2";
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

fn decode_checkout_holds(bytes: &[u8]) -> io::Result<(BTreeSet<String>, bool)> {
    if let Ok((CUT_RECONCILIATION_MAGIC, paths)) = postcard::from_bytes::<(&str, BTreeSet<String>)>(bytes) {
        if paths.iter().all(|path| valid_text_path(path))
            && postcard::to_allocvec(&(CUT_RECONCILIATION_MAGIC, &paths)).expect("encode checkout holds") == bytes
        {
            return Ok((paths, false));
        }
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct LegacyHold<I: Ord> {
        pending: bool,
        projections: BTreeSet<I>,
    }
    fn legacy_pending<I: Ord + serde::Serialize + serde::de::DeserializeOwned>(
        bytes: &[u8], magic: &str,
    ) -> Option<BTreeSet<String>> {
        let (version, holds): (&str, BTreeMap<String, LegacyHold<I>>) = postcard::from_bytes(bytes).ok()?;
        if version != magic || !holds.iter().all(|(path, hold)| valid_text_path(path)
            && (hold.pending || !hold.projections.is_empty()))
            || postcard::to_allocvec(&(version, &holds)).expect("encode legacy checkout holds") != bytes
        {
            return None;
        }
        Some(holds.into_iter().filter_map(|(path, hold)| hold.pending.then_some(path)).collect())
    }
    // The journal already owns any active stage. A completed recovery no longer
    // owns a displaced inode at a name the local user created.
    type StampedIdentity = (u64, u64, Option<(u64, i64, i64)>);
    legacy_pending::<(u64, u64)>(bytes, CUT_RECONCILIATION_INODES)
        .or_else(|| legacy_pending::<StampedIdentity>(bytes, CUT_RECONCILIATION_STAMPED))
        .map(|paths| (paths, true))
        .ok_or_else(|| storage_error("invalid checkout holds"))
}

/// The adapter-only hold bridges Finish and reconciliation. Only the owner of
/// this namespace's journal lock may rewrite a legacy marker.
pub(super) fn load_checkout_holds(records: &Path, migrate: bool) -> io::Result<BTreeSet<String>> {
    match read_checked(&records.join(CUT_RECONCILIATION_FILE), |path| {
        let (paths, legacy) = decode_checkout_holds(&fs::read(path)?)?;
        sync_dir(records)?;
        if migrate && legacy { save_checkout_holds(records, &paths)?; }
        Ok(paths)
    }) {
        Lookup::Found(paths) => Ok(paths),
        Lookup::Missing => Ok(BTreeSet::new()),
        Lookup::Unreadable(error) => Err(storage_error(error)),
    }
}

fn save_checkout_holds(records: &Path, paths: &BTreeSet<String>) -> io::Result<()> {
    let file = records.join(CUT_RECONCILIATION_FILE);
    if paths.is_empty() {
        fs::remove_file(&file)?;
        sync_dir(records)
    } else {
        write_private(&file, &postcard::to_allocvec(&(CUT_RECONCILIATION_MAGIC, paths))
            .expect("encode checkout holds"))
    }
}

fn other_namespace_work(records: &Path, topic: &[u8; 32]) -> io::Result<(BTreeSet<String>, bool)> {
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
    let mut paths = load_checkout_holds(records, false)?;
    paths.extend(journal_paths);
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
        match other_namespace_work(&records, &topic) {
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

/// Unlike a hard link, a symlink resolving to a held name is still an access to
/// the canonical path. So is another spelling of the same directory entry.
pub(super) fn checkout_alias(root: &Path, candidate: &str, held: &str) -> bool {
    if candidate == held || !safe_alias_path(candidate) { return false; }
    if traverses_symlink(root, candidate) {
        match fs::canonicalize(root.join(candidate)) {
            Ok(path) => if fs::canonicalize(root.join(held)).is_ok_and(|held| path == held) { return true; },
            Err(_) => return true, // a dangling link could resolve to the held path once installed
        }
    }
    same_entry_alias(root, candidate, held, || same_inode(&root.join(candidate), &root.join(held)))
}

pub(super) fn same_entry_alias(root: &Path, candidate: &str, held: &str, same_inode: impl FnOnce() -> bool) -> bool {
    (same_folded_path(candidate, held) || same_inode()) && !distinct_case_names(root, candidate, held)
}

#[cfg(unix)]
fn same_inode(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let (Ok(a), Ok(b)) = (fs::metadata(a), fs::metadata(b)) else { return false };
    a.is_file() && b.is_file() && a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(not(unix))]
fn same_inode(_a: &Path, _b: &Path) -> bool { false }

fn distinct_case_names(root: &Path, a: &str, b: &str) -> bool {
    let mut dir = root.to_path_buf();
    for (a, b) in a.split('/').zip(b.split('/')) {
        if a != b {
            let Ok(entries) = fs::read_dir(&dir) else { return false };
            let (mut found_a, mut found_b) = (false, false);
            for entry in entries.flatten() {
                let name = entry.file_name();
                found_a |= name == a;
                found_b |= name == b;
                if found_a && found_b { return true; }
            }
        }
        dir.push(a);
    }
    false
}

fn projection_stage_alias(root: &Path, path: &str) -> bool {
    safe_alias_path(path) && traverses_symlink(root, path) && fs::canonicalize(root.join(path)).is_ok_and(|target| {
        target.file_name().and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix(PROJECTION_PREFIX)?.strip_suffix(".tmp"))
            .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    })
}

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

const PROJECTION_PREFIX: &str = ".riftpipe-projection-";

fn projection_path(full: &Path, id: ProjectionId) -> PathBuf {
    let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
    full.with_file_name(format!("{PROJECTION_PREFIX}{hex}.tmp"))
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
    pub(super) checkout_holds: BTreeSet<String>,
    pub(super) drafts: HashMap<String, TextIntent>,
    pub(super) blocked: HashSet<String>,
    pub(super) deferred: HashSet<String>,
    pub(super) follow_up: HashSet<String>,
    pub(super) confirmed_missing: HashSet<String>,
    /// Confirmed removals not yet drafted, even if the checkout has since reappeared.
    pub(super) confirmed_deletes: HashSet<String>,
    pub(super) releases: u64,
    #[cfg(test)]
    pub(super) journal_loads: std::cell::Cell<usize>,
    #[cfg(test)]
    pub(super) checkout_writes: usize,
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
        (self.unknown && (resembles_text_path(path) || root.is_some_and(|r| traverses_symlink(r, path))))
            || self.held_paths().any(|held| held == path)
            || root.is_some_and(|root| self.blocks_alias(root, path))
    }

    pub(super) fn blocks_alias(&self, root: &Path, path: &str) -> bool {
        let mut held = self.held_paths().peekable();
        held.peek().is_some() && (projection_stage_alias(root, path) || held.any(|name| checkout_alias(root, path, name)))
    }

    fn held_paths(&self) -> impl Iterator<Item = &String> {
        self.reserved.iter().chain(self.blocked.iter()).chain(self.drafts.keys())
            .chain(self.confirmed_deletes.iter()).chain(self.checkout_holds.iter())
    }

    fn hold_checkout(&mut self, records: &Path, path: &str) -> io::Result<()> {
        if self.checkout_holds.contains(path) { return Ok(()); }
        let mut holds = self.checkout_holds.clone();
        holds.insert(path.into());
        save_checkout_holds(records, &holds)?;
        self.checkout_holds = holds;
        Ok(())
    }

    pub(super) fn complete_checkout_hold(&mut self, records: &Path, path: &str) -> io::Result<()> {
        if !self.checkout_holds.contains(path) { return Ok(()); }
        let mut holds = self.checkout_holds.clone();
        holds.remove(path);
        save_checkout_holds(records, &holds)?;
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
                let observed = read_text(full);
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
                    // Durably reserve the canonical path before the final read;
                    // never interpose this sync between that read and the rename.
                    self.hold_checkout(records, path)?;
                    #[cfg(test)]
                    if let Some(text) = self.save_after_projection_hold.take() {
                        let save = full.with_extension("editor-save");
                        fs::write(&save, text)?;
                        fs::rename(save, full)?;
                    }
                    let observed = observe(self, &before)?;
                    if observed_text(observed)? != before {
                        state.reset_ready(path, intent.id(), p.id(), witness).map_err(storage_error)?;
                        save(records, state)?;
                        stage.cleanup()?;
                        continue;
                    }
                    stage.project()?;
                    #[cfg(test)]
                    {
                        self.checkout_writes += 1;
                    }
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
                    self.hold_checkout(records, path)?;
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
    fn recovery_native_idle_alias_gate_does_not_inspect_stages() {
        let dir = std::env::temp_dir().join(format!("riftpipe-idle-alias-{:032x}", rand::random::<u128>()));
        fs::create_dir(&dir).unwrap();
        let stage = projection_path(&dir.join("card.md"), [1; 16]);
        fs::write(&stage, "staged").unwrap();
        std::os::unix::fs::symlink(stage, dir.join("preview.bin")).unwrap();
        let mut recovery = TextRecovery::default();
        assert!(!recovery.blocks_alias(&dir, "preview.bin"), "idle gate must not probe even a stage alias");
        recovery.reserved.insert("card.md".into());
        assert!(recovery.blocks_alias(&dir, "preview.bin"), "an active stage remains protected");
        fs::remove_dir_all(dir).unwrap();
    }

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
