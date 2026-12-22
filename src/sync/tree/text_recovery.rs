use std::collections::HashSet;
use std::path::Path;

use riftpipe_core::sync::recovery::{
    active_cuts_for_plan, analyze_checkout, decide_follow_up, decide_observation,
    draft_has_stale_cuts, is_ordinary_inbound_merge, plan_text_draft, restore_over_empty_intent,
    CheckoutObservation, DraftTextInput, FollowUpDecision, Lookup, ObserveDecision, ReadyFence,
    RecoveryState, TextDraft, VisibleBase,
};
use riftpipe_core::sync::SyncMsg;

use crate::sync::recovery;
use crate::sync::recovery::Barrier;

use super::fs_watch::{escapes, hidden, prune_empty_dirs, record_path, SYNC_DIR};
use super::TreePeer;

enum TextAdmissionBase {
    Observed(VisibleBase),
    EmptyOverTomb,
}

impl TreePeer {
    /// Hold the directory lock across auth restore, startup actions and the mesh loop.
    pub fn lock_mesh_tree(&mut self, dir: &Path) -> std::io::Result<()> {
        if self.mesh_lock.is_none() {
            let state = self.state_dir(dir);
            self.mesh_lock = Some(crate::sync::control::lock_peer(state)
                .ok_or_else(|| recovery::storage_error(format!("cannot lock mesh tree {}", state.display())))?);
        }
        Ok(())
    }

    /// Open a checkout namespace under the shared writer lock, before reading or advertising it.
    pub fn lock_recovery_namespace(&mut self, dir: &Path) -> std::io::Result<()> {
        self.lock_mesh_tree(dir)?;
        recovery::check_other_namespaces(&self.state_dir(dir).join(SYNC_DIR), Some(&self.records_dir(dir)))?;
        self.lock_late(dir)
    }

    #[cfg_attr(not(feature = "mesh"), allow(dead_code))]
    pub(crate) fn mesh_status_lock(&self) -> std::io::Result<Option<std::fs::File>> {
        self.mesh_lock.as_ref().map(std::fs::File::try_clone).transpose()
    }

    pub(super) fn load_recovery(&self, dir: &Path) -> std::io::Result<RecoveryState> {
        #[cfg(test)]
        self.text.journal_loads.set(self.text.journal_loads.get() + 1);
        recovery::load(&self.records_dir(dir), self.auth.topic().unwrap_or_default(), self.device_id().unwrap_or_default())
    }

    pub(super) fn lock_late(&mut self, dir: &Path) -> std::io::Result<()> {
        if self.late_lock.is_some() {
            return Ok(());
        }
        self.late_lock = Some(recovery::lock(&self.records_dir(dir))?);
        Ok(())
    }

    // Called only after authoritative auth was loaded or successfully persisted.
    pub(super) fn drop_regranted_cuts(&mut self, dir: &Path) -> std::io::Result<()> {
        let mut state = self.load_recovery(dir)?;
        let granted: Vec<_> = state.cuts().iter().filter(|(d, _)| self.auth.trust().is_authorized(d))
            .map(|(d, c)| (*d, c.revoke_id)).collect();
        if !granted.is_empty() {
            for (device, id) in granted {
                state.drop_cut(&device, id);
            }
            recovery::save(&self.records_dir(dir), &state)?;
        }
        Ok(())
    }

    pub(super) fn text_state(&mut self, dir: &Path) -> std::io::Result<RecoveryState> {
        self.text.checkout_root.get_or_insert_with(|| dir.to_path_buf());
        if self.recovery_auth_blocked {
            self.request_rescan();
            return Err(recovery::storage_error("waiting for prepared revoke to resolve"));
        }
        let state = (|| {
            self.lock_late(dir)?;
            let state = self.load_recovery(dir)?;
            let holds = recovery::load_checkout_holds(&self.records_dir(dir))?;
            Ok::<_, std::io::Error>((state, holds))
        })();
        match state {
            Ok((state, holds)) => {
                if self.text.sync_loaded_state(&state, holds) {
                    self.request_rescan();
                }
                Ok(state)
            }
            Err(e) => {
                if self.text.mark_unknown() {
                    eprintln!("[recovery] {}: {e} — holding managed text", dir.display());
                }
                Err(e)
            }
        }
    }

