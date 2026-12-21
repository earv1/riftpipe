use crate::file_types::binary::image::{ImageSv, TileImage};
use crate::file_types::record::{self, Field, Fields};
use crate::file_types::text::EgWalkerText;

use super::super::blob::BlobManifest;
use super::super::paths::{deletable_path, fingerprint, is_record_path, is_wal_path};
use super::super::tombstone::{
    delete_msg, hash16_of, push_absent, seen_by, tree_deletion_id, union_tips, PastTomb, Tomb,
    TreeTombstone, TREE_DELETION_IDS_CAP, TREE_PAST_CAP, TREE_SEEN_CAP, TREE_SUPERSEDED_CAP,
    TREE_VV_CAP,
};
use super::super::wire::{Origin, SyncMsg, Vv};
use super::{Applied, Change, Syncer};

impl Syncer {
    /// Record a local delete (the file is gone): tombstone `path` and return the `Delete` to send.
    /// `None` for a dot/escaping path or one we hold nothing for. An already-tombstoned path
    /// returns its current `Delete` (idempotent).
    pub fn local_delete(&mut self, path: &str) -> Option<SyncMsg> {
        if is_wal_path(path) {
            return None; // append-only: a log is never tombstoned
        }
        if !deletable_path(path) {
            return None;
        }
        if self.tombs.contains_key(path) {
            return Some(self.tomb_msg(path));
        }
        if !self.docs.contains_key(path)
            && !self.lww.contains_key(path)
            && !self.blob_manifests.contains_key(path)
            && !self.images.contains_key(path)
            && !self.records.contains_key(path)
        {
            return None;
        }
        let prior = self.superseded.remove(path).unwrap_or_default();
        // A record path never has text, LWW or image state: its row's tombstone is `origin: None`,
        // `vv: []`, `version` = the max field version.
        let (fp, origin, vv, version, doc, img) = if let Some(r) = self.records.remove(path) {
            (fingerprint(&record::materialize(&r)), None, Vec::new(), record::max_version(&r), None, None)
        } else if let Some((version, manifest)) = self.blob_manifests.remove(path) {
            let _ = self.drop_live(path);
            (manifest.file_hash, None, Vec::new(), version, None, None)
        } else {
            match self.drop_live(path) {
                (Some(d), _, _) => {
                    (fingerprint(d.content().as_bytes()), d.origin(), d.version_vector(), 0, Some(d), None)
                }
                (None, Some((version, bytes)), _) => (fingerprint(&bytes), None, Vec::new(), version, None, None),
                (None, None, Some(img)) => (img.fingerprint(), None, Vec::new(), img.clock(), None, Some(img)),
                (None, None, None) => unreachable!("held state checked above"),
            }
        };
        let ids = vec![tree_deletion_id(path, &fp, &prior)];
        let t = TreeTombstone { ids, seen: vec![fp], origin, vv, version, prior };
        match img {
            Some(img) => self.bury_image(path, t, Some(img)),
            None => self.bury(path, t, doc),
        }
        self.generation += 1;
        Some(self.tomb_msg(path))
    }


    pub fn is_tombstoned(&self, path: &str) -> bool {
        self.tombs.contains_key(path)
    }

    /// Every tombstoned path, sorted.
    pub fn tombstoned_paths(&self) -> Vec<String> {
        let mut v: Vec<String> = self.tombs.keys().cloned().collect();
        v.sort();
        v
    }

    /// Drop `path`'s tombstone; its id chain (`prior`, then `ids`) becomes overruled by whatever
    /// re-creates the path.
    pub(super) fn untomb(&mut self, path: &str) -> Option<Tomb> {
        let tomb = self.tombs.remove(path)?;
        let ops = tomb.doc.as_ref().map(|d| d.encode_full()).unwrap_or_default();
        self.overrule(path, &tomb.t, ops);
        self.resync.remove(path);
        self.parked.remove(path);
        Some(tomb)
    }

