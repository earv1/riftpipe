//! A folder **workspace** (DESIGN.md §17): a directory tree where each file is a
//! resource bound to a sync algorithm (per the [`Manifest`]) and a byte backing
//! (file on disk, or in-memory). The multiplexed session ([`super::folder`])
//! drives every resource over one link.
//!
//! Resources appear two ways: by **scanning** the directory (local files) and by
//! **discovery** (a frame arrives for a path we don't have yet — the peer has a
//! file we don't). Both funnel through [`Workspace::ensure`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::file_types::backing::{Backing, FileBacking, MemoryRegistry};
use crate::sync::manifest::{BackingChoice, Manifest};
use crate::file_types::strategy::{Kind, SyncStrategy};

/// Recent fingerprints a resource / tombstone remembers (oldest first).
pub const SEEN_CAP: usize = 8;
/// Deletion ids a tombstone stands for (also the cap applied to a peer's
/// `ids` on receipt — this list is on the wire).
pub const DELETION_IDS_CAP: usize = 8;
/// Deletion ids a re-created resource remembers having superseded — its whole
/// delete/re-create chain, not just the last step (local-only, never on the
/// wire). A peer still holding a tombstone from any step of the chain must
/// find its id here, or it would delete the restored file. 64 covers a peer
/// that stays offline through 64 delete/re-create cycles of ONE path; the
/// cost is ≤512 B per such path in memory and in the index, and paths that
/// were never deleted carry nothing.
pub const SUPERSEDED_CAP: usize = 64;
pub type Hash = [u8; 32];

/// Make `h` the most-recent entry (moving it if present), keeping ≤ SEEN_CAP.
pub fn push_seen(seen: &mut Vec<Hash>, h: Hash) {
    seen.retain(|x| *x != h);
    seen.push(h);
    if seen.len() > SEEN_CAP {
        let excess = seen.len() - SEEN_CAP;
        seen.drain(..excess);
    }
}

/// Make deletion id `id` the most-recent entry (moving it if present),
/// keeping ≤ DELETION_IDS_CAP (oldest dropped).
pub fn push_deletion_id(ids: &mut Vec<u64>, id: u64) {
    push_capped(ids, id, DELETION_IDS_CAP);
}

/// Make `id` the most-recent entry of `list` (moving it if present), keeping
/// ≤ `cap` entries (oldest dropped).
fn push_capped(list: &mut Vec<u64>, id: u64, cap: usize) {
    list.retain(|x| *x != id);
    list.push(id);
    if list.len() > cap {
        let excess = list.len() - cap;
        list.drain(..excess);
    }
}

/// What a re-creation of a tombstoned path supersedes: the ids the deleted
/// resource had itself superseded (`prior`, the earlier chain) plus the
/// tombstone's own `ids`, oldest first, capped at SUPERSEDED_CAP.
fn superseded_by_recreating(t: Tombstone) -> Vec<u64> {
    let mut out = Vec::new();
    for id in t.prior.into_iter().chain(t.ids) {
        push_capped(&mut out, id, SUPERSEDED_CAP);
    }
    out
}

/// The id of deleting `rel` from a resource in state (`seen`, `superseded`).
/// **Deterministic**, not random: two peers that independently delete the
/// same content with the same history mint the SAME id, so if one of them
/// later restores the file, the other's deletion is recognized as superseded
/// even when the two deletes never reached each other (link down, crash
/// before the index was saved, a delete detected at startup). `superseded`
/// is mixed in so deleting a re-created file mints a fresh id rather than
/// the one the re-creation overrode.
pub fn deletion_id(rel: &str, seen: &[Hash], superseded: &[u64]) -> u64 {
    let mut h = blake3::Hasher::new();
    h.update(b"riftpipe/folder-delete/v1\0");
    h.update(rel.as_bytes());
    h.update(&[0]);
    h.update(seen.last().unwrap_or(&[0u8; 32]));
    let mut sup = superseded.to_vec();
    sup.sort_unstable();
    sup.dedup();
    for id in sup {
        h.update(&id.to_le_bytes());
    }
    u64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().expect("8 bytes"))
}

/// A deleted path: what a peer needs to judge delete-vs-concurrent-edit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tombstone {
    /// The deletion(s) this tombstone stands for (oldest first, capped): our
    /// own, plus any a peer deleted independently — a re-creation overrides
    /// all of them.
    pub ids: Vec<u64>,
    pub seen: Vec<Hash>,
    /// The ids the deleted resource had itself superseded (earlier steps of
    /// its delete/re-create chain). Local-only (persisted, never sent): a
    /// re-creation supersedes `prior` ∪ `ids`, so a peer's stale tombstone
    /// from ANY earlier step is still recognized.
    pub prior: Vec<u64>,
    /// Loop guard: one re-assert per heartbeat (in-memory only).
    #[serde(skip)]
    pub reasserted: bool,
    /// An `EMPTY_CONTENT` for this path was already answered with the delete
    /// this session (in-memory only): the next one means the peer kept its
    /// empty file over our deletion, and resurrects it (`folder::delta_for_tombstone`).
    #[serde(skip)]
    pub empty_challenged: bool,
}