    pub(super) fn held_checkout_alias(&self, dir: &Path, path: &str) -> bool {
        !escapes(path) && !hidden(path) && self.text.blocks_alias(dir, path)
    }

    pub(super) fn publishable(&self, msg: SyncMsg) -> Option<SyncMsg> {
        msg.without_blocked_paths(|path| self.text.blocks(path))
    }

    /// Filter an outbound [`SyncMsg`] for both text-recovery holds and this peer's [`SyncMode`].
    pub(super) fn publishable_outbound(&self, msg: SyncMsg) -> Option<SyncMsg> {
        let msg = self.publishable(msg)?;
        self.mode.filter_outbound(msg)
    }

    fn block_text(&mut self, path: &str, error: std::io::Error) {
        if self.text.mark_blocked(path) {
            eprintln!("[recovery] {path}: {error} — holding this path");
        }
    }

    fn release_text(&mut self, path: &str, mut replies: Vec<SyncMsg>) -> Vec<SyncMsg> {
        if self.text.release(path) {
            replies.push(SyncMsg::Resync { path: path.into() });
        }
        replies
    }

    fn retry_text(&mut self, dir: &Path, path: &str, state: &mut RecoveryState) -> std::io::Result<Vec<SyncMsg>> {
        loop {
            if !self.install_text_intent(dir, path, state)? {
                return Ok(Vec::new());
            }
            if self.draft_confirmed_delete(path, state)? {
                continue;
            }
            let mut empty_over_tomb = false;
            if self.text.follow_up.contains(path) {
                if !self.mode.allows_outbound_path(path) {
                    self.text.follow_up.remove(path);
                } else {
                    // A metadata-only commit did not touch the file. Admit a recreation
                    // as a separate intent, without releasing this path between commits.
                    let (observed, obs) = self.observe_checkout(dir, path)?;
                    match decide_follow_up(observed.as_deref(), &obs, self.text.confirmed_missing.contains(path)) {
                        FollowUpDecision::BlockEmptyOverTomb => {
                            empty_over_tomb = true;
                        }
                        FollowUpDecision::DraftSavedSnapshot => {
                            let text = observed.as_deref().expect("snapshot requires observed file");
                            if let TextDraft::Planned(next) = self.plan_text(path, state, obs.base, DraftTextInput::SavedSnapshot(text))? {
                                self.text.follow_up.remove(path);
                                self.text.drafts.insert(path.into(), *next);
                                continue;
                            }
                            self.note_installed(path, observed.as_deref());
                        }
                        FollowUpDecision::DraftSavedDelete => {
                            if let TextDraft::Planned(next) = self.plan_text(path, state, obs.base, DraftTextInput::SavedDelete)? {
                                self.text.follow_up.remove(path);
                                self.text.drafts.insert(path.into(), *next);
                                continue;
                            }
                            self.note_installed(path, observed.as_deref());
                        }
                        FollowUpDecision::AwaitingConfirmedRemoval => {
                            return Err(recovery::storage_error("waiting for confirmed local removal"));
                        }
                        FollowUpDecision::Clean => {
                            self.note_installed(path, observed.as_deref());
                        }
                    }
                    self.text.follow_up.remove(path);
                }
            }
            // A revoke can snapshot the old committed view while this merge is
            // blocked. The durable hold survives until this checked scan finds
            // no compensation needed, even across another Finished -> Plan gap.
            if !state.cuts().is_empty() {
                let visible = self.syncer.committed_text_base(path);
                // The normal admission filter uses live trust. A re-grant does not
                // discharge this hold until its cut has been durably removed.
                let draft = plan_text_draft(
                    &mut self.syncer, path, visible, DraftTextInput::StartupScan, state.cuts(),
                    self.auth.identity().is_some(), rand::random(), &mut self.rebirths, true, None,
                ).map_err(recovery::storage_error)?;
                if let TextDraft::Planned(next) = draft {
                    self.text.drafts.insert(path.into(), *next);
                    continue;
                }
            }
            let records = self.records_dir(dir);
            self.text.complete_checkout_hold(&records, path)?;
            if empty_over_tomb {
                // The intent is durably finished, but the empty file is not a save.
                // Keep publication held without preventing a later valid Restore.
                self.text.reserved.remove(path);
                self.block_text(path, recovery::storage_error("empty checkout over an active tomb"));
                return Ok(Vec::new());
            }
            return Ok(self.release_text(path, self.syncer.current_path_reply(path)));
        }
    }

