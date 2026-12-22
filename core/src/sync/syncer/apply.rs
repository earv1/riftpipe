use std::collections::{BTreeMap, HashMap};

use crate::file_types::binary::image::TileImage;
use crate::file_types::record;
use crate::file_types::text::EgWalkerText;
use crate::sync::recovery::{
    self, ActiveCut, CutUpdate, DraftTextInput, IntentId, OpSpan, ProjectionPhase, TextDraft,
    TextIntent, VisibleBase,
};

use super::super::mode::InboundFilter;
use super::super::paths::{
    fingerprint, is_image_path, is_record_path, is_wal_path, DurableKind,
};
use super::super::tombstone::{tree_deletion_id, TOMB_PENDING_ROUNDS};
use super::super::wal_wire::{
    names_wal_path, wal_batches, wal_capped, wal_reply, WAL_REPLY_MAX_BYTES,
};
use super::super::wire::{SyncMsg, Vv};
use super::{
    Applied, Change, DraftResync, ResyncState, Syncer, MAX_RESYNC_REQUESTS,
    RESYNC_FAILURES_PER_RETRY,
};

impl Syncer {
    /// Build live-state replies to a `Hello` or `ScopedHello`, filtering every emitted path by
    /// `inbound` (before deducting from `WAL_REPLY_MAX_BYTES` so out-of-scope WALs never starve
    /// in-scope WALs).
    fn hello_live_replies(
        &mut self,
        versions: Vec<(String, Vv)>,
        lww_versions: Vec<(String, u64)>,
        inbound: &InboundFilter,
        blocked: &impl Fn(&str) -> bool,
    ) -> Vec<SyncMsg> {
        let their: HashMap<String, Vv> = versions.into_iter().collect();
        for (path, vv) in &their {
            if !is_wal_path(path) && inbound.allows(path) && self.path_filter.allows_file(path) {
                self.advance_peer_vv(path, vv);
            }
        }
        // LWW and records first: small structural files ship ahead of text deltas so
        // receivers aren't waiting for rows behind slow durable text commits. One round,
        // no storms — a Hello never provokes another Hello, and applying Lww/Record
        // produces no replies.
        let their_lww: HashMap<String, u64> = lww_versions.into_iter().collect();
        let mut replies = self.lww_updates_for(&their_lww, inbound);
        // Reply with what the peer is missing from each of our docs, sorted by path.
        let mut paths: Vec<String> = self
            .docs
            .keys()
            .filter(|path| !blocked(path) && inbound.allows(path) && self.path_filter.allows_file(path))
            .cloned()
            .collect();
        paths.sort();
        for path in paths {
            let their_vv = their.get(&path).cloned().unwrap_or_default();
            if let Some(ops) = self.docs.get(&path).unwrap().ops_since(&their_vv) {
                let doc = self.docs.get(&path).unwrap();
                let vv = doc.version_vector();
                let origin = doc.origin();
                self.advance_peer_vv(&path, &vv);
                replies.push(SyncMsg::TextDelta { path, ops, vv, origin });
            }
        }
        // WAL: every frame past the peer's contiguous watermarks, plus our copy of
        // any writer prefix whose hash differs from theirs (equivocation repair).
        // Filter by `inbound` BEFORE deducting from `WAL_REPLY_MAX_BYTES` so large
        // out-of-scope logs never starve in-scope logs.
        let mut wal_paths: Vec<&String> = self
            .wals
            .keys()
            .filter(|path| inbound.allows(path) && self.path_filter.allows_file(path))
            .collect();
        wal_paths.sort();
        let mut budget = WAL_REPLY_MAX_BYTES;
        for path in wal_paths {
            let empty = Vv::new();
            let vv = their.get(path).unwrap_or(&empty);
            let frames = wal_capped(wal_reply(&self.wals[path], vv), &mut budget);
            replies.extend(wal_batches(path, frames));
        }
        replies
    }