    /// Record that `path`'s copy overrules tombstone `t` (`ops`: the deleted doc's oplog, empty if
    /// never held): its id chain joins `superseded`, and a text tombstone joins `past`. True if
    /// anything was new.
    pub(super) fn overrule(&mut self, path: &str, t: &TreeTombstone, ops: Vec<u8>) -> bool {
        let sup = self.superseded.entry(path.to_string()).or_default();
        let mut changed = false;
        for id in t.prior.iter().chain(&t.ids) {
            changed |= push_absent(sup, *id, TREE_SUPERSEDED_CAP);
        }
        if t.origin.is_some() {
            let past = PastTomb { tomb: t.clone(), ops };
            changed |= push_absent(self.past.entry(path.to_string()).or_default(), past, TREE_PAST_CAP);
        }
        changed
    }

    /// Forget `path`'s live state; returns the dropped text doc, LWW entry and tile image.
    // reason: internal tuple of dropped text, LWW, and tile-image state
    #[allow(clippy::type_complexity)]
    pub(super) fn drop_live(&mut self, path: &str) -> (Option<EgWalkerText>, Option<(u64, Vec<u8>)>, Option<TileImage>) {
        self.peer_vv.remove(path);
        self.resync.remove(path);
        self.parked.remove(path);
        self.blob_manifests.remove(path);
        self.pending_blobs.remove(path);
        (self.docs.remove(path), self.lww.remove(path), self.images.remove(path))
    }

    pub(super) fn bury(&mut self, path: &str, t: TreeTombstone, doc: Option<EgWalkerText>) {
        self.tombs.insert(path.to_string(), Tomb { t, doc, img: None, pending: None, pending_rounds: 0 });
    }

    pub(super) fn bury_image(&mut self, path: &str, t: TreeTombstone, img: Option<TileImage>) {
        self.tombs.insert(path.to_string(), Tomb { t, doc: None, img, pending: None, pending_rounds: 0 });
    }

    pub(super) fn superseding_restore(&self, path: &str, ids: &[u64]) -> Option<SyncMsg> {
        let superseded = self.superseded.get(path)?;
        (!ids.is_empty() && ids.iter().rev().take(TREE_DELETION_IDS_CAP).all(|id| superseded.contains(id)))
            .then(|| SyncMsg::Restore { path: path.into(), ids: superseded.clone() })
    }

    /// `path`'s `Delete`; the caller ensures `path` is tombstoned.
    pub(super) fn tomb_msg(&self, path: &str) -> SyncMsg {
        delete_msg(path, &self.tombs.get(path).expect("tomb_msg of a tombstoned path").t)
    }

    /// The `Delete` of an earlier-round text tombstone of `path` (newest first) that covers `doc`:
    /// same origin, and every op of `doc` was in that round's deleted doc (or `doc` is at that
    /// round's frontier). Its `vv` gains `doc`'s tips, so the holder's own stale check accepts
    /// it, exactly like a deleter re-asserting to a peer that is behind. Causal only (no
    /// fingerprint): a revived doc has ops past the deletion and a re-created one has a new
    /// origin, so neither is ever covered and this can't ping-pong with their `Restore`.
    pub(super) fn past_delete_covering(&self, path: &str, doc: &EgWalkerText) -> Option<SyncMsg> {
        let origin = doc.origin()?;
        let tips = doc.version_vector();
        self.past.get(path)?.iter().rev().find_map(|p| {
            if p.tomb.origin.as_ref() != Some(&origin) {
                return None;
            }
            let covered = seen_by(doc, &p.tomb.vv) || {
                let mut deleted = EgWalkerText::new(&self.agent);
                !p.ops.is_empty() && deleted.merge(&p.ops) && tips.iter().all(|(a, s)| deleted.knows(a, *s))
            };
            covered.then(|| {
                let mut t = p.tomb.clone();
                union_tips(&mut t.vv, &tips);
                delete_msg(path, &t)
            })
        })
    }

    /// Answer with `path`'s `Delete` again (no state change).
    pub(super) fn reassert(&self, path: &str) -> Applied {
        Applied { replies: vec![self.tomb_msg(path)], ..Default::default() }
    }

    /// `path`'s full self-contained live state (empty if we hold none). An image is one
    /// patch per ~1 MiB of tiles, each carrying its size.
    pub(super) fn full_msgs(&self, path: &str) -> Vec<SyncMsg> {
        if let Some(img) = self.images.get(path) {
            return img
                .full_patches()
                .into_iter()
                .map(|bytes| SyncMsg::StratDelta { path: path.to_string(), bytes })
                .collect();
        }
        self.full_msg(path).into_iter().collect()
    }