    fn install_text_intent(&mut self, dir: &Path, path: &str, state: &mut RecoveryState) -> std::io::Result<bool> {
        let records = self.records_dir(dir);
        let record = record_path(&records, path);
        let full = recovery::tree_path(dir, path)?;
        if state.text_intents().contains_key(path) {
            self.text.drafts.remove(path); // the previous intent write may have completed
        } else if let Some(draft) = self.text.drafts.get(path) {
            if draft_has_stale_cuts(draft, state) {
                self.text.note_draft_stale_cuts(path);
                return Ok(false);
            }
            state.plan(draft.clone()).map_err(recovery::storage_error)?;
            self.text.checkpoint(path, Barrier::WriteIntent)?;
            recovery::save(&records, state)?;
            self.text.note_intent_planned(path);
            self.text.checkpoint(path, Barrier::Planned)?;
        }
        let was_reserved = self.text.reserved.contains(path);
        let guard = self.late_lock.as_ref().ok_or_else(|| recovery::storage_error("recovery lock not held"))?;
        let fence = ReadyFence::new(guard);
        let committed = self.text.resume(&records, &record, &full, path, state, self.syncer.agent(), &fence)?;
        if let Some(done) = committed {
            self.syncer.import_committed_text(&done.record).map_err(recovery::storage_error)?;
            if let Some(installed) = done.projection {
                self.note_installed(path, installed.text.as_deref());
                if installed.observe_again {
                    self.text.follow_up.insert(path.into());
                }
                if installed.text.is_some() {
                    println!("SYNCED:{path}");
                } else {
                    if !installed.observe_again && !self.is_single_file_target() {
                        prune_empty_dirs(&full, dir);
                    }
                    println!("DELETED:{path}");
                }
            } else {
                self.note_installed(path, None);
                self.text.follow_up.insert(path.into());
            }
        } else if was_reserved {
            // Finish may have replaced the journal but returned an ambiguous sync result.
            recovery::sync_dir(&records)?;
            self.hydrate_text(dir, path, true)?;
            self.text.follow_up.insert(path.into());
        }
        Ok(true)
    }

    pub(super) fn note_installed(&mut self, path: &str, text: Option<&str>) {
        self.failed_writes.remove(path);
        self.failed_removes.remove(path);
        self.text.confirmed_missing.remove(path);
        if let Some(text) = text {
            self.missing.remove(path);
            self.seen.insert(path.into(), *blake3::hash(text.as_bytes()).as_bytes());
        } else {
            self.seen.remove(path);
            self.seen_stat.remove(path);
        }
    }

    fn hydrate_text(&mut self, dir: &Path, path: &str, finishing: bool) -> std::io::Result<()> {
        match recovery::read_record(&record_path(&self.records_dir(dir), path), path) {
            Lookup::Found(rec) => {
                if !finishing && self.syncer.durable(path).is_some_and(|live| live != rec) {
                    return Err(recovery::storage_error("canonical record contradicts committed history"));
                }
                self.syncer.import_committed_text(&rec).map_err(recovery::storage_error)
            }
            Lookup::Missing if !finishing && self.syncer.durable(path).is_none() => Ok(()),
            Lookup::Missing => Err(recovery::storage_error("committed text record disappeared")),
            Lookup::Unreadable(e) => Err(recovery::storage_error(e)),
        }
    }