    fn receive_hello(
        &mut self,
        versions: Vec<(String, Vv)>,
        lww_versions: Vec<(String, u64)>,
        inbound: InboundFilter,
        blocked: &impl Fn(&str) -> bool,
    ) -> Applied {
        let mut named: Vec<String> = versions
            .iter()
            .map(|(p, _)| p)
            .chain(lww_versions.iter().map(|(p, _)| p))
            .filter(|p| inbound.allows(p) && self.path_filter.allows_file(p) && self.tombs.contains_key(*p))
            .cloned()
            .collect();
        named.sort();
        named.dedup();
        let mut replies = self.hello_live_replies(versions, lww_versions, &inbound, blocked);
        replies.extend(named.iter().map(|p| self.tomb_msg(p)));
        // Images aren't in the Hello inventory: answer with a digest per held image, naming
        // us, so a peer that differs asks us (only us) for the tiles it lacks — and a
        // dropped tile delta gets repaired. A new Hello round re-arms every answer, and
        // ages every tombstone's incomplete pending patches.
        self.image_answered.clear();
        for tomb in self.tombs.values_mut() {
            if tomb.pending.is_some() {
                tomb.pending_rounds += 1;
                if tomb.pending_rounds > TOMB_PENDING_ROUNDS {
                    tomb.pending = None;
                    tomb.pending_rounds = 0;
                }
            }
        }
        let mut images: Vec<(&String, &TileImage)> = self
            .images
            .iter()
            .filter(|(p, img)| !img.is_empty() && inbound.allows(p) && self.path_filter.allows_file(p))
            .collect();
        images.sort_by(|a, b| a.0.cmp(b.0));
        replies.extend(images.into_iter().map(|(p, img)| SyncMsg::StratAdvert {
            path: p.clone(),
            sv: img.sv_digest_from(&self.agent),
            reply: true,
        }));
        if !replies.is_empty() {
            let mut distinct_paths: std::collections::HashSet<&str> =
                std::collections::HashSet::new();
            let mut reply_bytes: u64 = 0;
            for msg in &replies {
                if let Some(p) = msg.path() {
                    distinct_paths.insert(p);
                }
                if let Ok(encoded) = postcard::to_allocvec(msg) {
                    reply_bytes += encoded.len() as u64;
                }
            }
            self.hello_diff_files_total += distinct_paths.len() as u64;
            self.hello_diff_bytes_total += reply_bytes;
        }
        Applied { replies, ..Default::default() }
    }
    /// The live-state merge (no tombstones involved): returns `(bytes to persist, messages to send
    /// back)`. A `Hello` produces reply deltas; a `TextDelta`/`Lww` produces bytes.
    fn apply_live(&mut self, msg: SyncMsg, blocked: &impl Fn(&str) -> bool) -> (Option<(String, Vec<u8>)>, Vec<SyncMsg>) {
        match msg {
            SyncMsg::Hello { versions, lww_versions } => {
                (None, self.hello_live_replies(versions, lww_versions, &InboundFilter::All, blocked))
            }
            SyncMsg::ScopedHello { inbound, versions, lww_versions } => {
                let Some(filter) = inbound.into_inbound_filter() else {
                    return (None, Vec::new());
                };
                (None, self.hello_live_replies(versions, lww_versions, &filter, blocked))
            }
            SyncMsg::TextDelta { path, ops, vv, origin } => {
                // A copy of a doc deleted in an earlier round (we re-created the path since):
                // answer with that round's Delete rather than take it in.
                let mine = self.docs.get(&path).and_then(|d| d.origin());
                if self.past.contains_key(&path) && origin.is_some() && mine != origin {
                    let mut fresh = EgWalkerText::new(&self.agent);
                    if fresh.merge(&ops) {
                        if let Some(old) = self.past_delete_covering(&path, &fresh) {
                            let mut replies = vec![old];
                            replies.extend(self.full_msgs(&path));
                            return (None, replies);
                        }
                    }
                }
                // Independently-created conflict on a file we already hold: same
                // path, DIFFERENT origin (root op). Don't naively merge — that
                // interleaves two unrelated texts. Resolve deterministically by
                // origin agent id (higher wins; both converge to it). Distinct paths
                // never hit this, so separate documents union; a shared origin (normal
                // concurrent editing) falls through to a clean CRDT merge.
                if let (Some(mine), Some(theirs)) =
                    (self.docs.get(&path).and_then(|d| d.origin()), origin.as_ref())
                {
                    if mine != *theirs {
                        // Ours is itself an earlier round's deleted doc: never let it win.
                        let ours_deleted = self
                            .docs
                            .get(&path)
                            .is_some_and(|d| self.past_delete_covering(&path, d).is_some());
                        if self.defer_conflicts || ours_deleted || mine.0.as_str() < theirs.0.as_str() {
                            // We lose — adopt their version (their ops are a
                            // self-contained full on a fresh conflict).
                            let mut fresh = EgWalkerText::new(&self.agent);
                            if fresh.merge(&ops) {
                                let content = fresh.content().into_bytes();
                                self.docs.insert(path.clone(), fresh);
                                self.generation += 1;
                                self.advance_peer_vv(&path, &vv);
                                return (Some((path, content)), Vec::new());
                            }
                            return (None, vec![SyncMsg::Resync { path }]);
                        }
                        // We win — keep ours, ignore their ops (they adopt ours).
                        self.advance_peer_vv(&path, &vv);
                        return (None, Vec::new());
                    }
                }
                let before = self.docs.get(&path).map(|d| d.version());
                if !self.doc(&path).merge(&ops) {
                    // Missing a causal ancestor (or corrupt bytes). Ask for a full
                    // self-contained resync; suppress repeats while it's pending so
                    // a run of un-appliable deltas can't cause a resync storm. If
                    // the full state itself keeps failing to merge, re-ask a bounded
                    // number of times, then PARK the path (visible via
                    // `parked_paths`) instead of looping forever.
                    if self.merge_failed_should_request(&path) {
                        return (None, vec![SyncMsg::Resync { path }]);
                    }
                    return (None, Vec::new()); // suppressed, or parked: stay quiet
                }
                self.resync.remove(&path);
                self.parked.remove(&path); // any successful merge un-parks
                let after = self.docs.get(&path).map(|d| d.version());
                self.advance_peer_vv(&path, &vv);
                if after == before {
                    // A duplicate delta (common once anti-entropy makes several
                    // neighbours answer the same Hello): no new ops landed, so
                    // there's nothing to persist, log, or re-render.
                    return (None, Vec::new());
                }
                self.generation += 1;
                let content = self.doc(&path).content().into_bytes();
                (Some((path, content)), Vec::new())
            }
            SyncMsg::Resync { path } => match self.docs.get(&path) {
                // Answer with our full state; the peer merges it to recover no
                // matter what it was missing.
                Some(doc) => {
                    let ops = doc.encode_full();
                    let vv = doc.version_vector();
                    let origin = doc.origin();
                    self.advance_peer_vv(&path, &vv);
                    (None, vec![SyncMsg::TextDelta { path, ops, vv, origin }])
                }
                None => (None, Vec::new()),
            },
            SyncMsg::Lww { path, version, bytes } => {
                if is_record_path(&path) {
                    // A peer without the record channel ships a row as whole-file LWW: ignored
                    // (rows merge per field, over `Record` only).
                    return (None, Vec::new());
                }
                let cur_ver = self.lww_version_of(&path).unwrap_or(0);
                if version > cur_ver {
                    self.blob_manifests.remove(&path);
                    self.pending_blobs.remove(&path);
                    self.lww.insert(path.clone(), (version, bytes.clone()));
                    self.generation += 1;
                    (Some((path, bytes)), Vec::new())
                } else {
                    (None, Vec::new())
                }
            }
            SyncMsg::BlobManifest { path, version, manifest } => {
                self.register_inbound_blob_manifest(path, version, manifest);
                (None, Vec::new())
            }
            SyncMsg::Record { path, fields } => {
                if !is_record_path(&path) {
                    return (None, Vec::new());
                }
                let new = !self.records.contains_key(&path);
                let rec = self.records.entry(path.clone()).or_default();
                if !record::merge(rec, fields) && !new {
                    return (None, Vec::new());
                }
                // The stamps changed, so the durable record must be re-saved even when the
                // materialized bytes are identical.
                self.generation += 1;
                let bytes = record::materialize(rec);
                (Some((path, bytes)), Vec::new())
            }
            // The strategy channel belongs to the workspace/strategy layer
            // (folder mode), and version announcements to the driver; a
            // text/LWW syncer has nothing to do with either. Tree deletes
            // (`Delete`/`Restore`) are handled by `receive` before this.
            SyncMsg::StratAdvert { .. }
            | SyncMsg::StratDelta { .. }
            | SyncMsg::StratDelete { .. }
            | SyncMsg::Version { .. }
            | SyncMsg::Delete { .. }
            | SyncMsg::Restore { .. }
            | SyncMsg::WalFrames { .. }
            | SyncMsg::StateDigest { .. }
            | SyncMsg::ResyncRequest => {
                (None, Vec::new())
            }
        }
    }