/// Folder index file (inside the root; dot-prefixed so the scan never
/// syncs it): last-known live files + tombstones, so deletes survive restarts.
pub const INDEX_FILE: &str = ".riftpipe-folder-index";
const INDEX_VERSION: u32 = 3; // v2: Tombstone.ids (was a single id); v3: Tombstone.prior

#[derive(Serialize, Deserialize, Default)]
struct LiveEntry {
    seen: Vec<Hash>,
    superseded: Vec<u64>,
}

#[derive(Serialize, Deserialize)]
struct IndexFile {
    version: u32,
    live: std::collections::BTreeMap<String, LiveEntry>,
    tombstones: std::collections::BTreeMap<String, Tombstone>,
}

/// One synced thing: its algorithm + where its bytes live.
pub struct Resource {
    pub kind: Kind,
    pub strategy: Box<dyn SyncStrategy>,
    pub backing: Box<dyn Backing>,
    /// Fingerprints after each local observe/merge. Empty ⇔ never materialized.
    pub seen: Vec<Hash>,
    /// Deletion ids this resource overrode by being re-created locally.
    pub superseded: Vec<u64>,
}

impl Resource {
    /// Record the strategy's current fingerprint into `seen`.
    pub fn note_state(&mut self) {
        push_seen(&mut self.seen, self.strategy.fingerprint());
    }
    /// Materialize merged bytes and note them.
    pub fn store(&mut self, bytes: &[u8]) {
        self.backing.store(bytes);
        self.note_state();
    }
    /// A file-backed resource we had materialized is gone from disk.
    pub fn locally_deleted(&self) -> bool {
        self.backing.on_disk() && !self.seen.is_empty() && !self.backing.exists()
    }
}

pub struct Workspace {
    root: PathBuf,
    _checkout_lock: std::fs::File,
    manifest: Manifest,
    /// Global in-memory mode (`--memory`): hold bytes in RAM (and surface them
    /// via the `process` file) instead of mirroring to disk. A rule-level
    /// `backing` key in the manifest overrides this per glob.
    memory: bool,
    registry: MemoryRegistry,
    resources: HashMap<String, Resource>,
    tombstones: HashMap<String, Tombstone>,
    dirty: bool,
    /// Paths the peer is known to hold empty this session — we sent their
    /// EMPTY_CONTENT, or received it (`folder::apply_inbound`) — so converged
    /// peers stay quiet.
    empty_announced: std::collections::HashSet<String>,
}

impl Workspace {
    /// Lock and check the checkout before loading resources for folder sync.
    /// In memory mode their bytes are read once into RAM.
    pub fn new(root: impl Into<PathBuf>, manifest: Manifest, memory: bool) -> std::io::Result<Self> {
        let root = root.into();
        let checkout_lock = super::control::lock_peer(&root).ok_or_else(|| {
            super::recovery::storage_error(format!("cannot lock folder checkout {}", root.display()))
        })?;
        super::recovery::check_other_namespaces(&root.join(super::tree::SYNC_DIR), None)?;
        let mut ws = Workspace {
            root,
            _checkout_lock: checkout_lock,
            manifest,
            memory,
            registry: MemoryRegistry::new(),
            resources: HashMap::new(),
            tombstones: HashMap::new(),
            dirty: false,
            empty_announced: std::collections::HashSet::new(),
        };
        for rel in ws.scan_disk()? {
            ws.create(&rel);
        }
        ws.load_index();
        Ok(ws)
    }

    /// The in-memory registry (for the `process` observability file).
    pub fn registry(&self) -> MemoryRegistry {
        self.registry.clone()
    }