    fn plan_text(
        &mut self, path: &str, state: &RecoveryState, visible: VisibleBase, input: DraftTextInput<'_>,
    ) -> std::io::Result<TextDraft> {
        let cuts = active_cuts_for_plan(state, |d| self.auth.trust().is_authorized(d));
        plan_text_draft(
            &mut self.syncer, path, visible, input, &cuts, self.auth.identity().is_some(),
            rand::random(), &mut self.rebirths, true, None,
        ).map_err(recovery::storage_error)
    }

    fn draft_text(
        &mut self, dir: &Path, path: &str, state: &mut RecoveryState, visible: VisibleBase, input: DraftTextInput<'_>,
    ) -> std::io::Result<Vec<SyncMsg>> {
        let inbound = matches!(input, DraftTextInput::Admitted(_));
        let delete = matches!(input, DraftTextInput::Admitted(SyncMsg::Delete { .. }));
        match self.plan_text(path, state, visible, input)? {
            TextDraft::Planned(intent) => {
                let ordinary_merge = is_ordinary_inbound_merge(inbound, delete, &intent)
                    .then(|| intent.initial().clone());
                self.text.drafts.insert(path.into(), *intent);
                let replies = self.retry_text(dir, path, state)?;
                if ordinary_merge.is_some() && self.syncer.durable(path) == ordinary_merge {
                    return Ok(replies.into_iter().filter(SyncMsg::is_read_request).collect());
                }
                Ok(replies)
            }
            TextDraft::Unchanged { replies } => Ok(self.release_text(path, replies)),
            TextDraft::CreateUntrackedEmpty | TextDraft::RemoveUntrackedEmpty => {
                Err(recovery::storage_error("native saves are already visible"))
            }
        }
    }

    fn observe_checkout(&self, dir: &Path, path: &str) -> std::io::Result<(Option<String>, CheckoutObservation)> {
        let full = recovery::tree_path(dir, path)?;
        let observed = recovery::observed_text(recovery::read_text(&full))?;
        let record = self.syncer.durable(path);
        let obs = analyze_checkout(&self.syncer, path, record.as_ref(), observed.as_deref())
            .map_err(recovery::storage_error)?;
        Ok((observed, obs))
    }

    #[cfg(test)]
    pub(super) fn text_observation(&self, dir: &Path, path: &str) -> std::io::Result<(Option<String>, VisibleBase, bool)> {
        let (observed, obs) = self.observe_checkout(dir, path)?;
        Ok((observed, obs.base, obs.differs))
    }

    fn draft_confirmed_delete(&mut self, path: &str, state: &RecoveryState) -> std::io::Result<bool> {
        if !self.text.confirmed_deletes.contains(path) { return Ok(false); }
        // Exact redo is imported first; use that committed base, not a recreation
        // that may already be visible after the second missing stat.
        let base = self.syncer.committed_text_base(path);
        let draft = self.plan_text(path, state, base, DraftTextInput::SavedDelete)?;
        self.text.confirmed_deletes.remove(path);
        if let TextDraft::Planned(intent) = draft {
            self.text.drafts.insert(path.into(), *intent);
            return Ok(true);
        }
        Ok(false)
    }