    /// One failed merge for `path` under the bounded full-resync budget: true when the caller
    /// should (re-)ask for the full state now; false while suppressed or once parked.
    pub(in crate::sync) fn merge_failed_should_request(&mut self, path: &str) -> bool {
        if self.parked.contains(path) {
            return false; // gave up; stay quiet
        }
        let Some(st) = self.resync.get_mut(path) else {
            self.resync.insert(path.to_string(), ResyncState { requests: 1, failures: 0 });
            return true;
        };
        st.failures += 1;
        if st.failures < RESYNC_FAILURES_PER_RETRY {
            return false; // suppressed while awaiting
        }
        if st.requests >= MAX_RESYNC_REQUESTS {
            // Retry budget exhausted — park and go quiet.
            self.resync.remove(path);
            self.parked.insert(path.to_string());
            return false;
        }
        st.requests += 1;
        st.failures = 0;
        true
    }

    /// Apply a received message (tombstone-aware); see [`Applied`] for what the driver does with
    /// the result. A `Delete` removes our copy only if we provably hold nothing the deleter hadn't
    /// seen (else our edit wins: we answer with our full state); a tombstoned path answers stale
    /// copies, `Resync`s and `Hello`s naming it with its `Delete`, and revives on genuinely newer
    /// content. `generation` moves once per tombstone change (`save` set), never on a re-assert.
    pub fn receive(&mut self, msg: SyncMsg) -> Applied {
        self.receive_inner(msg, &|_| false)
    }

    /// Process admitted content while paths are reserved by recovery. In particular, a Hello
    /// neither learns their advertised tips nor optimistically advances tips for a reply.
    pub fn receive_with_blocked_paths(&mut self, msg: SyncMsg, blocked: impl Fn(&str) -> bool) -> Applied {
        let Some(msg) = msg.without_blocked_paths(&blocked) else {
            return Applied::default();
        };
        let mut applied = self.receive_inner(msg, &blocked);
        applied.replies = applied.replies.into_iter().filter_map(|r| r.without_blocked_paths(&blocked)).collect();
        applied
    }

    /// Plan from only this committed path and the exact checked visible base. Neither
    /// the publishing Syncer (including peer vectors) nor any committed cut is mutated.
    /// A local rebirth reserves a generation from the long-lived board writer's counter.
    // reason: public recovery API; bundling arguments would break external callers
    #[allow(clippy::too_many_arguments)]
    pub fn draft_text(
        &self,
        path: &str,
        visible: VisibleBase,
        input: DraftTextInput<'_>,
        cuts: &BTreeMap<crate::security::identity::DeviceId, ActiveCut>,
        can_plan_undo: bool,
        id: IntentId,
        rebirths: &mut recovery::RebirthCounter,
    ) -> Result<TextDraft, String> {
        self.draft_text_inner(path, visible, input, cuts, can_plan_undo, id, rebirths, None)
    }

    /// As [`Self::draft_text`], but preserve the admitted path's ephemeral full-resync
    /// budget across detached decode attempts. No ops, peer vectors or cuts are installed.
    // reason: public recovery API; bundling arguments would break external callers
    #[allow(clippy::too_many_arguments)]
    pub fn draft_text_with_resync(
        &mut self,
        path: &str,
        visible: VisibleBase,
        input: DraftTextInput<'_>,
        cuts: &BTreeMap<crate::security::identity::DeviceId, ActiveCut>,
        can_plan_undo: bool,
        id: IntentId,
        rebirths: &mut recovery::RebirthCounter,
    ) -> Result<TextDraft, String> {
        let mut progress = DraftResync { pending: self.resync.get(path).copied(), parked: self.parked.contains(path) };
        let result =
            self.draft_text_inner(path, visible, input, cuts, can_plan_undo, id, rebirths, Some(&mut progress));
        if let Some(pending) = progress.pending {
            self.resync.insert(path.into(), pending);
        } else {
            self.resync.remove(path);
        }
        if progress.parked {
            self.parked.insert(path.into());
        } else {
            self.parked.remove(path);
        }
        result
    }

    /// Copy only this path's ephemeral resync budget between an adapter cache and its scratch Syncer.
    pub fn copy_text_resync(&mut self, path: &str, from: &Syncer) {
        if let Some(pending) = from.resync.get(path).copied() {
            self.resync.insert(path.into(), pending);
        } else {
            self.resync.remove(path);
        }
        if from.parked.contains(path) {
            self.parked.insert(path.into());
        } else {
            self.parked.remove(path);
        }
    }