    /// `path`'s full self-contained text/LWW state, if we hold it.
    pub(super) fn full_msg(&self, path: &str) -> Option<SyncMsg> {
        if let Some(doc) = self.docs.get(path) {
            return Some(SyncMsg::TextDelta {
                path: path.to_string(),
                ops: doc.encode_full(),
                vv: doc.version_vector(),
                origin: doc.origin(),
            });
        }
        if let Some(r) = self.records.get(path) {
            return Some(SyncMsg::Record { path: path.to_string(), fields: record::to_vec(r) });
        }
        if let Some((version, manifest)) = self.blob_manifests.get(path) {
            return Some(SyncMsg::BlobManifest {
                path: path.to_string(),
                version: *version,
                manifest: manifest.clone(),
            });
        }
        let (version, bytes) = self.lww.get(path)?;
        Some(SyncMsg::Lww { path: path.to_string(), version: *version, bytes: bytes.clone() })
    }

    /// Bring a deleted text path back as `doc` (already untombed); reply with the ops the sender
    /// (at `their_vv`) lacks.
    fn revive_text(&mut self, path: String, doc: EgWalkerText, their_vv: &Vv) -> Applied {
        let reply = doc.ops_since(their_vv).map(|ops| SyncMsg::TextDelta {
            path: path.clone(),
            ops,
            vv: doc.version_vector(),
            origin: doc.origin(),
        });
        let content = doc.content().into_bytes();
        self.docs.insert(path.clone(), doc);
        self.advance_peer_vv(&path, their_vv);
        Applied {
            change: Some(Change::Write { path: path.clone(), bytes: content }),
            replies: reply.into_iter().collect(),
            save: Some(path),
        }
    }

    /// A content merge for a tombstoned path failed: re-assert the `Delete` under the same bounded
    /// budget as a live path's resync requests (so unmergeable content can't loop forever).
    fn tomb_merge_failed(&mut self, path: &str) -> Applied {
        if self.merge_failed_should_request(path) {
            self.reassert(path)
        } else {
            Applied::default()
        }
    }