    // Observe the user's saved checkout before an inbound mutation, including unreported saves.
    fn observe_text(
        &mut self, dir: &Path, path: &str, state: &mut RecoveryState, startup: bool, incoming_restore: bool,
    ) -> std::io::Result<(Vec<SyncMsg>, TextAdmissionBase)> {
        self.hydrate_text(dir, path, false)?;
        let mut replies = Vec::new();
        if self.draft_confirmed_delete(path, state)? {
            replies.extend(self.retry_text(dir, path, state)?);
        }
        let (observed, obs) = self.observe_checkout(dir, path)?;
        let mut base = obs.base.clone();
        let untracked_empty = base == VisibleBase::EmptyUntracked;
        let decision = decide_observation(
            observed.as_deref(),
            &obs,
            incoming_restore,
            !startup,
            self.text.confirmed_missing.contains(path),
            startup || self.text.blocked.contains(path),
        );
        let observed_replies;
        match decision {
            ObserveDecision::EmptyOverTomb => {
                // Don't submit an empty saved edit over an active tomb. Only a checked
                // metadata Restore can pass; it commits the absence before reobservation.
                return Ok((replies, TextAdmissionBase::EmptyOverTomb));
            }
            ObserveDecision::DraftSavedSnapshot => {
                let text = observed.as_deref().expect("snapshot requires observed file");
                observed_replies = self.draft_text(dir, path, state, base.clone(), DraftTextInput::SavedSnapshot(text))?;
                base = self.syncer.committed_text_base(path);
            }
            ObserveDecision::DraftSavedDelete => {
                observed_replies = self.draft_text(dir, path, state, base, DraftTextInput::SavedDelete)?;
                base = self.syncer.committed_text_base(path);
            }
            ObserveDecision::AwaitingConfirmedRemoval => {
                return Err(recovery::storage_error("waiting for confirmed local removal"));
            }
            ObserveDecision::StartupScan => {
                self.note_installed(path, observed.as_deref());
                observed_replies = self.draft_text(dir, path, state, base.clone(), DraftTextInput::StartupScan)?;
                base = self.syncer.committed_text_base(path);
                if base == VisibleBase::Missing && untracked_empty {
                    base = VisibleBase::EmptyUntracked;
                }
            }
            ObserveDecision::Clean => {
                self.note_installed(path, observed.as_deref());
                observed_replies = self.release_text(path, Vec::new());
            }
        }
        replies.extend(observed_replies);
        Ok((replies, TextAdmissionBase::Observed(base)))
    }

    fn restore_over_empty(
        &mut self, dir: &Path, path: &str, state: &mut RecoveryState, msg: SyncMsg,
    ) -> std::io::Result<Vec<SyncMsg>> {
        let draft = self.plan_text(path, state, VisibleBase::Missing, DraftTextInput::Admitted(msg))?;
        let intent = restore_over_empty_intent(draft).map_err(recovery::storage_error)?;
        self.text.drafts.insert(path.into(), intent);
        self.retry_text(dir, path, state)
    }

    pub(super) fn text_busy(&self, path: &str) -> bool {
        self.text.is_busy(path)
    }

    pub(super) fn local_text_change(&mut self, dir: &Path, path: &str) -> Vec<SyncMsg> {
        if !self.allows_target_rel(path) {
            return Vec::new();
        }
        self.retry_or_observe_text(dir, path, false)
    }

    pub(super) fn retry_or_observe_text(&mut self, dir: &Path, path: &str, startup: bool) -> Vec<SyncMsg> {
        let Ok(mut state) = self.text_state(dir) else { return Vec::new() };
        match self.retry_or_observe_text_with_state(dir, path, startup, &mut state) {
            Ok(msgs) => msgs,
            Err(e) => {
                self.block_text(path, e);
                Vec::new()
            }
        }
    }

    fn retry_or_observe_text_with_state(
        &mut self, dir: &Path, path: &str, startup: bool, state: &mut RecoveryState,
    ) -> std::io::Result<Vec<SyncMsg>> {
        if self.text_busy(path) {
            self.retry_text(dir, path, state)
        } else {
            self.text.follow_up.remove(path);
            self.observe_text(dir, path, state, startup, false).map(|(msgs, _)| msgs)
        }
    }