    // reason: mirrors draft_text_with_resync parameters plus optional resync state
    #[allow(clippy::too_many_arguments)]
    fn draft_text_inner(
        &self,
        path: &str,
        mut visible: VisibleBase,
        input: DraftTextInput<'_>,
        cuts: &BTreeMap<crate::security::identity::DeviceId, ActiveCut>,
        can_plan_undo: bool,
        id: IntentId,
        rebirths: &mut recovery::RebirthCounter,
        resync: Option<&mut DraftResync>,
    ) -> Result<TextDraft, String> {
        if !recovery::valid_text_path(path) {
            return Err("invalid recovery text path".into());
        }
        let original = self.durable(path);
        let confirmed_removal = matches!(input, DraftTextInput::SavedDelete);
        // Resolved Restore history is metadata, not a live text checkout or active tomb.
        let empty_file_allowed = match &original {
            Some(record) => recovery::is_restore_metadata(record),
            None => !self.past.contains_key(path) && !self.superseded.contains_key(path),
        };
        let mut scratch = Self::new(&self.agent);
        scratch.defer_conflicts = self.defer_conflicts;
        if let Some(record) = &original {
            scratch.import_committed_text(record)?;
        }
        match &visible {
            VisibleBase::Present { .. } => {
                scratch.visible_doc_frontier(path, &visible)?;
            }
            VisibleBase::EmptyUntracked if !empty_file_allowed => {
                return Err("an untracked empty file cannot cover live text or an active tomb".into());
            }
            VisibleBase::Missing if scratch.docs.contains_key(path) => {
                return Err("live text record has no proven installed checkout".into());
            }
            _ => {}
        }
        let mut replies = Vec::new();
        match input {
            DraftTextInput::Admitted(msg) => {
                if msg.path() != Some(path)
                    || !matches!(msg, SyncMsg::TextDelta { .. } | SyncMsg::Delete { .. } | SyncMsg::Restore { .. })
                {
                    return Err("message is not an admitted mutation for this text path".into());
                }
                // A checked empty file counts as a live checkout for replayed Delete IDs,
                // but has no document to advertise or persist.
                if let (VisibleBase::EmptyUntracked, SyncMsg::Delete { ids, .. }) = (&visible, &msg) {
                    if let Some(restore) = scratch.superseding_restore(path, ids) {
                        return Ok(TextDraft::Unchanged { replies: vec![restore] });
                    }
                }
                if let Some(progress) = &resync {
                    if let Some(pending) = progress.pending {
                        scratch.resync.insert(path.into(), pending);
                    }
                    if progress.parked {
                        scratch.parked.insert(path.into());
                    }
                }
                let applied = scratch.receive_inner(msg, &|_| false);
                if let Some(progress) = resync {
                    progress.pending = scratch.resync.remove(path);
                    progress.parked = scratch.parked.contains(path);
                }
                replies = applied.replies;
                // A failed decoder can leave scratch partially changed. Do not persist it.
                if applied.save.is_none() {
                    return Ok(TextDraft::Unchanged { replies });
                }
            }
            DraftTextInput::LocalSnapshot(text) | DraftTextInput::SavedSnapshot(text) => {
                if text.is_empty() && !matches!(visible, VisibleBase::Present { .. }) {
                    if !empty_file_allowed {
                        return Err("an untracked empty save cannot replace live text or an active tomb".into());
                    }
                    return Ok(
                        if matches!(input, DraftTextInput::LocalSnapshot(_)) && matches!(visible, VisibleBase::Missing)
                        {
                            TextDraft::CreateUntrackedEmpty
                        } else {
                            TextDraft::Unchanged { replies }
                        },
                    );
                }
                if matches!(visible, VisibleBase::Missing) && scratch.is_tombstoned(path) {
                    scratch.set_agent(rebirths.next_agent(&self.agent, id)?);
                }
                let saved_base = scratch.apply_recovery_snapshot(path, &visible, text)?;
                if matches!(input, DraftTextInput::SavedSnapshot(_)) {
                    visible = saved_base;
                }
            }
            DraftTextInput::LocalDelete | DraftTextInput::SavedDelete => {
                if matches!(input, DraftTextInput::LocalDelete) && matches!(visible, VisibleBase::EmptyUntracked) {
                    return Ok(TextDraft::RemoveUntrackedEmpty);
                }
                scratch.apply_recovery_delete(path, &visible)?;
                if confirmed_removal {
                    visible = VisibleBase::Missing;
                }
            }
            DraftTextInput::StartupScan => {}
        }
        let (undo, cut_updates) =
            if can_plan_undo { scratch.draft_compensation(path, cuts)? } else { Default::default() };
        let Some(initial) = scratch.durable(path) else {
            return Ok(TextDraft::Unchanged { replies });
        };
        if original.as_ref() == Some(&initial) && cut_updates.is_empty() {
            return Ok(TextDraft::Unchanged { replies });
        }
        let doc = recovery::record_history(&initial, "")?;
        let target_frontier = doc.as_ref().map(|d| d.portable_frontier(&d.version())).unwrap_or_default();
        let prior_visible = if (confirmed_removal && matches!(initial.kind, DurableKind::Deleted { .. }))
            || recovery::resolve_visible(&visible, doc.as_ref()).is_err()
        {
            original
        } else {
            None
        };
        let intent = TextIntent {
            id,
            path: path.into(),
            initial_visible: visible,
            initial,
            target_frontier,
            prior_visible,
            undo,
            cut_updates,
            phase: ProjectionPhase::Planned { previous: None },
        };
        // Refuse an independent replacement if neither history can establish the old checkout.
        intent.checkout(&intent.initial_visible, &intent.initial)?;
        Ok(TextDraft::Planned(Box::new(intent)))
    }

