use std::collections::BTreeSet;

use crate::file_types::binary::image::TileImage;
use crate::file_types::record::{self, Field, Fields};
use crate::file_types::text::EgWalkerText;
use crate::sync::recovery::{self, VisibleBase};

use super::super::blob::BlobManifest;
use super::super::paths::{
    deletable_path, fingerprint, is_image_path, is_record_path, is_text_path, is_wal_path,
    DurableKind, DurablePath, Restored,
};
use super::super::tombstone::{tree_deletion_id, PastTomb, TreeTombstone};
use super::super::wal_wire::{wal_batches, wal_capped, WAL_REPLY_MAX_BYTES};
use super::super::wire::SyncMsg;
use super::{Applied, Change, DraftResync, Syncer};

impl Syncer {
    /// The durable record for `path` (None if we hold no state for it). Call after
    /// every local change or persisted merge of `path`.
    pub fn durable(&self, path: &str) -> Option<DurablePath> {
        if is_wal_path(path) {
            return None; // the `.wal` file itself is the durable state
        }
        let superseded = self.superseded.get(path).filter(|s| !s.is_empty()).cloned();
        let past = self.past.get(path).cloned().unwrap_or_default();
        if let Some(doc) = self.docs.get(path) {
            let content = doc.content();
            let kind = if superseded.is_some() || !past.is_empty() {
                let superseded = superseded.unwrap_or_default();
                DurableKind::TextReborn { ops: doc.encode_full(), superseded, past }
            } else {
                DurableKind::Text { ops: doc.encode_full() }
            };
            return Some(DurablePath {
                path: path.to_string(),
                kind,
                disk: *blake3::hash(content.as_bytes()).as_bytes(),
            });
        }
        if let Some((version, manifest)) = self.blob_manifests.get(path) {
            let kind = match superseded {
                Some(superseded) => DurableKind::LwwReborn { version: *version, superseded },
                None => DurableKind::Lww { version: *version },
            };
            return Some(DurablePath {
                path: path.to_string(),
                kind,
                disk: manifest.file_hash,
            });
        }
        if let Some((version, bytes)) = self.lww.get(path) {
            let kind = match superseded {
                Some(superseded) => DurableKind::LwwReborn { version: *version, superseded },
                None => DurableKind::Lww { version: *version },
            };
            return Some(DurablePath {
                path: path.to_string(),
                kind,
                disk: *blake3::hash(bytes).as_bytes(),
            });
        }
        if let Some(img) = self.images.get(path) {
            return Some(DurablePath {
                path: path.to_string(),
                kind: DurableKind::Image { state: img.encode_state(), superseded: superseded.unwrap_or_default() },
                disk: *blake3::hash(&img.materialize()).as_bytes(),
            });
        }
        if let Some(r) = self.records.get(path) {
            let fields = record::to_vec(r);
            let kind = match superseded {
                Some(superseded) => DurableKind::RecordReborn { fields, superseded },
                None => DurableKind::Record { fields },
            };
            return Some(DurablePath { path: path.to_string(), kind, disk: fingerprint(&record::materialize(r)) });
        }
        if let Some(tomb) = self.tombs.get(path) {
            let ops = match (&tomb.img, &tomb.doc) {
                (Some(img), _) => img.encode_state(),
                (None, Some(d)) => d.encode_full(),
                (None, None) => Vec::new(),
            };
            return Some(DurablePath {
                path: path.to_string(),
                kind: DurableKind::Deleted { tomb: tomb.t.clone(), ops, past },
                disk: [0; 32],
            });
        }
        // Standalone Restore leaves only the overruled IDs and earlier-round history.
        if let Some(superseded) = superseded.filter(|_| is_text_path(path)) {
            return Some(DurablePath {
                path: path.into(),
                kind: DurableKind::TextReborn { ops: Vec::new(), superseded, past },
                disk: [0; 32],
            });
        }
        None
    }