    pub(super) fn remote_delete(
        &mut self,
        path: String,
        mut ids: Vec<u64>,
        mut seen: Vec<[u8; 32]>,
        origin: Origin,
        mut vv: Vv,
        version: u64,
    ) -> Applied {
        if !deletable_path(&path) || ids.is_empty() {
            return Applied::default();
        }
        // A hostile huge version can't overflow a re-creation's clock (images cap there too).
        let version = version.min(crate::file_types::binary::image::MAX_VERSION);
        if ids.len() > TREE_DELETION_IDS_CAP {
            ids.drain(..ids.len() - TREE_DELETION_IDS_CAP);
        }
        if seen.len() > TREE_SEEN_CAP {
            seen.drain(..seen.len() - TREE_SEEN_CAP);
        }
        vv.truncate(TREE_VV_CAP);

        // Already tombstoned: merge what's new; a duplicate changes (and answers) nothing.
        if let Some(tomb) = self.tombs.get_mut(&path) {
            let t = &mut tomb.t;
            let mut changed = false;
            for id in ids {
                // An id this delete's own chain already overruled (`prior`) is an older round's
                // deletion — merging it would let a stale re-creator's `Restore` cancel this one.
                if !t.prior.contains(&id) {
                    changed |= push_absent(&mut t.ids, id, TREE_DELETION_IDS_CAP);
                }
            }
            for fp in seen {
                changed |= push_absent(&mut t.seen, fp, TREE_SEEN_CAP);
            }
            if t.origin.is_none() && origin.is_some() {
                t.origin = origin;
                changed = true;
                changed |= union_tips(&mut t.vv, &vv);
            } else if t.origin == origin {
                changed |= union_tips(&mut t.vv, &vv);
            }
            if version > t.version {
                t.version = version;
                changed = true;
            }
            return Applied { save: changed.then_some(path), ..Default::default() };
        }

        // We re-created the path after ALL of these deletions: they're overruled. (Any overlap is
        // not enough — a tombstone merged with an older, already-overruled deletion still carries
        // a newer one.) Only a copy we still hold overrules anything: after a `Restore` dropped our
        // tombstone and its content never took, we hold nothing, and a content-less `Restore`
        // would cancel this delete everywhere, leaving no copy and no tombstone.
        let live = self.docs.contains_key(&path)
            || self.lww.contains_key(&path)
            || self.blob_manifests.contains_key(&path)
            || self.images.contains_key(&path)
            || self.records.contains_key(&path);
        if live {
            if let Some(restore) = self.superseding_restore(&path, &ids) {
                let mut replies = vec![restore];
                replies.extend(self.full_msgs(&path));
                return Applied { replies, ..Default::default() };
            }
        }

        // Never held (or no longer): remember the tombstone, leave the disk alone.
        if !live {
            self.pending_blobs.remove(&path);
            let prior = self.superseded.remove(&path).unwrap_or_default();
            self.bury(&path, TreeTombstone { ids, seen, origin, vv, version, prior }, None);
            return Applied { save: Some(path), ..Default::default() };
        }

        // Live: delete only if we provably hold nothing the deleter hadn't seen. An empty doc
        // (no ops, no origin) holds nothing at all.
        let stale = if let Some(d) = self.docs.get(&path) {
            d.origin().is_none()
                || (d.origin() == origin && seen_by(d, &vv))
                || seen.contains(&fingerprint(d.content().as_bytes()))
        } else if let Some(r) = self.records.get(&path) {
            record::max_version(r) <= version || seen.contains(&fingerprint(&record::materialize(r)))
        } else if let Some((mine, bytes)) = self.lww.get(&path) {
            *mine <= version || seen.contains(&fingerprint(bytes))
        } else if let Some((mine, manifest)) = self.blob_manifests.get(&path) {
            *mine <= version || seen.contains(&manifest.file_hash)
        } else {
            // An image is judged by its pixels only: its tile clock says nothing about what the
            // deleter saw (a stale holder answers with its state and the deleter re-asserts).
            let img = &self.images[&path];
            img.is_empty() || seen.contains(&img.fingerprint())
        };
        if !stale {
            // Our concurrent edit wins: answer with it. A DIFFERENT doc than the one deleted (same
            // path, other origin) overrules that deletion as a re-creation does — the deleter
            // concludes the same when our state reaches it (`text_for_tomb` → `untomb`). Remember
            // it: once our doc is deleted in turn, a returning copy of the doc deleted here must
            // meet this round's `Delete` (`past`), not pass as new content against the later
            // tombstone, which knows only our doc.
            // An image holder hears the same `Delete` re-asserted by every tombstoned peer: answer
            // each deletion once per Hello round (its state can be megabytes).
            if self.images.contains_key(&path) {
                let key = (path.clone(), hash16_of(&ids));
                if !self.image_answered.insert(key) {
                    return Applied::default();
                }
            }
            let other_doc = origin.is_some()
                && self.docs.get(&path).is_some_and(|d| d.origin().is_some() && d.origin() != origin);
            let recorded = other_doc && {
                let t = TreeTombstone { ids, seen, origin, vv, version, prior: Vec::new() };
                self.overrule(&path, &t, Vec::new())
            };
            return Applied { replies: self.full_msgs(&path), save: recorded.then_some(path), ..Default::default() };
        }
        let prior = self.superseded.remove(&path).unwrap_or_default();
        let mut t = TreeTombstone { ids, seen, origin, vv, version, prior };
        let kept = if let Some(r) = self.records.remove(&path) {
            push_absent(&mut t.seen, fingerprint(&record::materialize(&r)), TREE_SEEN_CAP);
            t.version = t.version.max(record::max_version(&r));
            None
        } else {
            match self.drop_live(&path) {
                (None, None, Some(img)) => {
                    push_absent(&mut t.seen, img.fingerprint(), TREE_SEEN_CAP);
                    t.version = t.version.max(img.clock());
                    self.bury_image(&path, t, Some(img));
                    return Applied {
                        change: Some(Change::Remove { path: path.clone() }),
                        replies: Vec::new(),
                        save: Some(path),
                    };
                }
                (Some(d), _, _) => {
                    push_absent(&mut t.seen, fingerprint(d.content().as_bytes()), TREE_SEEN_CAP);
                    if d.origin().is_some() && d.origin() == t.origin {
                        union_tips(&mut t.vv, &d.version_vector());
                        Some(d)
                    } else {
                        None
                    }
                }
                (None, Some((mine, bytes)), _) => {
                    push_absent(&mut t.seen, fingerprint(&bytes), TREE_SEEN_CAP);
                    t.version = t.version.max(mine);
                    None
                }
                (None, None, None) => None,
            }
        };
        self.bury(&path, t, kept);
        Applied { change: Some(Change::Remove { path: path.clone() }), replies: Vec::new(), save: Some(path) }
    }