    fn draft_compensation(
        &mut self,
        path: &str,
        cuts: &BTreeMap<crate::security::identity::DeviceId, ActiveCut>,
    ) -> Result<(Vec<OpSpan>, BTreeMap<crate::security::identity::DeviceId, CutUpdate>), &'static str> {
        let Some(doc) = self.docs.get_mut(path) else {
            return Ok(Default::default());
        };
        let Some(origin) = recovery::portable_origin(doc) else {
            return Ok(Default::default());
        };
        let mut updates = BTreeMap::new();
        let mut late = vec![false; doc.op_count()];
        for (device, active) in cuts {
            let held = active.cut.paths.get(path).filter(|p| p.origin == origin);
            let tag = crate::security::provenance::device_tag(device);
            if doc.flag_late(&tag, held.map(|p| &p.ends), &mut late) {
                updates.insert(
                    *device,
                    CutUpdate {
                        revoke_id: active.revoke_id,
                        origin: origin.clone(),
                        sources: recovery::source_spans(doc, device, held),
                    },
                );
            }
        }
        if updates.is_empty() {
            return Ok(Default::default());
        }
        let agent = doc.agent_name();
        let start = doc.next_seq(&agent);
        doc.undo_late(&late).ok_or("cannot reproduce text history for late undo")?;
        let end = doc.next_seq(&agent);
        let undo = (start < end).then_some(OpSpan { agent, start, end }).into_iter().collect();
        Ok((undo, updates))
    }

    fn visible_doc_frontier(&self, path: &str, base: &VisibleBase) -> Result<Vec<usize>, String> {
        let VisibleBase::Present { origin, frontier } = base else {
            return Err("missing text checkout".into());
        };
        let doc = self.docs.get(path).or_else(|| self.tombs.get(path).and_then(|t| t.doc.as_ref()));
        let actual = doc.and_then(recovery::portable_origin);
        if actual.as_ref() != Some(origin) {
            return Err(format!("{path}: visible origin {origin:?} differs from candidate {actual:?}"));
        }
        doc.and_then(|d| d.resolve_frontier(frontier))
            .filter(|v| !v.is_empty())
            .ok_or_else(|| format!("{path}: unresolved visible frontier"))
    }

    pub(crate) fn apply_recovery_snapshot(
        &mut self,
        path: &str,
        base: &VisibleBase,
        text: &str,
    ) -> Result<VisibleBase, String> {
        if matches!(base, VisibleBase::Missing) {
            if self.docs.contains_key(path) {
                return Err("saved text has no proven visible base".into());
            }
            self.local_text(path, text);
            return Ok(self.committed_text_base(path));
        }
        let v = if matches!(base, VisibleBase::EmptyUntracked) {
            Vec::new()
        } else {
            self.visible_doc_frontier(path, base)?
        };
        if let Some(t) = self.tombs.get(path) {
            if matches!(base, VisibleBase::EmptyUntracked) {
                self.local_text(path, text);
                return Ok(self.committed_text_base(path));
            }
            let d = t.doc.as_ref().expect("validated tomb checkout");
            if d.content_at(&v) == text {
                return Ok(base.clone());
            }
            // A concurrent save at the deleted branch wins. Keep the original tomb metadata and
            // its earlier oplog in `past`, then grow the same origin rather than a fresh document.
            let doc = self.untomb(path).and_then(|t| t.doc).expect("validated tomb checkout");
            self.docs.insert(path.into(), doc);
        }
        let doc = self.doc(path);
        let edited = doc.edit_to_at_version(&v, text);
        Ok(VisibleBase::Present {
            origin: recovery::portable_origin(doc).ok_or("saved text has no operation origin")?,
            frontier: doc.portable_frontier(&edited),
        })
    }

    pub(crate) fn apply_recovery_delete(&mut self, path: &str, base: &VisibleBase) -> Result<(), String> {
        if !matches!(base, VisibleBase::Present { .. }) {
            return Ok(());
        }
        let v = self.visible_doc_frontier(path, base)?;
        let Some(doc) = self.docs.get(path) else {
            return Ok(());
        };
        if v == doc.version() {
            self.local_delete(path);
        } else {
            // Model a delete from the actual visible branch. Existing delete conflict rules
            // decide whether unseen CRDT edits win; do not delete as if the user saw the tip.
            let fp = fingerprint(doc.content_at(&v).as_bytes());
            let vv = doc.portable_frontier(&v).into_iter().map(|(a, s)| (a, s as usize)).collect();
            let id = tree_deletion_id(path, &fp, self.superseded.get(path).map(Vec::as_slice).unwrap_or_default());
            self.remote_delete(path.into(), vec![id], vec![fp], doc.origin(), vv, 0);
        }
        Ok(())
    }

    fn receive_inner(&mut self, msg: SyncMsg, blocked: &impl Fn(&str) -> bool) -> Applied {
        if names_wal_path(&msg) {
            return Applied::default(); // a `.wal` path is append-only: never a text/LWW doc, never deleted
        }
        if msg.path().is_some_and(|p| !self.path_filter.allows_file(p)) {
            return Applied::default();
        }
        let applied = match msg {
            // Image paths ride the strategy channel; a v6 sender's whole-file `Lww` is ignored.
            SyncMsg::StratDelta { path, bytes } if is_image_path(&path) => self.image_delta(path, &bytes),
            SyncMsg::StratAdvert { path, sv, reply } if is_image_path(&path) => self.image_advert(path, &sv, reply),
            SyncMsg::Lww { path, .. } if is_image_path(&path) => return Applied::default(),
            SyncMsg::WalFrames { path, frames } => return self.remote_wal(path, frames),
            SyncMsg::Delete { path, ids, seen, origin, vv, version } => {
                self.remote_delete(path, ids, seen, origin, vv, version)
            }
            SyncMsg::Restore { path, ids } => self.remote_restore(path, &ids),
            SyncMsg::TextDelta { path, ops, vv, origin } if self.tombs.contains_key(&path) => {
                self.text_for_tomb(path, ops, vv, origin)
            }
            SyncMsg::Lww { path, version, bytes } if self.tombs.contains_key(&path) && !is_record_path(&path) => {
                self.lww_for_tomb(path, version, bytes)
            }
            SyncMsg::BlobManifest { path, version, manifest } if self.tombs.contains_key(&path) => {
                self.blob_manifest_for_tomb(path, version, manifest)
            }
            SyncMsg::Record { path, fields } if self.tombs.contains_key(&path) => self.record_for_tomb(path, fields),
            SyncMsg::Resync { path } if self.tombs.contains_key(&path) => return self.reassert(&path),
            SyncMsg::Hello { versions, lww_versions } => {
                return self.receive_hello(versions, lww_versions, InboundFilter::All, blocked);
            }
            SyncMsg::ScopedHello { inbound, versions, lww_versions } => {
                let Some(filter) = inbound.into_inbound_filter() else {
                    return Applied::default();
                };
                return self.receive_hello(versions, lww_versions, filter, blocked);
            }
            other => {
                let (persist, replies) = self.apply_live(other, blocked);
                return match persist {
                    Some((path, bytes)) => Applied {
                        change: Some(Change::Write { path: path.clone(), bytes }),
                        replies,
                        save: Some(path),
                    },
                    None => Applied { replies, ..Default::default() },
                };
            }
        };
        if applied.save.is_some() {
            self.generation += 1;
        }
        applied
    }

    /// Answer a read request ([`SyncMsg::is_read_request`]) from a peer that may read but not
    /// write: exactly like [`receive`](Self::receive), except that what it claims to hold never
    /// advances `peer_vv` (a lying reader can't make our later deltas skip ops) and never mutates
    /// `image_answered` (so an untrusted reader can't poison image digest deduplication for real
    /// members). Anything that isn't a read request is ignored.
    pub fn receive_untrusted_read(&mut self, msg: SyncMsg) -> Applied {
        if !msg.is_read_request() {
            return Applied::default();
        }
        let saved_vv = self.peer_vv.clone();
        let saved_image_answered = self.image_answered.clone();
        let out = self.receive(msg);
        self.peer_vv = saved_vv;
        self.image_answered = saved_image_answered;
        out
    }

    /// Apply a message from a `Role::Drop` peer enforcing create/append-only semantics.
    ///
    /// - `WalFrames`: always allowed (WAL merge is strictly append-only); replies cleared.
    /// - `Lww` / `Record` / `BlobManifest`: create-only — rejected if
    ///   [`Self::path_exists_or_tombstoned`] is true.
    /// - `StratDelta`: image create-only — only for image paths and rejected if
    ///   [`Self::path_exists_or_tombstoned`] is true.
    /// - `StratAdvert { reply: false, .. }`: never creates state; returns empty [`Applied`].
    /// - `TextDelta`: rejected if tombstoned or held as a non-text kind. If the text doc
    ///   already exists, rejected if `origin` differs or if applying `ops` to a scratch copy
    ///   does not satisfy `after_text.starts_with(&before_text)`.
    /// - All other variants (`Delete`, `Restore`, `StratDelete`, `Hello`, `ScopedHello`,
    ///   `Resync`, `ResyncRequest`, `StateDigest`, `Version`,
    ///   `StratAdvert { reply: true, .. }`): rejected.
    ///
    /// Outbound replies are always cleared so a drop-only peer never receives state or
    /// resync prompts back.
    pub fn receive_drop(&mut self, msg: SyncMsg) -> Applied {
        if names_wal_path(&msg) {
            return Applied::default();
        }
        if msg.path().is_some_and(|p| !self.path_filter.allows_file(p)) {
            return Applied::default();
        }
        match msg {
            SyncMsg::WalFrames { path, frames } => {
                let mut out = self.remote_wal(path, frames);
                out.replies.clear();
                out
            }
            SyncMsg::Lww { ref path, .. } => {
                if is_image_path(path) || is_record_path(path) || self.path_exists_or_tombstoned(path) {
                    return Applied::default();
                }
                let mut out = self.receive(msg);
                out.replies.clear();
                out
            }
            SyncMsg::Record { ref path, .. } => {
                if !is_record_path(path) || self.path_exists_or_tombstoned(path) {
                    return Applied::default();
                }
                let mut out = self.receive(msg);
                out.replies.clear();
                out
            }
            SyncMsg::StratDelta { ref path, .. } => {
                if !is_image_path(path)
                    || self.tombs.contains_key(path)
                    || self.docs.contains_key(path)
                    || self.lww.contains_key(path)
                    || self.blob_manifests.contains_key(path)
                    || self.pending_blobs.contains_key(path)
                    || self.wals.contains_key(path)
                    || self.records.contains_key(path)
                    || self.images.get(path).is_some_and(TileImage::is_complete)
                {
                    return Applied::default();
                }
                let mut out = self.receive(msg);
                out.replies.clear();
                out
            }
            SyncMsg::StratAdvert { path, reply: false, .. } if is_image_path(&path) => {
                // `image_advert` never creates state; drop silently so no replies leak and
                // `image_answered` is not mutated.
                Applied::default()
            }
            SyncMsg::TextDelta { ref path, ref ops, ref origin, .. } => {
                if self.tombs.contains_key(path)
                    || self.lww.contains_key(path)
                    || self.blob_manifests.contains_key(path)
                    || self.pending_blobs.contains_key(path)
                    || self.images.contains_key(path)
                    || self.wals.contains_key(path)
                    || self.records.contains_key(path)
                {
                    return Applied::default();
                }
                if let Some(existing) = self.docs.get(path) {
                    let existing_origin = existing.origin();
                    if existing_origin.is_some() && *origin != existing_origin {
                        return Applied::default();
                    }
                    let mut probe = EgWalkerText::new(&self.agent);
                    if existing.op_count() > 0 && !probe.merge(&existing.encode_full()) {
                        return Applied::default();
                    }
                    if !probe.merge(ops) {
                        return Applied::default();
                    }
                    let before_text = existing.content();
                    let after_text = probe.content();
                    if !after_text.starts_with(&before_text) {
                        return Applied::default();
                    }
                } else {
                    let mut probe = EgWalkerText::new(&self.agent);
                    if !probe.merge(ops) {
                        return Applied::default();
                    }
                }
                let saved_vv = self.peer_vv.clone();
                let mut out = self.receive(msg);
                self.peer_vv = saved_vv;
                out.replies.clear();
                out
            }
            SyncMsg::BlobManifest { ref path, .. } => {
                if self.path_exists_or_tombstoned(path) {
                    return Applied::default();
                }
                let mut out = self.receive(msg);
                out.replies.clear();
                out
            }
            SyncMsg::StratAdvert { .. }
            | SyncMsg::StratDelete { .. }
            | SyncMsg::Delete { .. }
            | SyncMsg::Restore { .. }
            | SyncMsg::Hello { .. }
            | SyncMsg::ScopedHello { .. }
            | SyncMsg::Resync { .. }
            | SyncMsg::ResyncRequest
            | SyncMsg::StateDigest { .. }
            | SyncMsg::Version { .. } => Applied::default(),
        }
    }

    /// Shorthand for [`receive`](Self::receive) that DROPS removals and `save` — tests only; drivers
    /// use `receive`.
    pub fn apply(&mut self, msg: SyncMsg) -> (Option<(String, Vec<u8>)>, Vec<SyncMsg>) {
        let Applied { change, replies, .. } = self.receive(msg);
        let write = match change {
            Some(Change::Write { path, bytes }) => Some((path, bytes)),
            _ => None,
        };
        (write, replies)
    }

}