    /// The workspace root directory (so the folder session can watch it for
    /// filesystem events instead of polling).
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Relative paths of all currently-known resources (sorted, for stable
    /// iteration / advertising).
    pub fn paths(&self) -> Vec<String> {
        let mut v: Vec<String> = self.resources.keys().cloned().collect();
        v.sort();
        v
    }

    pub fn get_mut(&mut self, rel: &str) -> Option<&mut Resource> {
        self.resources.get_mut(rel)
    }

    /// Ensure a resource exists for `rel`, creating it from the manifest if new.
    /// Returns `None` if the assigned algorithm isn't implemented yet (the
    /// resource is skipped rather than panicking on a stub). `None` also for
    /// tombstoned paths — a peer delta for a deleted path goes through
    /// `resurrect`.
    pub fn ensure(&mut self, rel: &str) -> Option<&mut Resource> {
        if self.tombstones.contains_key(rel) {
            return None;
        }
        if !self.resources.contains_key(rel) {
            self.create(rel);
        }
        self.resources.get_mut(rel)
    }

    /// Pick up files created on disk since the last scan. Under global
    /// `--memory`, only paths a `backing = "file"` rule pins to disk (the rest
    /// are RAM-backed and read disk once, at startup, as a seed).
    /// Returns the newly-added paths.
    pub fn refresh_disk(&mut self) -> std::io::Result<Vec<String>> {
        let mut added = Vec::new();
        if self.memory && !self.manifest.has_file_rule() {
            return Ok(added); // nothing is file-backed: no walk
        }
        for rel in self.scan_disk()? {
            if self.memory && self.manifest.backing_for(&rel) != Some(BackingChoice::File) {
                continue;
            }
            if !self.resources.contains_key(&rel) {
                self.create(&rel);
                if self.resources.contains_key(&rel) {
                    added.push(rel);
                }
            }
        }
        Ok(added)
    }

    /// Whether `rel` is currently tombstoned (deleted, not yet superseded).
    pub fn is_tombstoned(&self, rel: &str) -> bool {
        self.tombstones.contains_key(rel)
    }

    /// The tombstone for `rel`, if any.
    pub fn tombstone(&self, rel: &str) -> Option<&Tombstone> {
        self.tombstones.get(rel)
    }

    /// A mutable handle to the tombstone for `rel`, if any.
    pub fn tombstone_mut(&mut self, rel: &str) -> Option<&mut Tombstone> {
        self.tombstones.get_mut(rel)
    }

    /// Tombstoned paths, sorted.
    pub fn tombstone_paths(&self) -> Vec<String> {
        let mut v: Vec<String> = self.tombstones.keys().cloned().collect();
        v.sort();
        v
    }

    /// Mark the index dirty (needs persisting).
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// A new link session starts: the peer may lack any empty file again, and
    /// every tombstone's EMPTY_CONTENT challenge starts over.
    pub fn begin_session(&mut self) {
        self.empty_announced.clear();
        for t in self.tombstones.values_mut() {
            t.empty_challenged = false;
        }
    }

    /// Record that the peer holds `rel` empty this session (its EMPTY_CONTENT went
    /// out or came in); true the first time.
    pub fn note_empty_announced(&mut self, rel: &str) -> bool {
        self.empty_announced.insert(rel.to_string())
    }

    /// Clear every tombstone's re-assert guard — called once per heartbeat.
    pub fn rearm_tombstones(&mut self) {
        for t in self.tombstones.values_mut() {
            t.reasserted = false;
        }
    }

    /// A fresh (empty) strategy for `rel` per the manifest; `None` if unimplemented.
    pub fn fresh_strategy(&self, rel: &str) -> Option<Box<dyn SyncStrategy>> {
        let k = self.manifest.kind_for(rel);
        k.is_implemented().then(|| crate::file_types::strategy::build(k, rel))
    }

    /// Local delete observed: drop the resource, mint a tombstone (the
    /// deterministic [`deletion_id`], the resource's `seen`), return a copy for
    /// the wire.
    pub fn record_local_delete(&mut self, rel: &str) -> Option<Tombstone> {
        let res = self.resources.remove(rel)?;
        self.registry.remove(rel);
        let t = Tombstone {
            ids: vec![deletion_id(rel, &res.seen, &res.superseded)],
            seen: res.seen,
            prior: res.superseded,
            reasserted: false,
            empty_challenged: false,
        };
        self.tombstones.insert(rel.to_string(), t.clone());
        self.dirty = true;
        Some(t)
    }

    /// Apply a peer's delete: remove the bytes, drop the resource, adopt the
    /// peer's `ids`; `seen` = ours, then theirs pushed on top (capped). If the
    /// bytes can't be removed, the resource is kept, nothing is recorded and
    /// the error is returned (the peer re-asserts on our next advert, so it is
    /// retried).
    pub fn apply_remote_delete(&mut self, rel: &str, ids: &[u64], seen: &[Hash]) -> std::io::Result<()> {
        let (mut merged, mut prior) = (Vec::new(), Vec::new());
        if let Some(res) = self.resources.get_mut(rel) {
            res.backing.remove()?;
            let res = self.resources.remove(rel).expect("present");
            self.registry.remove(rel);
            merged = res.seen;
            prior = res.superseded;
        }
        for h in seen {
            push_seen(&mut merged, *h);
        }
        let mut t = Tombstone { ids: Vec::new(), seen: merged, prior, reasserted: false, empty_challenged: false };
        for id in ids {
            push_deletion_id(&mut t.ids, *id);
        }
        self.tombstones.insert(rel.to_string(), t);
        self.dirty = true;
        Ok(())
    }

    /// A peer's delete for a path we ALSO deleted (independently, or an echo):
    /// fold its ids and fingerprints into our tombstone, so a later local
    /// re-creation overrides the peer's deletion too — otherwise the peer
    /// would re-assert its own id against the restored file and delete it.
    pub fn merge_remote_delete(&mut self, rel: &str, ids: &[u64], seen: &[Hash]) {
        let Some(t) = self.tombstones.get_mut(rel) else { return };
        let before = (t.ids.clone(), t.seen.clone());
        for id in ids {
            if !t.ids.contains(id) {
                push_deletion_id(&mut t.ids, *id);
            }
        }
        for h in seen {
            if !t.seen.contains(h) {
                push_seen(&mut t.seen, *h);
            }
        }
        if (t.ids.clone(), t.seen.clone()) != before {
            self.dirty = true;
        }
    }

    /// Bring a tombstoned path back with `strategy` (already holding the
    /// peer's merged state) and `bytes` as its content. The tombstone's chain
    /// (`prior` ∪ `ids`) becomes `superseded`: the deletion was overruled, and
    /// a later delete of this content must mint a fresh [`deletion_id`] (else
    /// it would collide with the overruled one and be rejected by the peer
    /// that restored it).
    pub fn resurrect(&mut self, rel: &str, strategy: Box<dyn SyncStrategy>, bytes: &[u8]) {
        let superseded = self.tombstones.remove(rel).map(superseded_by_recreating).unwrap_or_default();
        let kind = self.manifest.kind_for(rel);
        let backing = self.make_backing(rel);
        let mut res = Resource {
            kind,
            strategy,
            backing,
            seen: Vec::new(),
            superseded,
        };
        res.store(bytes);
        self.resources.insert(rel.to_string(), res);
        self.dirty = true;
    }

    /// The rule-level/global memory choice plus seeding from disk — the
    /// backing-construction half of `create`, shared with `resurrect`.
    fn make_backing(&self, rel: &str) -> Box<dyn Backing> {
        // A rule-level `backing` key wins over the global --memory flag; absent,
        // the resource inherits the run's mode.
        let use_memory = match self.manifest.backing_for(rel) {
            Some(BackingChoice::Memory) => true,
            Some(BackingChoice::File) => false,
            None => self.memory,
        };
        if use_memory {
            let mut mb = self.registry.backing(rel);
            // Seed from disk once, if the file exists (sharing a dir into RAM).
            if let Ok(bytes) = std::fs::read(self.root.join(rel)) {
                mb.store(&bytes);
            }
            Box::new(mb)
        } else {
            Box::new(FileBacking::new(rel, self.root.join(rel)))
        }
    }

    /// Build a resource for `rel`. Skips (with a warning) algorithms that aren't
    /// implemented, so a manifest referencing a stub fails loudly but safely.
    fn create(&mut self, rel: &str) {
        let kind = self.manifest.kind_for(rel);
        if !kind.is_implemented() {
            eprintln!("[riftpipe] skipping {rel}: {kind:?} not implemented yet");
            return;
        }
        let strategy = crate::file_types::strategy::build(kind, rel);
        let backing = self.make_backing(rel);
        // A creation of a tombstoned path is a local re-creation: it
        // overrides every deletion the tombstone stands for, and the earlier
        // chain the deleted resource had already overridden.
        let superseded = self.tombstones.remove(rel).map(superseded_by_recreating).unwrap_or_default();
        self.resources.insert(
            rel.to_string(),
            Resource {
                kind,
                strategy,
                backing,
                seen: Vec::new(),
                superseded,
            },
        );
        self.dirty = true;
    }

    /// Restore `seen`/`superseded` for live resources and tombstones for
    /// deleted paths from the last saved index, detecting offline changes.
    fn load_index(&mut self) {
        let Ok(bytes) = std::fs::read(self.root.join(INDEX_FILE)) else { return };
        let idx: IndexFile = match postcard::from_bytes::<IndexFile>(&bytes) {
            Ok(i) if i.version == INDEX_VERSION => i,
            _ => {
                eprintln!("[riftpipe] ignoring unreadable {INDEX_FILE}");
                return;
            }
        };
        for (rel, e) in idx.live {
            if let Some(res) = self.resources.get_mut(&rel) {
                res.seen = e.seen;
                res.superseded = e.superseded;
            } else if !self.root.join(&rel).exists() {
                // Live last run, gone now: deleted while we were offline. Same
                // deterministic id the live delete would have minted.
                let ids = vec![deletion_id(&rel, &e.seen, &e.superseded)];
                let t = Tombstone { ids, seen: e.seen, prior: e.superseded, reasserted: false, empty_challenged: false };
                self.tombstones.insert(rel, t);
                self.dirty = true;
            } // else: on disk but no resource (e.g. manifest now maps it to a stub) — leave it alone
        }
        for (rel, t) in idx.tombstones {
            if let Some(res) = self.resources.get_mut(&rel) {
                // Re-created while offline: overrides the tombstone's whole chain.
                for id in superseded_by_recreating(t) {
                    push_capped(&mut res.superseded, id, SUPERSEDED_CAP);
                }
                self.dirty = true;
            } else {
                self.tombstones.insert(rel, t);
            }
        }
    }

    /// Persist the index if anything changed (atomic + durable: per-process tmp
    /// file, fsync, rename). Errors are logged, never fatal, and leave the
    /// index dirty so the next call retries. Only file-backed, materialized
    /// resources are "live".
    pub fn save_index_if_dirty(&mut self) {
        if !self.dirty {
            return;
        }
        let live = self
            .resources
            .iter()
            .filter(|(_, r)| r.backing.on_disk() && !r.seen.is_empty())
            .map(|(p, r)| (p.clone(), LiveEntry { seen: r.seen.clone(), superseded: r.superseded.clone() }))
            .collect();
        let tombstones = self.tombstones.iter().map(|(p, t)| (p.clone(), t.clone())).collect();
        let idx = IndexFile { version: INDEX_VERSION, live, tombstones };
        let Ok(bytes) = postcard::to_allocvec(&idx) else { return };
        // Per-pid tmp name: two processes sharing a root never clobber each
        // other's half-written tmp file.
        let tmp = self.root.join(format!("{INDEX_FILE}.{}.tmp", std::process::id()));
        let write = || -> std::io::Result<()> {
            let mut f = std::fs::File::create(&tmp)?;
            std::io::Write::write_all(&mut f, &bytes)?;
            f.sync_all()?; // durable before it becomes the index
            std::fs::rename(&tmp, self.root.join(INDEX_FILE))
        };
        match write() {
            Ok(()) => self.dirty = false,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                eprintln!("[riftpipe] could not save {INDEX_FILE} (will retry): {e}");
            }
        }
    }