    /// Every path's durable record (`docs`, `lww`, `records`, `images`, `tombs`, and
    /// standalone superseded markers), sorted by path. `.wal` paths return `None` from
    /// [`Self::durable`] and are materialized as files instead.
    pub fn all_durable(&self) -> Vec<DurablePath> {
        let mut paths: BTreeSet<&str> = BTreeSet::new();
        for p in self
            .docs
            .keys()
            .chain(self.wals.keys())
            .chain(self.lww.keys())
            .chain(self.blob_manifests.keys())
            .chain(self.records.keys())
            .chain(self.images.keys())
            .chain(self.tombs.keys())
            .chain(self.superseded.keys())
        {
            paths.insert(p.as_str());
        }
        paths.into_iter().filter_map(|p| self.durable(p)).collect()
    }


    /// Install one validated committed text record without diffing tree bytes. Neither an
    /// unreadable record nor a record from an unfinished journal may be installed by the driver.
    pub fn import_committed_text(&mut self, record: &DurablePath) -> Result<(), &'static str> {
        let doc = recovery::record_history(record, &self.agent)?;
        let path = &record.path;
        let committed = self.durable(path);
        if committed.as_ref() == Some(record) {
            return Ok(());
        }
        // An admitted Delete can add IDs/tips to the same active tomb without
        // changing its history. Like remote_delete, don't reset the resync budget.
        if let (
            Some(DurableKind::Deleted { tomb: old, ops: kept, past: earlier }),
            DurableKind::Deleted { tomb, ops, past },
        ) = (committed.as_ref().map(|p| &p.kind), &record.kind)
        {
            if old.prior == tomb.prior
                && old.origin.as_ref().is_none_or(|origin| tomb.origin.as_ref() == Some(origin))
                && kept == ops
                && earlier == past
            {
                self.tombs.get_mut(path).expect("committed tomb").t = tomb.clone();
                self.generation += 1;
                return Ok(());
            }
        }
        // When live text overrules a Delete, only its deletion metadata changes. Importing
        // that update must not restart the retry budget for the same unmergeable deltas.
        let same_live_text = committed.as_ref().is_some_and(|current| {
            current.disk == record.disk
                && matches!((&current.kind, &record.kind),
                    (DurableKind::Text { ops: old } | DurableKind::TextReborn { ops: old, .. },
                     DurableKind::Text { ops: new } | DurableKind::TextReborn { ops: new, .. })
                    if !old.is_empty() && old == new)
        });
        let retry = same_live_text
            .then(|| DraftResync { pending: self.resync.get(path).copied(), parked: self.parked.contains(path) });
        self.drop_live(path);
        if let Some(DraftResync { pending, parked }) = retry {
            if let Some(pending) = pending {
                self.resync.insert(path.clone(), pending);
            }
            if parked {
                self.parked.insert(path.clone());
            }
        }
        self.records.remove(path);
        self.tombs.remove(path);
        self.superseded.remove(path);
        self.past.remove(path);
        match &record.kind {
            DurableKind::Text { .. } => {
                self.install_text_live(path, doc.expect("checked text history"), Vec::new(), Vec::new())
            }
            DurableKind::TextReborn { superseded, past, .. } => {
                self.install_text_reborn(path, doc, superseded.clone(), past.clone());
            }
            DurableKind::Deleted { tomb, past, .. } => self.install_text_tomb(path, tomb.clone(), doc, past.clone()),
            _ => unreachable!("checked text record kind"),
        }
        self.generation += 1;
        Ok(())
    }

    fn install_text_live(&mut self, path: &str, doc: EgWalkerText, superseded: Vec<u64>, past: Vec<PastTomb>) {
        self.install_text_reborn(path, Some(doc), superseded, past);
    }

    fn install_text_reborn(
        &mut self, path: &str, doc: Option<EgWalkerText>, superseded: Vec<u64>, past: Vec<PastTomb>,
    ) {
        if !superseded.is_empty() {
            self.superseded.insert(path.into(), superseded);
        }
        if !past.is_empty() {
            self.past.insert(path.into(), past);
        }
        if let Some(doc) = doc {
            self.docs.insert(path.into(), doc);
        }
    }

    fn install_text_tomb(&mut self, path: &str, tomb: TreeTombstone, doc: Option<EgWalkerText>, past: Vec<PastTomb>) {
        if !past.is_empty() {
            self.past.insert(path.into(), past);
        }
        self.bury(path, tomb, doc);
    }

    /// The record's projected base, not an observation of the file. Only use it once checked
    /// storage establishes that this record is what was installed; inspect the disk separately.
    pub fn committed_text_base(&self, path: &str) -> VisibleBase {
        match self.docs.get(path).and_then(recovery::portable_origin) {
            Some(origin) => {
                let d = &self.docs[path];
                VisibleBase::Present { origin, frontier: d.portable_frontier(&d.version()) }
            }
            None => VisibleBase::Missing,
        }
    }

    /// Materialize and frame a current path afresh. A native WAL retry must use its existing
    /// read/observe/merge writer before using any resulting frames; nothing here queues bytes.
    pub fn current_path_write(&self, path: &str) -> Applied {
        let bytes = if self.tombs.contains_key(path) {
            None
        } else if let Some(doc) = self.docs.get(path) {
            Some(doc.content().into_bytes())
        } else if let Some(row) = self.records.get(path) {
            Some(record::materialize(row))
        } else if let Some(img) = self.images.get(path) {
            Some(img.materialize())
        } else if let Some((_, bytes)) = self.lww.get(path) {
            Some(bytes.clone())
        } else if let Some(text) = self.wal_text(path) {
            Some(text.into_bytes())
        } else {
            return Applied::default();
        };
        let change = Some(match bytes {
            Some(bytes) => Change::Write { path: path.into(), bytes },
            None => Change::Remove { path: path.into() },
        });
        Applied { change, replies: self.current_path_reply(path), save: (!is_wal_path(path)).then(|| path.into()) }
    }

    /// Fresh full path state, including a Restore before a recreated doc's full state.
    /// In the recovery drivers this also answers Resync, including a dropped Restore.
    pub fn current_path_reply(&self, path: &str) -> Vec<SyncMsg> {
        if self.tombs.contains_key(path) {
            return vec![self.tomb_msg(path)];
        }
        if let Some(wal) = self.wals.get(path) {
            let mut budget = WAL_REPLY_MAX_BYTES;
            return wal_batches(path, wal_capped(wal.frames(), &mut budget));
        }
        let mut full = self.full_msgs(path);
        if !full.is_empty() {
            if let Some(ids) = self.superseded.get(path).filter(|ids| !ids.is_empty()) {
                full.insert(0, SyncMsg::Restore { path: path.into(), ids: ids.clone() });
            }
        }
        full
    }

    /// Restore `rec` given the file's current bytes (`None` if it is gone — an offline delete).
    /// Call BEFORE any apply/local_* for that path (drivers restore before the session starts).
    /// New local ops are authored under THIS syncer's agent; the record's ops (and so the origin)
    /// are kept as history. `peer_vv` is untouched. A missing file for a live record tombstones it
    /// (the id matches what a live `local_delete` would have produced); a `Deleted` record is never
    /// resurrected by a restore — only a file reappearing next to it counts as a re-creation.
    pub fn restore(&mut self, rec: DurablePath, file: Option<&[u8]>, now: u64) -> Restored {
        if is_wal_path(&rec.path) {
            return Restored::Unusable; // `.wal` files carry their own state: drop old-era records
        }
        if !deletable_path(&rec.path)
            || self.docs.contains_key(&rec.path)
            || self.lww.contains_key(&rec.path)
            || self.blob_manifests.contains_key(&rec.path)
            || self.images.contains_key(&rec.path)
            || self.records.contains_key(&rec.path)
            || self.tombs.contains_key(&rec.path)
        {
            return Restored::Unusable;
        }
        if matches!(&rec.kind, DurableKind::TextReborn { ops, .. } if ops.is_empty()) {
            if self.import_committed_text(&rec).is_err() {
                return Restored::Unusable;
            }
            // Missing is the committed projection, not an offline deletion. If a local file
            // was created since, retain the overruled IDs as it starts an ordinary text doc.
            return file.filter(|bytes| !bytes.is_empty())
                .and_then(|bytes| self.local_text(&rec.path, &String::from_utf8_lossy(bytes)))
                .map_or(Restored::Clean, Restored::Changed);
        }
        match rec.kind {
            DurableKind::Text { ops } => self.restore_text(rec.path, ops, Vec::new(), Vec::new(), rec.disk, file),
            DurableKind::TextReborn { ops, superseded, past } => {
                self.restore_text(rec.path, ops, superseded, past, rec.disk, file)
            }
            DurableKind::Lww { version } => self.restore_lww(rec.path, version, Vec::new(), rec.disk, file, now),
            DurableKind::LwwReborn { version, superseded } => {
                self.restore_lww(rec.path, version, superseded, rec.disk, file, now)
            }
            DurableKind::Image { state, superseded } => self.restore_image(rec.path, state, superseded, rec.disk, file),
            DurableKind::Record { fields } => self.restore_record(rec.path, fields, Vec::new(), rec.disk, file, now),
            DurableKind::RecordReborn { fields, superseded } => {
                self.restore_record(rec.path, fields, superseded, rec.disk, file, now)
            }
            DurableKind::Deleted { tomb, ops, past } => {
                if is_image_path(&rec.path) {
                    if !past.is_empty() { self.past.insert(rec.path.clone(), past); }
                    let img = if ops.is_empty() { None } else { TileImage::decode_state(&ops) };
                    self.bury_image(&rec.path, tomb, img);
                } else {
                    let doc = if ops.is_empty() {
                        None
                    } else {
                        let mut d = EgWalkerText::new(&self.agent);
                        (d.merge(&ops) && d.origin().is_some()).then_some(d)
                    };
                    self.install_text_tomb(&rec.path, tomb, doc, past);
                }
                let Some(file) = file else {
                    self.generation += 1;
                    return Restored::Clean;
                };
                let msg = if is_text_path(&rec.path) {
                    self.local_text(&rec.path, &String::from_utf8_lossy(file))
                } else if is_image_path(&rec.path) {
                    self.local_image(&rec.path, file)
                } else {
                    Some(self.local_lww(&rec.path, file.to_vec(), now))
                };
                match msg {
                    Some(m) => Restored::Changed(m),
                    None => Restored::Clean,
                }
            }
        }
    }
    /// Restore a previously-synced durable record without authoring offline local edits or
    /// tombstones. Used when seeding non-allow-listed paths on a sink peer so already-synced
    /// state survives restart without ever advancing local versions ahead of peers.
    ///
    /// Returns `true` when the record was restored cleanly into the syncer.
    pub fn restore_readonly(&mut self, rec: DurablePath, file: Option<&[u8]>) -> bool {
        if is_wal_path(&rec.path)
            || !deletable_path(&rec.path)
            || self.docs.contains_key(&rec.path)
            || self.lww.contains_key(&rec.path)
            || self.blob_manifests.contains_key(&rec.path)
            || self.images.contains_key(&rec.path)
            || self.records.contains_key(&rec.path)
            || self.tombs.contains_key(&rec.path)
        {
            return false;
        }
        match rec.kind {
            DurableKind::Text { .. } | DurableKind::TextReborn { .. } => {
                self.import_committed_text(&rec).is_ok()
            }
            DurableKind::Lww { version } => {
                let Some(bytes) = file else { return false };
                if is_text_path(&rec.path) || is_image_path(&rec.path) || is_record_path(&rec.path)
                    || *blake3::hash(bytes).as_bytes() != rec.disk
                {
                    return false;
                }
                self.lww.insert(rec.path, (version, bytes.to_vec()));
                self.generation += 1;
                true
            }
            DurableKind::LwwReborn { version, superseded } => {
                let Some(bytes) = file else { return false };
                if is_text_path(&rec.path) || is_image_path(&rec.path) || is_record_path(&rec.path)
                    || *blake3::hash(bytes).as_bytes() != rec.disk
                {
                    return false;
                }
                if !superseded.is_empty() {
                    self.superseded.insert(rec.path.clone(), superseded);
                }
                self.lww.insert(rec.path, (version, bytes.to_vec()));
                self.generation += 1;
                true
            }
            DurableKind::Image { state, superseded } => {
                if !is_image_path(&rec.path) {
                    return false;
                }
                let Some(img) = TileImage::decode_state(&state) else {
                    return false;
                };
                if !superseded.is_empty() {
                    self.superseded.insert(rec.path.clone(), superseded);
                }
                self.images.insert(rec.path, img);
                self.generation += 1;
                true
            }
            DurableKind::Record { fields } => {
                if !is_record_path(&rec.path) {
                    return false;
                }
                let mut r = Fields::new();
                record::merge(&mut r, fields);
                self.records.insert(rec.path, r);
                self.generation += 1;
                true
            }
            DurableKind::RecordReborn { fields, superseded } => {
                if !is_record_path(&rec.path) {
                    return false;
                }
                let mut r = Fields::new();
                record::merge(&mut r, fields);
                if !superseded.is_empty() {
                    self.superseded.insert(rec.path.clone(), superseded);
                }
                self.records.insert(rec.path, r);
                self.generation += 1;
                true
            }
            DurableKind::Deleted { tomb, ops, past } => {
                if is_image_path(&rec.path) {
                    if !past.is_empty() {
                        self.past.insert(rec.path.clone(), past);
                    }
                    let img = if ops.is_empty() { None } else { TileImage::decode_state(&ops) };
                    self.bury_image(&rec.path, tomb, img);
                } else {
                    let doc = if ops.is_empty() {
                        None
                    } else {
                        let mut d = EgWalkerText::new(&self.agent);
                        (d.merge(&ops) && d.origin().is_some()).then_some(d)
                    };
                    self.install_text_tomb(&rec.path, tomb, doc, past);
                }
                self.generation += 1;
                true
            }
        }
    }

    /// Restore a previously-synced large-file `BlobManifest` from disk without loading the file
    /// into RAM. Used by native `TreePeer::prime` when an on-disk file exceeds
    /// `large_file_threshold` and matches its persisted `DurablePath` hash.
    pub fn restore_blob_manifest(
        &mut self,
        path: &str,
        version: u64,
        superseded: Vec<u64>,
        manifest: BlobManifest,
    ) -> bool {
        if manifest.validate().is_err()
            || !deletable_path(path)
            || is_text_path(path)
            || is_wal_path(path)
            || is_record_path(path)
            || is_image_path(path)
            || self.docs.contains_key(path)
            || self.lww.contains_key(path)
            || self.blob_manifests.contains_key(path)
            || self.images.contains_key(path)
            || self.records.contains_key(path)
            || self.tombs.contains_key(path)
        {
            return false;
        }
        if !superseded.is_empty() {
            self.superseded.insert(path.to_string(), superseded);
        }
        self.blob_manifests.insert(path.to_string(), (version, manifest));
        self.generation += 1;
        true
    }

    /// A restored `Text`/`TextReborn` record: rebuild the document from `ops`, then reconcile it
    /// with `file`. No file means the path was deleted while we were down: the document is
    /// installed and immediately tombstoned, as a live `local_delete` would.
    fn restore_text(
        &mut self,
        path: String,
        ops: Vec<u8>,
        superseded: Vec<u64>,
        past: Vec<PastTomb>,
        disk: [u8; 32],
        file: Option<&[u8]>,
    ) -> Restored {
        if !is_text_path(&path) {
            return Restored::Unusable;
        }
        let mut doc = EgWalkerText::new(&self.agent);
        if !doc.merge(&ops) || doc.origin().is_none() {
            return Restored::Unusable;
        }
        self.install_text_live(&path, doc, superseded, past);
        let Some(file) = file else {
            return match self.local_delete(&path) {
                Some(m) => Restored::Deleted(m),
                None => Restored::Unusable,
            };
        };
        if *blake3::hash(file).as_bytes() == disk {
            self.generation += 1;
            return Restored::Clean;
        }
        match self.local_text(&path, &String::from_utf8_lossy(file)) {
            Some(m) => Restored::Changed(m),
            None => Restored::Clean,
        }
    }

    /// A restored `Lww`/`LwwReborn` record: reconcile the cached version with `file`. No file means
    /// the path was deleted while we were down: bury a tombstone directly (there's no live entry to
    /// route through `local_delete`), with the same id a live delete would have produced.
    fn restore_lww(
        &mut self,
        path: String,
        version: u64,
        superseded: Vec<u64>,
        disk: [u8; 32],
        file: Option<&[u8]>,
        now: u64,
    ) -> Restored {
        // An image path's v6 `Lww` record is dropped (the file is treated as new); a record path's
        // `Lww` record isn't a row's state.
        if is_text_path(&path) || is_image_path(&path) || is_record_path(&path) {
            return Restored::Unusable;
        }
        let Some(file) = file else {
            let ids = vec![tree_deletion_id(&path, &disk, &superseded)];
            let t = TreeTombstone { ids, seen: vec![disk], origin: None, vv: Vec::new(), version, prior: superseded };
            self.bury(&path, t, None);
            self.generation += 1;
            return Restored::Deleted(self.tomb_msg(&path));
        };
        if !superseded.is_empty() {
            self.superseded.insert(path.clone(), superseded);
        }
        if *blake3::hash(file).as_bytes() == disk {
            self.lww.insert(path, (version, file.to_vec()));
            self.generation += 1;
            return Restored::Clean;
        }
        self.lww.insert(path.clone(), (version, Vec::new()));
        Restored::Changed(self.local_lww(&path, file.to_vec(), now))
    }

    /// A restored `Image` record: rebuild the tile image from `state`, then reconcile it with
    /// `file`. No file means the path was deleted while we were down (tombstoned as a live
    /// `local_delete` would). A file whose pixels match (even if its bytes don't — the record's
    /// `disk` is the canonical re-encode) is `Clean`.
    fn restore_image(
        &mut self,
        path: String,
        state: Vec<u8>,
        superseded: Vec<u64>,
        disk: [u8; 32],
        file: Option<&[u8]>,
    ) -> Restored {
        if !is_image_path(&path) {
            return Restored::Unusable;
        }
        let Some(img) = TileImage::decode_state(&state) else {
            return Restored::Unusable;
        };
        if !superseded.is_empty() {
            self.superseded.insert(path.clone(), superseded);
        }
        let complete = img.is_complete();
        self.images.insert(path.clone(), img);
        let Some(file) = file else {
            if !complete {
                // Never written: its tiles were still arriving (a chunked catch-up). Not an
                // offline delete — keep waiting for the rest.
                self.generation += 1;
                return Restored::Clean;
            }
            return match self.local_delete(&path) {
                Some(m) => Restored::Deleted(m),
                None => Restored::Unusable,
            };
        };
        if *blake3::hash(file).as_bytes() == disk {
            self.generation += 1;
            return Restored::Clean;
        }
        match self.local_image(&path, file) {
            Some(m) => Restored::Changed(m),
            None => {
                self.generation += 1;
                Restored::Clean
            }
        }
    }

    /// A restored `Record`/`RecordReborn` record: rebuild the row's fields, then reconcile them with
    /// `file` — the same values in any formatting are clean; changed values become a local write
    /// (only those fields get new stamps). No file means the row was deleted while we were down:
    /// bury a tombstone with the id a live `local_delete` would have produced.
    fn restore_record(
        &mut self,
        path: String,
        fields: Vec<(String, Field)>,
        superseded: Vec<u64>,
        disk: [u8; 32],
        file: Option<&[u8]>,
        now: u64,
    ) -> Restored {
        if !is_record_path(&path) {
            return Restored::Unusable;
        }
        let mut r = Fields::new();
        record::merge(&mut r, fields);
        let Some(file) = file else {
            let ids = vec![tree_deletion_id(&path, &disk, &superseded)];
            let version = record::max_version(&r);
            let t = TreeTombstone { ids, seen: vec![disk], origin: None, vv: Vec::new(), version, prior: superseded };
            self.bury(&path, t, None);
            self.generation += 1;
            return Restored::Deleted(self.tomb_msg(&path));
        };
        if !superseded.is_empty() {
            self.superseded.insert(path.clone(), superseded);
        }
        if record::parse(file) == record::live(&r) {
            self.records.insert(path, r);
            self.generation += 1;
            return Restored::Clean;
        }
        self.records.insert(path.clone(), r);
        Restored::Changed(self.local_lww(&path, file.to_vec(), now))
    }

}