#[cfg(test)]
mod drop_tests {
    use super::*;

    #[test]
    fn receive_drop_lww_is_create_only() {
        let mut host = Syncer::new("host");
        let create = SyncMsg::Lww {
            path: "drop-1/file.bin".into(),
            version: 1,
            bytes: b"initial".to_vec(),
        };
        let out = host.receive_drop(create);
        assert!(matches!(
            out.change,
            Some(Change::Write { ref path, ref bytes }) if path == "drop-1/file.bin" && bytes == b"initial"
        ));
        assert!(out.replies.is_empty());
        assert!(host.path_exists_or_tombstoned("drop-1/file.bin"));

        // Overwrite with higher version must be rejected.
        let overwrite = SyncMsg::Lww {
            path: "drop-1/file.bin".into(),
            version: 99,
            bytes: b"pwned".to_vec(),
        };
        let out2 = host.receive_drop(overwrite);
        assert!(out2.change.is_none());
        assert!(out2.replies.is_empty());
        assert_eq!(host.lww.get("drop-1/file.bin").map(|(_, b)| b.as_slice()), Some(b"initial".as_slice()));
    }

    #[test]
    fn receive_drop_record_is_create_only() {
        let mut host = Syncer::new("host");
        let mut dropper = Syncer::new("dropper");
        let msg1 = dropper.local_record("drop-1/row.toml", b"title = \"first\"\n", 1000);
        let out1 = host.receive_drop(msg1);
        assert!(out1.change.is_some());
        assert!(out1.replies.is_empty());
        let saved_bytes = match out1.change {
            Some(Change::Write { bytes, .. }) => bytes,
            other => panic!("expected Write, got {other:?}"),
        };

        // Modifying or overwriting the same record must be rejected.
        let msg2 = dropper.local_record("drop-1/row.toml", b"title = \"overwritten\"\n", 2000);
        let out2 = host.receive_drop(msg2);
        assert!(out2.change.is_none());
        assert!(out2.replies.is_empty());
        let current = record::materialize(host.records.get("drop-1/row.toml").expect("record kept"));
        assert_eq!(current, saved_bytes);
    }