    /// Drop `path`'s tombstone only if the restorer overrules EVERY deletion it stands for — a
    /// tombstone merged with a later deletion survives a `Restore` of just the earlier one.
    pub(super) fn remote_restore(&mut self, path: String, ids: &[u64]) -> Applied {
        let overruled = self.tombs.get(&path).is_some_and(|t| t.t.ids.iter().all(|id| ids.contains(id)));
        if !overruled {
            return Applied::default();
        }
        self.untomb(&path);
        Applied { save: Some(path), ..Default::default() }
    }

    /// Text content for a tombstoned path: re-assert the `Delete` if it holds nothing the delete
    /// hadn't seen, else bring the path back with it.
    pub(super) fn text_for_tomb(&mut self, path: String, ops: Vec<u8>, vv: Vv, origin: Origin) -> Applied {
        let tomb = self.tombs.get_mut(&path).expect("caller checked the tombstone");
        if let Some(doc) = tomb.doc.as_mut().filter(|d| origin.is_some() && d.origin() == origin) {
            // The deleted doc itself: merge into it.
            let before = doc.version();
            if !doc.merge(&ops) {
                return self.tomb_merge_failed(&path);
            }
            if doc.version() == before {
                // Nothing new: learn the sender's tips (so a sender that is behind can prove it's
                // stale next round) and re-assert.
                let changed = union_tips(&mut tomb.t.vv, &vv);
                self.resync.remove(&path);
                self.parked.remove(&path);
                let mut a = self.reassert(&path);
                a.save = changed.then_some(path);
                return a;
            }
            // New ops for us — but maybe not past the delete: our kept doc can be behind `t.vv`
            // (we accepted a re-asserted `Delete`, or merged another deleter's tips), so a late or
            // reordered delta the deleter had already seen must not undo it.
            if seen_by(doc, &tomb.t.vv)
                || tomb.t.seen.contains(&fingerprint(doc.content().as_bytes()))
            {
                union_tips(&mut tomb.t.vv, &vv);
                self.resync.remove(&path);
                self.parked.remove(&path);
                let mut a = self.reassert(&path);
                a.save = Some(path); // the kept doc grew
                return a;
            }
            let doc = self.untomb(&path).and_then(|t| t.doc).expect("the tomb's doc just merged");
            return self.revive_text(path, doc, &vv);
        }
        let mut fresh = EgWalkerText::new(&self.agent);
        if !fresh.merge(&ops) {
            return self.tomb_merge_failed(&path);
        }
        self.resync.remove(&path);
        self.parked.remove(&path);
        let t = &self.tombs[&path].t;
        let causally_seen =
            t.origin.is_some() && fresh.origin() == t.origin && seen_by(&fresh, &t.vv);
        // An empty doc (no origin) holds nothing to bring back.
        if fresh.origin().is_none()
            || causally_seen
            || t.seen.contains(&fingerprint(fresh.content().as_bytes()))
        {
            return self.reassert(&path);
        }
        if let Some(old) = self.past_delete_covering(&path, &fresh) {
            // A doc deleted in an earlier round (its holder was away since): that round's Delete
            // lets the holder see it is stale; ours follows.
            return Applied { replies: vec![old, self.tomb_msg(&path)], ..Default::default() };
        }
        self.untomb(&path);
        self.revive_text(path, fresh, &vv)
    }