    pub(super) fn seed_text(&mut self, dir: &Path, path: &str, journal: &mut Option<RecoveryState>) {
        if journal.is_none() {
            *journal = self.text_state(dir).ok();
        }
        if let Some(state) = journal {
            if let Err(e) = self.retry_or_observe_text_with_state(dir, path, true, state) {
                // A failed transition may leave the snapshot ahead of disk, or the replace
                // may have landed despite the error. Reload both journal and holds next time.
                *journal = None;
                self.block_text(path, e);
            }
        }
    }
    /// Hydrate an already-committed text record on startup without ingesting local-only `.md`
    /// files or drafting offline edits/deletes. Used for non-allow-listed paths on a sink peer.
    pub(super) fn seed_text_readonly(&mut self, dir: &Path, path: &str) {
        if let Err(e) = self.hydrate_text(dir, path, false) {
            self.block_text(path, e);
            return;
        }
        if self.syncer.durable(path).is_some() {
            if let Ok(full) = recovery::tree_path(dir, path) {
                if let Ok(observed) = recovery::observed_text(recovery::read_text(&full)) {
                    self.note_installed(path, observed.as_deref());
                }
            }
        }
    }


    pub(super) fn apply_text(&mut self, dir: &Path, path: &str, msg: SyncMsg) -> Vec<SyncMsg> {
        if !self.allows_target_rel(path) {
            return Vec::new();
        }
        self.syncer.set_defer_conflicts(self.defer_conflicts_for(Some(path)));
        let Ok(mut state) = self.text_state(dir) else {
            self.text.deferred.insert(path.into());
            return Vec::new();
        };
        let incoming_restore = matches!(msg, SyncMsg::Restore { .. });
        let mut replies = Vec::new();
        if self.text_busy(path) {
            self.text.deferred.insert(path.into());
            replies = self.retry_or_observe_text(dir, path, false);
            if !self.text.can_retry_restore_over_empty_tomb(path, incoming_restore, self.syncer.is_tombstoned(path)) {
                return replies;
            }
            // A finished delete may still be holding an untracked empty checkout.
            // Re-open the latest journal before admitting the Restore that can unblock it.
            let Ok(current) = self.text_state(dir) else { return replies };
            state = current;
        }
        let base = match self.observe_text(dir, path, &mut state, false, incoming_restore) {
            Ok((observed, base)) => { replies.extend(observed); base }
            Err(e) => {
                self.block_text(path, e);
                self.text.deferred.insert(path.into());
                return replies;
            }
        };
        let empty_over_tomb = matches!(base, TextAdmissionBase::EmptyOverTomb);
        let admitted = match base {
            TextAdmissionBase::Observed(base) => self.draft_text(dir, path, &mut state, base, DraftTextInput::Admitted(msg)),
            TextAdmissionBase::EmptyOverTomb => self.restore_over_empty(dir, path, &mut state, msg),
        };
        match admitted {
            Ok(msgs) => replies.extend(msgs),
            Err(e) => {
                if self.text_busy(path) || empty_over_tomb {
                    self.block_text(path, e);
                } else {
                    eprintln!("[recovery] ignored text mutation for {path}: {e}");
                }
            }
        }
        replies
    }

    pub(super) fn text_retry_paths(&self) -> HashSet<String> {
        self.text.retry_paths().into_iter().collect()
    }

    pub(super) fn confirm_text_removal(&mut self, dir: &Path, path: &str) -> Vec<SyncMsg> {
        self.text.confirmed_missing.insert(path.to_owned());
        // A first create may not be in the committed view yet. Only its checked
        // install (not merely a staged candidate) proves there was a checkout.
        if !self.seen.contains_key(path)
            && !matches!(self.syncer.committed_text_base(path), VisibleBase::Present { .. })
        {
            let installed = (|| {
                let state = self.text_state(dir)?;
                let Some(intent) = state.text_intents().get(path) else { return Ok(false) };
                recovery::installed_text_checkout(&recovery::tree_path(dir, path)?, intent)
            })();
            if !installed.unwrap_or(false) {
                return Vec::new();
            }
        }
        self.text.confirmed_deletes.insert(path.to_owned());
        if self.text_busy(path) {
            Vec::new()
        } else {
            self.local_text_change(dir, path)
        }
    }
}