    #[test]
    fn receive_drop_text_is_create_and_append_only() {
        let mut host = Syncer::new("host");
        let mut dropper = Syncer::new("dropper");

        // 1. Create text file.
        let m1 = dropper.local_text("drop-1/note.txt", "hello").expect("m1");
        let out1 = host.receive_drop(m1);
        assert!(matches!(
            out1.change,
            Some(Change::Write { ref path, ref bytes }) if path == "drop-1/note.txt" && bytes == b"hello"
        ));
        assert!(out1.replies.is_empty());

        // 2. Append-only edit -> accepted.
        let m2 = dropper.local_text("drop-1/note.txt", "hello world").expect("m2");
        let out2 = host.receive_drop(m2);
        assert!(matches!(
            out2.change,
            Some(Change::Write { ref path, ref bytes }) if path == "drop-1/note.txt" && bytes == b"hello world"
        ));
        assert!(out2.replies.is_empty());

        // 3. Rogue edit deleting prefix / replacing content -> rejected.
        let m3 = dropper.local_text("drop-1/note.txt", "pwned").expect("m3");
        let out3 = host.receive_drop(m3);
        assert!(out3.change.is_none());
        assert!(out3.replies.is_empty());
        assert_eq!(host.docs.get("drop-1/note.txt").map(|d| d.content()), Some("hello world".into()));

        // 4. Rogue edit from independent origin -> rejected even if text starts with prefix.
        let mut rogue = Syncer::new("rogue-origin");
        let m4 = rogue.local_text("drop-1/note.txt", "hello world!!!").expect("m4");
        let out4 = host.receive_drop(m4);
        assert!(out4.change.is_none());
        assert!(out4.replies.is_empty());
        assert_eq!(host.docs.get("drop-1/note.txt").map(|d| d.content()), Some("hello world".into()));
    }