    /// A tile patch for an image path: merge it; write the file only when the pixels changed
    /// and the image is complete (a chunked full state writes once its last patch lands, never
    /// a picture with holes).
    pub(super) fn image_delta(&mut self, path: String, bytes: &[u8]) -> Applied {
        if !deletable_path(&path) {
            return Applied::default();
        }
        if self.tombs.contains_key(&path) {
            return self.image_for_tomb(path, bytes);
        }
        let img = self.images.entry(path.clone()).or_default();
        let before = img.fingerprint();
        if !img.merge(bytes) {
            if img.is_blank() {
                self.images.remove(&path);
            }
            return Applied::default();
        }
        let change = (img.fingerprint() != before && img.is_complete())
            .then(|| Change::Write { path: path.clone(), bytes: img.materialize() });
        self.image_answered.clear();
        Applied { change, replies: Vec::new(), save: Some(path) }
    }

    /// An image state advertisement. A digest that differs from ours (or names a path we don't
    /// hold) is answered with our grid — addressed to the digest's sender, once per digest per
    /// Hello round (every holder answers a swarm-wide Hello with the same digest). A grid is
    /// answered with the tiles it lacks (plus our own grid when it asks for a reply), unless
    /// it is addressed to someone else. Never creates state.
    pub(super) fn image_advert(&mut self, path: String, sv: &[u8], reply: bool) -> Applied {
        if !deletable_path(&path) {
            return Applied::default();
        }
        let Some(theirs) = TileImage::parse_sv(sv) else {
            return Applied::default();
        };
        if self.tombs.contains_key(&path) {
            // Re-assert the delete — once per advertised state per round.
            let key = (path.clone(), crate::file_types::binary::image::sv_key(sv));
            return if self.image_answered.insert(key) { self.reassert(&path) } else { Applied::default() };
        }
        let own = self.images.get(&path);
        let mut replies = Vec::new();
        match theirs {
            ImageSv::Digest(d) | ImageSv::DigestFrom { digest: d, .. } => {
                if own.is_some_and(|img| img.digest() == d) || !self.image_answered.insert((path.clone(), d)) {
                    return Applied::default();
                }
                let blank = TileImage::new();
                let mine = own.unwrap_or(&blank);
                let sv = match TileImage::parse_sv(sv) {
                    Some(ImageSv::DigestFrom { from, .. }) => mine.sv_grid_to(&from, &self.agent),
                    _ => mine.sv(),
                };
                replies.push(SyncMsg::StratAdvert { path, sv, reply: true });
            }
            ImageSv::Grid(_) | ImageSv::GridTo { .. } => {
                let back_to = match TileImage::parse_sv(sv) {
                    Some(ImageSv::GridTo { to, from, .. }) => {
                        if to != self.agent {
                            return Applied::default();
                        }
                        Some(from)
                    }
                    _ => None,
                };
                if let Some(img) = own {
                    replies.extend(
                        img.deltas_since(sv).into_iter().map(|bytes| SyncMsg::StratDelta { path: path.clone(), bytes }),
                    );
                }
                if reply {
                    let blank = TileImage::new();
                    let mine = own.unwrap_or(&blank);
                    let sv = match &back_to {
                        Some(from) => mine.sv_grid_to(from, &self.agent),
                        None => mine.sv(),
                    };
                    replies.push(SyncMsg::StratAdvert { path, sv, reply: false });
                }
            }
        }
        Applied { replies, ..Default::default() }
    }