    /// Recursively list files under `root` as `/`-separated relative paths,
    /// skipping dotfiles/dirs, the manifest, and `.ticket` sidecars.
    fn scan_disk(&self) -> std::io::Result<Vec<String>> {
        let mut out = Vec::new();
        if self.root.is_dir() {
            walk(&self.root, &self.root, &mut out)?;
        }
        out.sort();
        Ok(out)
    }
}

fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || name == "riftpipe.toml" || name.ends_with(".ticket") {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            walk(root, &path, out)?;
        } else if path.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_dir(tag: &str) -> PathBuf {
        // A test-local temp dir; no rng needed — pid + tag is unique enough here.
        let d = std::env::temp_dir().join(format!("riftpipe-ws-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("docs")).unwrap();
        std::fs::create_dir_all(d.join("state")).unwrap();
        d
    }

    #[test]
    fn scans_and_assigns_algorithms_from_the_manifest() {
        let root = unique_dir("scan");
        std::fs::write(root.join("docs/readme.md"), b"# hi").unwrap();
        std::fs::write(root.join("blob.bin"), b"\x00\x01\x02").unwrap();
        std::fs::write(root.join("riftpipe.toml"), b"ignored").unwrap();
        std::fs::write(root.join(".hidden"), b"skip").unwrap();

        let manifest = Manifest::parse(
            r#"
            default = "rsync-file"
            [[rule]]
            glob = "**/*.md"
            algo = "text-crdt"
            "#,
        )
        .unwrap();

        let ws = Workspace::new(&root, manifest, false).unwrap();
        let paths = ws.paths();
        assert!(paths.contains(&"docs/readme.md".to_string()));
        assert!(paths.contains(&"blob.bin".to_string()));
        assert!(!paths.iter().any(|p| p.contains("riftpipe.toml") || p.contains("hidden")));

        let mut ws = ws;
        assert_eq!(ws.get_mut("docs/readme.md").unwrap().kind, Kind::TextCrdt);
        assert_eq!(ws.get_mut("blob.bin").unwrap().kind, Kind::RsyncFile);

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn ensure_discovers_a_peer_only_path() {
        let root = unique_dir("discover");
        let ws = Workspace::new(&root, Manifest::default(), false);
        let mut ws = ws.unwrap();
        assert!(ws.get_mut("new/from/peer.bin").is_none());
        assert!(ws.ensure("new/from/peer.bin").is_some()); // created on demand
        assert_eq!(ws.get_mut("new/from/peer.bin").unwrap().kind, Kind::RsyncFile);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn memory_mode_seeds_from_disk_and_registers() {
        let root = unique_dir("mem");
        std::fs::write(root.join("a.bin"), b"hello").unwrap();
        let ws = Workspace::new(&root, Manifest::default(), true).unwrap();
        let snap = ws.registry().snapshot();
        assert_eq!(snap, vec![("a.bin".to_string(), b"hello".to_vec())]);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn rule_level_backing_overrides_the_global_flag() {
        let manifest = Manifest::parse(
            r#"
            default = "rsync-file"
            [[rule]]
            glob = "state/**"
            algo = "rsync-file"
            backing = "memory"
            [[rule]]
            glob = "**/*.md"
            algo = "text-crdt"
            backing = "file"
            "#,
        )
        .unwrap();

        // File mode (--memory absent): the memory-ruled glob still lands in RAM
        // AND registers with the MemoryRegistry (the `process` sidecar's view).
        let root = unique_dir("backing-file");
        std::fs::write(root.join("state/live.bin"), b"ram").unwrap();
        std::fs::write(root.join("docs/keep.md"), b"# disk").unwrap();
        let ws = Workspace::new(&root, manifest.clone(), false).unwrap();
        assert_eq!(
            ws.registry().snapshot(),
            vec![("state/live.bin".to_string(), b"ram".to_vec())],
            "memory-ruled resource is in RAM (seeded) and registered; file-ruled is not",
        );
        std::fs::remove_dir_all(&root).ok();

        // Memory mode (--memory): the file-ruled glob still writes through to disk.
        let root = unique_dir("backing-mem");
        std::fs::write(root.join("state/live.bin"), b"ram").unwrap();
        std::fs::write(root.join("docs/keep.md"), b"# disk").unwrap();
        let mut ws = Workspace::new(&root, manifest, true).unwrap();
        let names: Vec<String> = ws.registry().snapshot().into_iter().map(|(n, _)| n).collect();
        assert!(names.contains(&"state/live.bin".to_string()));
        assert!(!names.contains(&"docs/keep.md".to_string()), "file-ruled stays off the registry");
        ws.get_mut("docs/keep.md").unwrap().backing.store(b"# still disk");
        assert_eq!(std::fs::read(root.join("docs/keep.md")).unwrap(), b"# still disk");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn memory_mode_picks_up_new_files_under_a_file_rule() {
        let manifest = Manifest::parse(
            r#"
            default = "rsync-file"
            [[rule]]
            glob = "docs/**"
            algo = "rsync-file"
            backing = "file"
            "#,
        )
        .unwrap();
        let root = unique_dir("mem-file-rule");
        let mut ws = Workspace::new(&root, manifest, true).unwrap();
        std::fs::write(root.join("docs/new.bin"), b"later").unwrap();
        std::fs::write(root.join("state/ram.bin"), b"not a seed: created after startup").unwrap();
        let added = ws.refresh_disk().unwrap();
        assert_eq!(added, vec!["docs/new.bin".to_string()]);
        assert!(ws.get_mut("docs/new.bin").unwrap().backing.on_disk(), "file-ruled → file backing");
        assert!(ws.get_mut("state/ram.bin").is_none(), "memory-backed paths only seed at startup");
        std::fs::remove_dir_all(&root).ok();
    }

    /// Under `--memory` with no `backing = "file"` rule, a rescan has nothing
    /// to pick up, so it doesn't walk the tree at all (an unreadable directory
    /// would fail a walk).
    #[cfg(unix)]
    #[test]
    fn memory_mode_without_a_file_rule_skips_the_rescan_walk() {
        use std::os::unix::fs::PermissionsExt;
        let root = unique_dir("mem-no-file-rule");
        let mut ws = Workspace::new(&root, Manifest::default(), true).unwrap();
        std::fs::write(root.join("docs/new.bin"), b"later").unwrap();
        let locked = root.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let rescan = ws.refresh_disk();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(rescan.unwrap(), Vec::<String>::new());
        std::fs::remove_dir_all(&root).ok();
    }

    /// A manifest `image` glob gets a real adapter; an undecodable file is held (and skipped by
    /// the strategy's `observe`), never a panic.
    #[test]
    fn image_resources_are_created_not_skipped() {
        let root = unique_dir("image");
        std::fs::write(root.join("photo.png"), b"x").unwrap();
        let manifest = Manifest::parse(
            r#"
            default = "rsync-file"
            [[rule]]
            glob = "*.png"
            algo = "image"
            "#,
        )
        .unwrap();
        let mut ws = Workspace::new(&root, manifest, false).unwrap();
        let res = ws.get_mut("photo.png").expect("image resource created");
        assert_eq!(res.kind, Kind::Image);
        assert!(!res.strategy.observe(b"x"), "an undecodable file changes nothing");
        std::fs::remove_dir_all(&root).ok();
    }

    /// A manifest `wal-db` glob now gets a real adapter — including on an
    /// empty/new file (empty log → empty replica, no panic).
    #[test]
    fn wal_db_resources_are_created_not_skipped() {
        let root = unique_dir("wal");
        std::fs::write(root.join("state/save.db"), b"").unwrap();
        let manifest = Manifest::parse(
            r#"
            default = "rsync-file"
            [[rule]]
            glob = "state/**"
            algo = "wal-db"
            "#,
        )
        .unwrap();
        let mut ws = Workspace::new(&root, manifest, false).unwrap();
        let res = ws.get_mut("state/save.db").expect("wal-db resource created");
        assert_eq!(res.kind, Kind::WalDb);
        assert!(!res.strategy.observe(b""), "empty file is an empty replica");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn push_seen_caps_and_moves_to_end() {
        let mut seen = Vec::new();
        for i in 0..10u8 {
            push_seen(&mut seen, [i; 32]);
        }
        assert_eq!(seen.len(), 8);
        assert_eq!(seen.first(), Some(&[2u8; 32]));
        assert_eq!(seen.last(), Some(&[9u8; 32]));
        push_seen(&mut seen, [4u8; 32]);
        assert_eq!(seen.len(), 8);
        assert_eq!(seen.last(), Some(&[4u8; 32]));
    }

    #[test]
    fn discovered_path_is_not_locally_deleted() {
        let root = unique_dir("peer-only");
        let mut ws = Workspace::new(&root, Manifest::default(), false).unwrap();
        let res = ws.ensure("peer.bin").unwrap();
        assert!(res.seen.is_empty());
        assert!(!res.locally_deleted());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn local_delete_then_recreate_supersedes() {
        let root = unique_dir("del-recreate");
        std::fs::write(root.join("a.bin"), b"hi").unwrap();
        let mut ws = Workspace::new(&root, Manifest::default(), false).unwrap();
        ws.get_mut("a.bin").unwrap().note_state();

        std::fs::remove_file(root.join("a.bin")).unwrap();
        assert!(ws.get_mut("a.bin").unwrap().locally_deleted());

        let t = ws.record_local_delete("a.bin").expect("tombstoned");
        assert!(!ws.paths().contains(&"a.bin".to_string()));
        assert!(ws.is_tombstoned("a.bin"));
        assert!(ws.ensure("a.bin").is_none());

        std::fs::write(root.join("a.bin"), b"back again").unwrap();
        let added = ws.refresh_disk().unwrap();
        assert!(added.contains(&"a.bin".to_string()));
        assert!(!ws.is_tombstoned("a.bin"));
        assert_eq!(ws.get_mut("a.bin").unwrap().superseded, t.ids);

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn apply_remote_delete_removes_file_and_adopts_id() {
        let root = unique_dir("remote-del");
        std::fs::write(root.join("b.bin"), b"hi").unwrap();
        let mut ws = Workspace::new(&root, Manifest::default(), false).unwrap();
        ws.get_mut("b.bin").unwrap().note_state();
        let original_fp = ws.get_mut("b.bin").unwrap().seen.clone();

        ws.apply_remote_delete("b.bin", &[42], &[[9u8; 32]]).unwrap();
        assert!(!root.join("b.bin").exists());
        let t = ws.tombstone("b.bin").unwrap();
        assert_eq!(t.ids, vec![42]);
        assert_eq!(t.seen.last(), Some(&[9u8; 32]));
        for h in &original_fp {
            assert!(t.seen.contains(h));
        }

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn resurrect_restores_a_live_resource() {
        let root = unique_dir("resurrect");
        std::fs::write(root.join("c.bin"), b"hi").unwrap();
        let mut ws = Workspace::new(&root, Manifest::default(), false).unwrap();
        ws.get_mut("c.bin").unwrap().note_state();
        std::fs::remove_file(root.join("c.bin")).unwrap();
        ws.record_local_delete("c.bin").unwrap();

        let mut s = ws.fresh_strategy("c.bin").unwrap();
        s.observe(b"back");
        ws.resurrect("c.bin", s, b"back");

        assert_eq!(std::fs::read(root.join("c.bin")).unwrap(), b"back");
        assert!(!ws.is_tombstoned("c.bin"));
        assert!(!ws.get_mut("c.bin").unwrap().seen.is_empty());

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn index_round_trip_restores_seen_and_tombstones() {
        let root = unique_dir("index-round-trip");
        std::fs::write(root.join("a.bin"), b"hi").unwrap();
        std::fs::write(root.join("b.bin"), b"bye").unwrap();
        let mut ws = Workspace::new(&root, Manifest::default(), false).unwrap();
        ws.get_mut("a.bin").unwrap().note_state();
        ws.get_mut("b.bin").unwrap().note_state();
        let a_seen_before = ws.get_mut("a.bin").unwrap().seen.clone();

        std::fs::remove_file(root.join("b.bin")).unwrap();
        let t = ws.record_local_delete("b.bin").unwrap();
        ws.save_index_if_dirty();
        drop(ws);

        let ws = Workspace::new(&root, Manifest::default(), false).unwrap();
        assert_eq!(ws.tombstone("b.bin").unwrap().ids, t.ids);
        let mut ws = ws;
        assert_eq!(ws.get_mut("a.bin").unwrap().seen, a_seen_before);

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn file_deleted_while_offline_becomes_a_tombstone() {
        let root = unique_dir("offline-delete");
        std::fs::write(root.join("c.bin"), b"hi").unwrap();
        let mut ws = Workspace::new(&root, Manifest::default(), false).unwrap();
        ws.get_mut("c.bin").unwrap().note_state();
        let seen_before = ws.get_mut("c.bin").unwrap().seen.clone();
        ws.save_index_if_dirty();
        drop(ws);

        std::fs::remove_file(root.join("c.bin")).unwrap();
        let ws = Workspace::new(&root, Manifest::default(), false).unwrap();
        assert!(ws.is_tombstoned("c.bin"));
        assert_eq!(ws.tombstone("c.bin").unwrap().seen, seen_before);

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn file_recreated_while_offline_supersedes_its_tombstone() {
        let root = unique_dir("offline-recreate");
        std::fs::write(root.join("d.bin"), b"hi").unwrap();
        let mut ws = Workspace::new(&root, Manifest::default(), false).unwrap();
        ws.get_mut("d.bin").unwrap().note_state();
        std::fs::remove_file(root.join("d.bin")).unwrap();
        let t = ws.record_local_delete("d.bin").unwrap();
        ws.save_index_if_dirty();
        drop(ws);

        std::fs::write(root.join("d.bin"), b"hi again").unwrap();
        let mut ws = Workspace::new(&root, Manifest::default(), false).unwrap();
        assert!(ws.paths().contains(&"d.bin".to_string()));
        assert!(!ws.is_tombstoned("d.bin"));
        assert_eq!(ws.get_mut("d.bin").unwrap().superseded, t.ids);

        std::fs::remove_dir_all(&root).ok();
    }

    /// A tombstone remembers what the deleted resource had superseded
    /// (`prior`), persists it, and a re-creation supersedes `prior` ∪ `ids`.
    #[test]
    fn tombstone_prior_persists_and_feeds_recreation() {
        let root = unique_dir("tombstone-prior");
        std::fs::write(root.join("p.bin"), b"x").unwrap();
        let mut ws = Workspace::new(&root, Manifest::default(), false).unwrap();
        let res = ws.get_mut("p.bin").unwrap();
        res.superseded = vec![5];
        res.note_state();
        std::fs::remove_file(root.join("p.bin")).unwrap();
        let t = ws.record_local_delete("p.bin").unwrap();
        assert_eq!(t.prior, vec![5]);
        ws.save_index_if_dirty();
        drop(ws);

        let mut ws = Workspace::new(&root, Manifest::default(), false).unwrap();
        assert_eq!(ws.tombstone("p.bin").unwrap().prior, vec![5]);
        std::fs::write(root.join("p.bin"), b"x").unwrap();
        ws.refresh_disk().unwrap();
        assert_eq!(ws.get_mut("p.bin").unwrap().superseded, vec![5, t.ids[0]]);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn corrupt_index_is_ignored() {
        let root = unique_dir("corrupt-index");
        std::fs::write(root.join(INDEX_FILE), b"junk").unwrap();
        let ws = Workspace::new(&root, Manifest::default(), false).unwrap();
        assert!(ws.tombstone_paths().is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn index_file_is_never_a_resource() {
        let root = unique_dir("index-not-a-resource");
        std::fs::write(root.join("e.bin"), b"hi").unwrap();
        let mut ws = Workspace::new(&root, Manifest::default(), false).unwrap();
        ws.get_mut("e.bin").unwrap().note_state();
        ws.save_index_if_dirty();
        let added = ws.refresh_disk().unwrap();
        assert!(!added.iter().any(|p| p.starts_with('.')));
        assert!(!ws.paths().contains(&INDEX_FILE.to_string()));
        std::fs::remove_dir_all(&root).ok();
    }

    /// If the file can't be removed (here: its directory is read-only), a
    /// peer's delete must leave the resource live and record no tombstone —
    /// otherwise the next scan would see the still-present file as a
    /// re-creation and resurrect it everywhere.
    #[cfg(unix)]
    #[test]
    fn failed_remote_delete_keeps_the_resource() {
        use std::os::unix::fs::PermissionsExt;
        let root = unique_dir("remote-delete-fails");
        let ro = root.join("ro");
        std::fs::create_dir_all(&ro).unwrap();
        std::fs::write(ro.join("g.bin"), b"keep me").unwrap();
        let mut ws = Workspace::new(&root, Manifest::default(), false).unwrap();
        ws.get_mut("ro/g.bin").unwrap().note_state();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        let r = ws.apply_remote_delete("ro/g.bin", &[7], &[]);
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(r.is_err());
        assert!(ro.join("g.bin").is_file());
        assert!(ws.paths().contains(&"ro/g.bin".to_string()));
        assert!(!ws.is_tombstoned("ro/g.bin"));
        std::fs::remove_dir_all(&root).ok();
    }

    /// A failed save must not clear the dirty flag (the tombstone would then
    /// never be persisted) nor leave its tmp file behind; the next save retries.
    #[test]
    fn failed_index_save_stays_dirty_and_retries() {
        let root = unique_dir("index-retry");
        std::fs::write(root.join("f.bin"), b"x").unwrap();
        let mut ws = Workspace::new(&root, Manifest::default(), false).unwrap();
        ws.get_mut("f.bin").unwrap().note_state();
        std::fs::remove_file(root.join("f.bin")).unwrap();
        let t = ws.record_local_delete("f.bin").unwrap();
        // A non-empty directory where the index goes makes the rename fail.
        std::fs::create_dir_all(root.join(INDEX_FILE).join("blocker")).unwrap();
        ws.save_index_if_dirty();
        let leftovers: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "tmp file left behind");
        std::fs::remove_dir_all(root.join(INDEX_FILE)).unwrap();
        ws.save_index_if_dirty(); // still dirty → retried
        drop(ws);
        let ws = Workspace::new(&root, Manifest::default(), false).unwrap();
        assert_eq!(ws.tombstone("f.bin").map(|x| x.ids.clone()), Some(t.ids));
        std::fs::remove_dir_all(&root).ok();
    }
}