    #[test]
    fn receive_drop_wal_appends_monotonically() {
        let mut host = Syncer::new("host");
        let mut dropper = Syncer::new("dropper");

        let m1 = dropper.local_wal("drop-1/events.wal", &["event-1"]).expect("wal msg 1");
        let out1 = host.receive_drop(m1);
        assert!(out1.change.is_some());
        assert!(out1.replies.is_empty());

        let m2 = dropper.local_wal("drop-1/events.wal", &["event-2"]).expect("wal msg 2");
        let out2 = host.receive_drop(m2);
        assert!(out2.change.is_some());
        assert!(out2.replies.is_empty());

        let entries = host.wal_entries("drop-1/events.wal");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].payload, b"event-1");
        assert_eq!(entries[1].payload, b"event-2");
    }

    #[test]
    fn receive_drop_rejects_deletes_restores_and_reads() {
        let mut host = Syncer::new("host");
        let mut dropper = Syncer::new("dropper");
        let create = dropper.local_text("drop-1/a.txt", "keep me").expect("create");
        assert!(host.receive_drop(create).change.is_some());

        let del = dropper.local_delete("drop-1/a.txt").expect("delete msg");
        let out_del = host.receive_drop(del);
        assert!(out_del.change.is_none());
        assert!(out_del.replies.is_empty());

        let out_restore = host.receive_drop(SyncMsg::Restore {
            path: "drop-1/a.txt".into(),
            ids: vec![1],
        });
        assert!(out_restore.change.is_none());
        assert!(out_restore.replies.is_empty());

        let out_sdel = host.receive_drop(SyncMsg::StratDelete {
            path: "drop-1/a.txt".into(),
            ids: vec![1],
            seen: vec![],
        });
        assert!(out_sdel.change.is_none());
        assert!(out_sdel.replies.is_empty());

        let out_hello = host.receive_drop(SyncMsg::Hello {
            versions: vec![],
            lww_versions: vec![],
        });
        assert!(out_hello.change.is_none());
        assert!(out_hello.replies.is_empty());

        let out_resync = host.receive_drop(SyncMsg::Resync { path: "drop-1/a.txt".into() });
        assert!(out_resync.change.is_none());
        assert!(out_resync.replies.is_empty());

        // Original file is untouched.
        assert_eq!(host.docs.get("drop-1/a.txt").map(|d| d.content()), Some("keep me".into()));
    }

    #[test]
    fn receive_drop_rejects_tombstoned_paths() {
        let mut host = Syncer::new("host");
        host.local_text("drop-1/gone.txt", "old");
        host.local_delete("drop-1/gone.txt");
        assert!(host.path_exists_or_tombstoned("drop-1/gone.txt"));

        let mut dropper = Syncer::new("dropper");
        let text = dropper.local_text("drop-1/gone.txt", "revived").expect("text");
        assert!(host.receive_drop(text).change.is_none());

        let lww = SyncMsg::Lww {
            path: "drop-1/gone.txt".into(),
            version: 10,
            bytes: b"revived".to_vec(),
        };
        assert!(host.receive_drop(lww).change.is_none());
    }

    #[test]
    fn receive_drop_multichunk_image_completes_then_blocks_overwrite() {
        fn noise_png(w: u32, h: u32, seed: u32) -> Vec<u8> {
            let mut x = seed;
            let mut px = vec![0u8; (w * h * 4) as usize];
            for b in px.iter_mut() {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                *b = x as u8;
            }
            crate::file_types::binary::image::encode_rgba(w, h, &px)
        }

        let mut host = Syncer::new("host");
        let mut dropper = Syncer::new("dropper");
        let path = "drop-1/photo.png";
        let initial = noise_png(1024, 1024, 7);
        let chunks = dropper.local_image_outcome(path, &initial).msgs;
        assert!(
            chunks.len() >= 2,
            "expected multi-chunk StratDelta sequence, got {}",
            chunks.len()
        );

        let mut completed_writes = 0usize;
        for msg in chunks {
            let out = host.receive_drop(msg);
            assert!(out.replies.is_empty());
            if matches!(out.change, Some(Change::Write { path: ref p, .. }) if p == path) {
                completed_writes += 1;
            }
        }
        assert_eq!(completed_writes, 1, "multi-chunk dropped image must materialize once complete");
        let fp_after_create = host.images.get(path).expect("complete image").fingerprint();
        assert!(host.images.get(path).unwrap().is_complete());

        // Subsequent StratDelta attempting to overwrite the completed image must be rejected.
        let modified = noise_png(1024, 1024, 99);
        let overwrite_chunks = dropper.local_image_outcome(path, &modified).msgs;
        assert!(!overwrite_chunks.is_empty());
        for msg in overwrite_chunks {
            let out = host.receive_drop(msg);
            assert!(out.change.is_none());
            assert!(out.replies.is_empty());
        }
        assert_eq!(host.images.get(path).unwrap().fingerprint(), fp_after_create);
    }

    #[test]
    fn receive_drop_blob_manifest_is_create_only() {
        use crate::sync::blob::{BlobManifest, DEFAULT_CHUNK_SIZE};

        let make_manifest = |data: &[u8]| {
            let h = *blake3::hash(data).as_bytes();
            BlobManifest {
                file_hash: h,
                total_len: data.len() as u64,
                chunk_size: DEFAULT_CHUNK_SIZE,
                chunk_hashes: vec![h],
            }
        };

        let mut host = Syncer::new("host");
        let path = "drop-1/big.bin";
        let m1 = make_manifest(b"first-large-payload");
        let m2 = make_manifest(b"second-overwrite-payload");

        // 1. First create is accepted into pending_blobs with zero replies.
        let out1 = host.receive_drop(SyncMsg::BlobManifest {
            path: path.into(),
            version: 1,
            manifest: m1.clone(),
        });
        assert!(out1.replies.is_empty());
        assert!(host.is_blob_pending(path, 1, &m1.file_hash));

        // 2. Overwrite attempt while pending is rejected (still holds m1).
        let out2 = host.receive_drop(SyncMsg::BlobManifest {
            path: path.into(),
            version: 2,
            manifest: m2.clone(),
        });
        assert!(out2.replies.is_empty());
        assert!(host.is_blob_pending(path, 1, &m1.file_hash));
        assert!(!host.is_blob_pending(path, 2, &m2.file_hash));

        // 3. After materialization, overwrite attempt is still rejected.
        assert!(host.complete_blob_materialization(path, 1, m1.clone()));
        assert!(!host.pending_blobs().contains_key(path));
        let out3 = host.receive_drop(SyncMsg::BlobManifest {
            path: path.into(),
            version: 3,
            manifest: m2.clone(),
        });
        assert!(out3.replies.is_empty());
        assert!(!host.pending_blobs().contains_key(path));
        assert_eq!(
            host.blob_manifests().get(path).map(|(v, m)| (*v, m.file_hash)),
            Some((1, m1.file_hash))
        );

        // 4. Existing LWW file cannot be overwritten by a dropped BlobManifest.
        let lww_path = "drop-1/existing.bin";
        let _ = host.local_lww(lww_path, b"existing".to_vec(), 1);
        let out4 = host.receive_drop(SyncMsg::BlobManifest {
            path: lww_path.into(),
            version: 10,
            manifest: m2,
        });
        assert!(out4.replies.is_empty());
        assert!(!host.pending_blobs().contains_key(lww_path));
    }
}