    /// A tile patch for a tombstoned image path. Patches accumulate (a full state may come in
    /// several) until they either prove stale or add something new to a COMPLETE image.
    /// Stale: nothing past the delete's version (the delete is later in Lamport order — the
    /// same rule as `lww_for_tomb`), or dominated by the deleted image we kept, or a complete
    /// picture (the patches alone, or merged with the kept image) whose pixels the deleter had
    /// seen. A stale complete copy's fingerprint joins `seen` and the `Delete` is re-asserted,
    /// so its holder deletes it next round. New: the path revives as the union, re-stamped past
    /// the tombstone's version as a fresh write (so every peer accepts it, by any rule).
    pub(super) fn image_for_tomb(&mut self, path: String, bytes: &[u8]) -> Applied {
        if !TileImage::is_patch(bytes) {
            return self.tomb_merge_failed(&path);
        }
        let tomb = self.tombs.get_mut(&path).expect("caller checked the tombstone");
        let first_piece = tomb.pending.is_none();
        if first_piece {
            tomb.pending_rounds = 0;
        }
        let mut pending = tomb.pending.take().unwrap_or_default();
        if !pending.merge(bytes) && pending.is_blank() {
            return self.tomb_merge_failed(&path);
        }
        let mut union = tomb.img.clone().unwrap_or_default();
        union.merge_image(&pending);
        let seen_complete = |img: &TileImage| img.is_complete() && tomb.t.seen.contains(&img.fingerprint());
        let stale = pending.max_version() <= tomb.t.version
            || tomb.img.as_ref().is_some_and(|kept| pending.dominated_by(kept))
            || seen_complete(&pending)
            || seen_complete(&union);
        if stale {
            if pending.is_complete() {
                let changed = push_absent(&mut tomb.t.seen, pending.fingerprint(), TREE_SEEN_CAP);
                self.resync.remove(&path);
                self.parked.remove(&path);
                let mut a = self.reassert(&path);
                a.save = changed.then_some(path);
                return a;
            }
            // A piece of a stale copy: ask its holder for the whole (once), then wait.
            tomb.pending = Some(pending);
            return if first_piece { self.reassert(&path) } else { Applied::default() };
        }
        if !union.is_complete() {
            // Something new, but not a whole picture yet: wait for the rest.
            tomb.pending = Some(pending);
            return Applied::default();
        }
        let deleted_at = self.untomb(&path).map_or(0, |t| t.t.version);
        union.raise_clock(deleted_at);
        union.restamp();
        union.take_pushes(); // the full state below carries every tile
        let replies = union
            .full_patches()
            .into_iter()
            .map(|bytes| SyncMsg::StratDelta { path: path.clone(), bytes })
            .collect();
        let bytes = union.materialize();
        self.images.insert(path.clone(), union);
        self.image_answered.clear();
        Applied { change: Some(Change::Write { path: path.clone(), bytes }), replies, save: Some(path) }
    }

    /// LWW content for a tombstoned path: re-assert unless it's newer than the delete and unseen.
    pub(super) fn lww_for_tomb(&mut self, path: String, version: u64, bytes: Vec<u8>) -> Applied {
        let t = &self.tombs[&path].t;
        if version <= t.version || t.seen.contains(&fingerprint(&bytes)) {
            return self.reassert(&path);
        }
        self.untomb(&path);
        self.lww.insert(path.clone(), (version, bytes.clone()));
        Applied { change: Some(Change::Write { path: path.clone(), bytes }), replies: Vec::new(), save: Some(path) }
    }

    /// Large-file `BlobManifest` for a tombstoned path: re-assert unless newer than the delete
    /// and unseen; otherwise queue in `pending_blobs` (untomb happens only upon materialization).
    pub(super) fn blob_manifest_for_tomb(
        &mut self,
        path: String,
        version: u64,
        manifest: BlobManifest,
    ) -> Applied {
        if manifest.validate().is_err() {
            return Applied::default();
        }
        let t = &self.tombs[&path].t;
        if version <= t.version || t.seen.contains(&manifest.file_hash) {
            return self.reassert(&path);
        }
        self.register_inbound_blob_manifest(path, version, manifest);
        Applied::default()
    }

    /// A row for a tombstoned record path: re-assert unless some field is newer than the delete
    /// and the content is unseen; otherwise the row comes back with exactly the incoming fields.
    pub(super) fn record_for_tomb(&mut self, path: String, fields: Vec<(String, Field)>) -> Applied {
        if !is_record_path(&path) {
            return Applied::default(); // never revive a tombstoned text/LWW path as a record
        }
        let mut inc = Fields::new();
        record::merge(&mut inc, fields);
        let t = &self.tombs[&path].t;
        if record::max_version(&inc) <= t.version || t.seen.contains(&fingerprint(&record::materialize(&inc))) {
            return self.reassert(&path);
        }
        self.untomb(&path);
        let bytes = record::materialize(&inc);
        self.records.insert(path.clone(), inc);
        Applied { change: Some(Change::Write { path: path.clone(), bytes }), replies: Vec::new(), save: Some(path) }
    }
}
