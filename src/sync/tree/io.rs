use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use riftpipe_core::sync::recovery::valid_text_path;
use riftpipe_core::sync::{
    is_record_path, is_text_path, is_wal_path, Applied, BlobManifest, Change, DurableKind,
    DurablePath, Restored, SyncMsg, DEFAULT_CHUNK_SIZE,
};

use crate::sync::recovery;

use super::fs_watch::{
    escapes, hidden, load_records, now_ms, prune_empty_dirs, record_path, rel_of_entry,
    scan_files_filtered, scan_files_filtered_under, scan_target_filtered,
};
use super::{SeenFileStat, TreePeer, WalFileState};

/// Verify that `rel` stays strictly inside `dir` and does not traverse any symlink
/// along any existing prefix component or target path.
pub(crate) fn safe_drop_target_path(dir: &Path, rel: &str) -> bool {
    if rel.is_empty() || escapes(rel) || rel.contains('\0') {
        return false;
    }
    let Ok(canonical_root) = std::fs::canonicalize(dir) else {
        return false;
    };
    let mut cur = dir.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            std::path::Component::Normal(c) => {
                cur.push(c);
                match std::fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() {
                            return false;
                        }
                        if let Ok(resolved) = std::fs::canonicalize(&cur) {
                            if !resolved.starts_with(&canonical_root) {
                                return false;
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return false,
                }
            }
            _ => return false,
        }
    }
    true
}

impl TreePeer {
    /// The push decision for one local file, shared by every driver (link +
    /// mesh): skip dot-paths, non-files, and content whose hash we've already
    /// pushed or persisted; otherwise record the hash and produce the outgoing
    /// message (`.wal` → its new frames, `.md` → text CRDT, `.png` → tile image, else LWW
    /// stamped with wall-clock ms). A `.wal` file with raw (unframed) lines is rewritten
    /// with them framed.
    pub(crate) fn local_change(&mut self, path: &Path, dir: &Path) -> Option<SyncMsg> {
        self.local_changes(path, dir).into_iter().next()
    }

    /// [`local_change`](Self::local_change) with every message it produces — a big image push
    /// is several patches. Drivers send all of them.
    pub(crate) fn local_changes(&mut self, path: &Path, dir: &Path) -> Vec<SyncMsg> {
        let Some(rel) = self.rel_of(path, dir) else { return Vec::new() };
        if !self.allows_path(&rel) || !self.mode.allows_outbound_path(&rel) {
            return Vec::new();
        }
        self.local_changes_for_rel(path, dir, rel)
    }

    fn local_changes_for_rel(&mut self, path: &Path, dir: &Path, rel: String) -> Vec<SyncMsg> {
        self.local_changes_for_rel_at(path, dir, rel, std::time::SystemTime::now())
    }

    #[cfg(test)]
    pub(crate) fn local_changes_at(
        &mut self,
        path: &Path,
        dir: &Path,
        now: std::time::SystemTime,
    ) -> Vec<SyncMsg> {
        let Some(rel) = self.rel_of(path, dir) else { return Vec::new() };
        if !self.allows_path(&rel) || !self.mode.allows_outbound_path(&rel) {
            return Vec::new();
        }
        self.local_changes_for_rel_at(path, dir, rel, now)
    }

    fn local_changes_for_rel_at(
        &mut self,
        path: &Path,
        dir: &Path,
        rel: String,
        now: std::time::SystemTime,
    ) -> Vec<SyncMsg> {
        if self.held_checkout_alias(dir, &rel)
            || (self.text.unknown && !is_text_path(&rel) && self.text.blocks(&rel))
        {
            return Vec::new();
        }
        if is_text_path(&rel) {
            return if valid_text_path(&rel) { self.local_text_change(dir, &rel) } else { Vec::new() };
        }
        let Ok(meta) = std::fs::metadata(path) else {
            return Vec::new();
        };
        if !meta.is_file() {
            return Vec::new();
        }
        let cur_stat = SeenFileStat::from_meta(&meta);
        if !self.failed_writes.contains(&rel)
            && !self.failed_removes.contains(&rel)
            && self.seen.contains_key(&rel)
        {
            if let (Some(cached), Some(cur)) = (self.seen_stat.get(&rel), cur_stat.as_ref()) {
                if cached.can_skip(cur, now) {
                    #[cfg(test)]
                    {
                        self.stat_skip_hits += 1;
                    }
                    return Vec::new();
                }
            }
        }
        let blob_eligible = !is_wal_path(&rel)
            && !is_record_path(&rel)
            && !riftpipe_core::sync::is_image_path(&rel);
        if blob_eligible && meta.len() > self.syncer.large_file_threshold() {
            return self.local_blob_change(path, dir, rel, Some(&meta));
        }
        let Ok(bytes) = std::fs::read(path) else { return Vec::new() };
        // Guard against TOCTOU when a concurrent non-atomic write (e.g. `std::fs::write`)
        // grows past `large_file_threshold()` between `metadata()` and `read()`: never emit
        // an inline `SyncMsg::Lww` (or poison `self.seen` with its hash) for an over-threshold
        // file.
        if blob_eligible && bytes.len() as u64 > self.syncer.large_file_threshold() {
            return self.local_blob_change(path, dir, rel, None);
        }
        let hash = *blake3::hash(&bytes).as_bytes();
        // Same content we last pushed or persisted (remote-write echo / no-op event).
        if self.seen.get(&rel) == Some(&hash) {
            if meta.len() == bytes.len() as u64 {
                self.set_seen_stat(&rel, Some(&meta));
            } else {
                self.seen_stat.remove(&rel);
            }
            return Vec::new();
        }
        // A local edit of a file whose remote delete is still being retried: the edit wins, so
        // the retry must never remove it.
        self.failed_removes.remove(&rel);
        if is_wal_path(&rel) {
            if self.failed_writes.contains(&rel) {
                return self.write_wal_merged(dir, rel, None).into_iter().collect();
            }
            let bytes_len = bytes.len() as u64;
            let Ok(text) = String::from_utf8(bytes) else {
                eprintln!("[tree] {rel}: a .wal log must be UTF-8 lines — ignored");
                self.wal_state.remove(&rel);
                if meta.len() == bytes_len {
                    self.set_seen_stat(&rel, Some(&meta));
                } else {
                    self.seen_stat.remove(&rel);
                }
                self.seen.insert(rel, hash);
                return Vec::new();
            };
            let obs = self.syncer.wal_observe(&rel, &text);
            if obs.rejected > 0 {
                eprintln!(
                    "[tree] {rel}: dropped {} line(s) over {} bytes",
                    obs.rejected,
                    riftpipe_core::file_types::wal::WAL_MAX_PAYLOAD
                );
            }
            if obs.junk > 0 {
                eprintln!(
                    "[tree] {rel}: dropped {} malformed @ line(s) — escape a payload starting with @ as \\@",
                    obs.junk
                );
            }
            if obs.rewrite {
                self.write_wal_file(dir, &rel, obs.text.as_bytes());
            } else {
                let valid_meta = verified_read_meta(Some(&meta), text.len());
                self.wal_state.insert(rel.clone(), WalFileState::from_bytes(text.as_bytes(), valid_meta));
                self.seen.insert(rel.clone(), hash);
                self.set_seen_stat(&rel, valid_meta);
            }
            self.save_record(dir, &rel); // durable() is None for .wal: drops any pre-v7 record
            return obs.msg.into_iter().collect();
        }
        self.failed_writes.remove(&rel);
        let bytes_len = bytes.len() as u64;
        let mut write_back = None;
        let msgs = if riftpipe_core::sync::is_image_path(&rel) {
            let out = self.syncer.local_image_outcome(&rel, &bytes);
            self.note_decodable(&rel, !(out.undecodable && !bytes.is_empty()));
            write_back = out.write_back;
            out.msgs
        } else {
            vec![self.syncer.local_lww(&rel, bytes, now_ms())]
        };
        self.seen.insert(rel.clone(), hash);
        if meta.len() == bytes_len {
            self.set_seen_stat(&rel, Some(&meta));
        } else {
            self.seen_stat.remove(&rel);
        }
        self.save_record(dir, &rel);
        if let Some(merged) = write_back {
            // A stale copy (it predates tiles a peer's merge replaced): those tiles weren't taken
            // as edits — put the merged image back on disk.
            eprintln!("[tree] {rel}: kept tiles merged from peers over an older copy");
            self.write_merged(dir, rel.clone(), merged);
        }
        msgs
    }

    fn local_blob_change(
        &mut self,
        path: &Path,
        dir: &Path,
        rel: String,
        meta: Option<&std::fs::Metadata>,
    ) -> Vec<SyncMsg> {
        let Ok(manifest) = hash_file_streaming(path, DEFAULT_CHUNK_SIZE) else {
            return Vec::new();
        };
        let hash = manifest.file_hash;
        if self.seen.get(&rel) == Some(&hash) {
            if meta.is_some_and(|m| m.len() == manifest.total_len) {
                self.set_seen_stat(&rel, meta);
            } else {
                self.seen_stat.remove(&rel);
            }
            return Vec::new();
        }
        self.failed_removes.remove(&rel);
        self.failed_writes.remove(&rel);
        let total_len = manifest.total_len;
        let msgs: Vec<SyncMsg> =
            self.syncer.record_local_blob(&rel, manifest, now_ms()).into_iter().collect();
        self.seen.insert(rel.clone(), hash);
        if meta.is_some_and(|m| m.len() == total_len) {
            self.set_seen_stat(&rel, meta);
        } else {
            self.seen_stat.remove(&rel);
        }
        self.save_record(dir, &rel);
        msgs
    }

    /// Track whether `rel`'s file is a decodable PNG, warning on each change.
    fn note_decodable(&mut self, rel: &str, decodable: bool) {
        if decodable {
            if self.undecodable.remove(rel) {
                eprintln!("[tree] {rel}: a decodable PNG again — syncing");
            }
        } else if self.undecodable.insert(rel.to_string()) {
            eprintln!(
                "[tree] {rel}: not a decodable PNG (≤16384 px a side, ≤16.7 MP, not animated) — not synced; \
                 peers' edits won't overwrite it until it decodes again"
            );
        }
    }

    /// Write `rel`'s durable sync record under [`records_dir`](Self::records_dir), replacing any
    /// existing one for that path (tmp file + rename, so a crash never leaves a
    /// half-written record), or remove it when `rel` no longer has durable state (a
    /// `Deleted` record with no tombstone doc is still a record — only a dropped
    /// tombstone, which can't happen here, has none). Call after every local change or
    /// persisted merge.
    pub(super) fn save_record(&mut self, dir: &Path, rel: &str) {
        debug_assert!(!is_text_path(rel), "managed text records go through recovery");
        self.write_durable_record(dir, rel);
    }

    fn write_durable_record(&self, dir: &Path, rel: &str) {
        let records = self.records_dir(dir);
        let path = record_path(&records, rel);
        let Some(rec) = self.syncer.durable(rel) else {
            let _ = std::fs::remove_file(&path);
            return;
        };
        if let Err(e) = recovery::write_private(&path, &postcard::to_allocvec(&rec).expect("encode durable record")) {
            eprintln!("[tree] saving {rel}'s record: {e}");
        }
    }

    /// Apply one remote message: merge, report any newly-parked paths, and land the result on
    /// disk under `dir` (refusing escaping paths AND dot-paths from the wire — `.site` and friends
    /// are machine-local and must not be touched). Prints `SYNCED:{path}` on a persisted write and
    /// `DELETED:{path}` on a persisted remove. A failed write or remove is retried before every
    /// later apply. Returns the replies to send back out.
    pub(crate) fn apply_and_persist(&mut self, msg: SyncMsg, dir: &Path) -> Vec<SyncMsg> {
        let Some(msg) = self.mode.filter_inbound(msg) else {
            return Vec::new();
        };
        let target = msg.path().map(str::to_owned);
        if target.as_deref().is_some_and(|p| !self.allows_path(p)) {
            return Vec::new();
        }
        // Check before retrying: a successful redo could release the original name
        // during this call, but this alias was not a separate checkout on arrival.
        let alias = target.as_deref().is_some_and(|p| self.held_checkout_alias(dir, p));
        let mut replies = self.retry_tick(dir, target.as_deref().filter(|p| is_text_path(p)));
        if alias || target.as_deref().is_some_and(|p| self.held_checkout_alias(dir, p)) {
            return replies;
        }
        if let Some(path) = target.as_deref().filter(|p| is_text_path(p)) {
            if valid_text_path(path) {
                match msg {
                    SyncMsg::TextDelta { .. } | SyncMsg::Delete { .. } | SyncMsg::Restore { .. } => {
                        replies.extend(self.apply_text(dir, path, msg));
                    }
                    SyncMsg::Resync { .. } if !self.mode.allows_outbound_path(path) => {}
                    SyncMsg::Resync { .. } if self.text_busy(path) => replies.extend(self.local_text_change(dir, path)),
                    SyncMsg::Resync { .. } => replies.extend(self.syncer.current_path_reply(path)),
                    _ => {}
                }
            }
            self.report_parked();
            return replies.into_iter().filter_map(|m| self.publishable_outbound(m)).collect();
        }
        if matches!(msg, SyncMsg::TextDelta { .. }) {
            return replies;
        }
        let Some(msg) = self.publishable(msg) else { return replies };
        // A delete of a file we've edited but not pushed yet: record that edit FIRST, so it lands in
        // the same doc (a `local_change` after the delete would start a re-created doc under a new
        // origin, and the origin rule would then drop one side's concurrent edits). The delete
        // then finds a concurrent edit and loses to it. Likewise before an image tile merge: its
        // write-back would otherwise overwrite the unscanned edit.
        let pre = match &msg {
            SyncMsg::Delete { path, .. } => Some(path.clone()),
            SyncMsg::StratDelta { path, .. } if riftpipe_core::sync::is_image_path(path) => Some(path.clone()),
            _ => None,
        };
        if let Some(path) = &pre {
            let full = dir.join(path);
            if !escapes(path) && self.allows_path(path) && self.seen.contains_key(path) && self.mode.allows_outbound_path(path) {
                let on_disk = hash_file_full(&full);
                if on_disk.is_some() && on_disk.as_ref() != self.seen.get(path) {
                    replies.extend(self.local_changes(&full, dir));
                }
            }
        }
        // Likewise a row (`Record`) arriving for a `row.toml` edited on disk but not reported yet:
        // record that edit first, so the per-field merge keeps it instead of the merged write
        // overwriting it (its fields then also reach the sender, as a reply).
        if let SyncMsg::Record { path, .. } = &msg {
            let full = dir.join(path);
            if is_record_path(path) && !escapes(path) && self.allows_path(path) && self.mode.allows_outbound_path(path) {
                let on_disk = std::fs::read(&full).ok().map(|b| *blake3::hash(&b).as_bytes());
                if on_disk.is_some() && on_disk.as_ref() != self.seen.get(path) {
                    replies.extend(self.local_change(&full, dir));
                }
            }
        }
        let Applied { change, replies: merged, save } =
            self.syncer.receive_with_blocked_paths(msg, |path| self.text.blocks(path));
        replies.extend(merged);
        self.report_parked();
        let mut saved_by_change = None;
        match change {
            Some(Change::Write { path, .. }) if self.undecodable.contains(&path) => {
                // The user's file there isn't a decodable PNG: keep it; the merged image lands
                // once a decodable version is saved (its observe merges with this state).
                eprintln!("[tree] {path}: not overwriting the undecodable file with a peer's merge");
            }
            Some(Change::Write { path, bytes }) if !escapes(&path) && self.allows_path(&path) => {
                self.failed_removes.remove(&path);
                saved_by_change = Some(path.clone());
                if is_wal_path(&path) {
                    replies.extend(self.write_wal_merged(dir, path, Some(bytes)));
                } else {
                    self.write_merged(dir, path, bytes); // saves the record only on success
                }
            }
            Some(Change::WalAppend { path, bytes }) if !escapes(&path) && self.allows_path(&path) => {
                self.failed_removes.remove(&path);
                saved_by_change = Some(path.clone());
                replies.extend(self.append_wal_in_place(dir, path, &bytes));
            }
            Some(Change::Remove { path }) if !escapes(&path) && self.allows_path(&path) => {
                saved_by_change = Some(path.clone());
                if let Some(r) = self.remove_merged_or_recreate(dir, path) {
                    replies.extend(r);
                }
            }
            _ => {}
        }
        if let Some(p) = save.filter(|p| {
            !escapes(p) && self.allows_path(p) && saved_by_change.as_ref() != Some(p)
        }) {
            self.save_record(dir, &p);
        }
        replies
            .into_iter()
            .filter(|m| m.path().is_none_or(|p| self.allows_path(p)))
            .filter_map(|m| self.publishable_outbound(m))
            .collect()
    }
    /// Apply and persist one create/append-only message from a `Role::Drop` peer.
    /// Respects [`SyncMode`] and [`PathFilter`], persists only newly created or appended
    /// files, never deletes files on disk, and never emits outbound replies.
    pub(crate) fn apply_drop_and_persist(&mut self, msg: SyncMsg, dir: &Path) {
        let Some(msg) = self.mode.filter_inbound(msg) else {
            return;
        };
        let target = msg.path().map(str::to_owned);
        if target.as_deref().is_some_and(|p| !self.allows_path(p) || !safe_drop_target_path(dir, p)) {
            return;
        }
        let Some(msg) = self.publishable(msg) else {
            return;
        };
        let drop_blob_path = match &msg {
            SyncMsg::BlobManifest { path, .. } => Some(path.clone()),
            _ => None,
        };
        let Applied { change, save, .. } = self.syncer.receive_drop(msg);
        if let Some(p) = drop_blob_path {
            if self.syncer.pending_blobs().contains_key(&p) {
                self.drop_pending_blobs.insert(p);
            }
        }
        self.report_parked();
        let mut saved_by_change = None;
        match change {
            Some(Change::Write { path, .. }) if self.undecodable.contains(&path) => {
                eprintln!("[tree] {path}: not overwriting the undecodable file with a drop write");
            }
            Some(Change::Write { path, bytes }) if !escapes(&path) && self.allows_path(&path) && safe_drop_target_path(dir, &path) => {
                self.failed_removes.remove(&path);
                saved_by_change = Some(path.clone());
                if is_wal_path(&path) {
                    let _ = self.write_wal_merged(dir, path, Some(bytes));
                } else if is_text_path(&path) {
                    self.write_drop_text(dir, path, bytes);
                } else {
                    self.write_merged(dir, path, bytes);
                }
            }
            Some(Change::WalAppend { path, bytes }) if !escapes(&path) && self.allows_path(&path) && safe_drop_target_path(dir, &path) => {
                self.failed_removes.remove(&path);
                saved_by_change = Some(path.clone());
                let _ = self.append_wal_in_place(dir, path, &bytes);
            }
            Some(Change::Remove { .. }) | None => {}
            Some(Change::Write { .. } | Change::WalAppend { .. }) => {}
        }
        if let Some(p) = save.filter(|p| {
            !escapes(p) && self.allows_path(p) && saved_by_change.as_ref() != Some(p)
        }) {
            self.write_durable_record(dir, &p);
        }
    }

    /// Persist a create/append-only text write from a `Role::Drop` peer without triggering
    /// the ordinary managed-text `debug_assert!`, keeping the durable record aligned.
    fn write_drop_text(&mut self, dir: &Path, path: String, bytes: Vec<u8>) {
        let full = dir.join(&path);
        match super::atomic::atomic_write(&full, &bytes) {
            Ok(()) => {
                self.failed_writes.remove(&path);
                self.failed_removes.remove(&path);
                self.text.confirmed_missing.remove(&path);
                self.missing.remove(&path);
                let meta = std::fs::metadata(&full).ok();
                self.seen.insert(path.clone(), *blake3::hash(&bytes).as_bytes());
                self.set_seen_stat(&path, meta.as_ref());
                self.write_durable_record(dir, &path);
                println!("SYNCED:{path}");
            }
            Err(e) => {
                eprintln!("[sync] writing dropped text {path} failed: {e} — retrying");
                self.seen_stat.remove(&path);
                self.failed_writes.insert(path);
            }
        }
    }

    pub(super) fn retry_tick(&mut self, dir: &Path, except_text: Option<&str>) -> Vec<SyncMsg> {
        let mut out = Vec::new();
        if self.text.has_pending_work() && self.text_state(dir).is_ok()
        {
            for path in self.text_retry_paths() {
                if Some(path.as_str()) != except_text {
                    out.extend(self.retry_or_observe_text(dir, &path, false));
                }
            }
        }
        let retry: HashSet<_> = self.failed_writes.iter().chain(self.failed_removes.iter()).cloned().collect();
        for path in retry {
            if !is_text_path(&path) && !self.held_checkout_alias(dir, &path)
                && !(self.text.unknown && self.text.blocks(&path))
            {
                self.failed_writes.remove(&path);
                self.failed_removes.remove(&path);
                out.extend(self.retry_current_write(dir, path));
            }
        }
        out.into_iter().filter_map(|m| self.publishable_outbound(m)).collect()
    }

    fn retry_current_write(&mut self, dir: &Path, path: String) -> Vec<SyncMsg> {
        if is_wal_path(&path) {
            return self.write_wal_merged(dir, path, None).into_iter().collect();
        }
        let mut replies = Vec::new();
        if (is_record_path(&path) || riftpipe_core::sync::is_image_path(&path)) && self.mode.allows_outbound_path(&path) {
            let file = dir.join(&path);
            if std::fs::read(&file).ok().map(|b| *blake3::hash(&b).as_bytes()).as_ref() != self.seen.get(&path) {
                replies.extend(self.local_changes(&file, dir));
            }
        }
        match self.syncer.current_path_write(&path).change {
            Some(Change::Write { bytes, .. }) if !self.undecodable.contains(&path) => self.write_merged(dir, path, bytes),
            Some(Change::Remove { .. }) => replies.extend(self.remove_merged_or_recreate(dir, path).unwrap_or_default()),
            _ => {}
        }
        replies
    }

    /// Apply an ordinary non-text merge; its retry contains only the path.
    fn write_merged(&mut self, dir: &Path, path: String, bytes: Vec<u8>) {
        debug_assert!(!is_text_path(&path), "managed text is always journaled");
        let full = dir.join(&path);
        let result = super::atomic::atomic_write(&full, &bytes);
        match result {
            Ok(()) => {
                self.failed_writes.remove(&path);
                self.failed_removes.remove(&path);
                let meta = std::fs::metadata(&full).ok();
                self.seen.insert(path.clone(), *blake3::hash(&bytes).as_bytes());
                self.set_seen_stat(&path, meta.as_ref());
                self.save_record(dir, &path);
                println!("SYNCED:{path}");
            }
            Err(e) => {
                eprintln!("[sync] writing {path} failed: {e} — retrying");
                self.seen_stat.remove(&path);
                self.failed_writes.insert(path);
            }
        }
    }

    /// Write a `.wal` log's full bytes: tmp + rename so an appender or reader never sees a
    /// half-written log; the dot-named tmp never syncs. On failure the path waits in
    /// `failed_writes` for a retry (`write_wal_merged`).
    fn write_wal_file(&mut self, dir: &Path, rel: &str, bytes: &[u8]) -> bool {
        let full = dir.join(rel);
        match super::atomic::atomic_write(&full, bytes) {
            Ok(()) => {
                let meta = std::fs::metadata(&full).ok();
                let state = WalFileState::from_bytes(bytes, meta.as_ref());
                self.seen.insert(rel.to_string(), state.hash());
                self.set_seen_stat(rel, meta.as_ref());
                self.wal_state.insert(rel.to_string(), state);
                self.failed_writes.remove(rel);
                true
            }
            Err(e) => {
                eprintln!("[sync] writing {rel} failed: {e} — retrying on the next message");
                self.wal_state.remove(rel);
                self.seen_stat.remove(rel);
                self.failed_writes.insert(rel.to_string());
                false
            }
        }
    }

    /// Rewrite `path`'s `.wal` file from the syncer's frames, first observing the file as it
    /// is now so raw lines appended but not yet reported are framed (and returned to send)
    /// rather than overwritten. Prints `SYNCED:{path}` on success.
    ///
    /// When `!self.mode.allows_outbound_path(&path)` and `precomputed` is `Some(bytes)`, uses
    /// `bytes` directly without re-running `syncer.wal_canonical_bytes(&path)`.
    fn write_wal_merged(&mut self, dir: &Path, path: String, precomputed: Option<Vec<u8>>) -> Option<SyncMsg> {
        let (msg, bytes) = if self.mode.allows_outbound_path(&path) {
            let current = std::fs::read(dir.join(&path)).ok().and_then(|b| String::from_utf8(b).ok());
            match current {
                Some(text) => {
                    let obs = self.syncer.wal_observe(&path, &text);
                    (obs.msg, obs.text.into_bytes())
                }
                None => (
                    None,
                    precomputed.unwrap_or_else(|| self.syncer.wal_canonical_bytes(&path).unwrap_or_default()),
                ),
            }
        } else {
            (
                None,
                precomputed.unwrap_or_else(|| self.syncer.wal_canonical_bytes(&path).unwrap_or_default()),
            )
        };
        if self.write_wal_file(dir, &path, &bytes) {
            println!("SYNCED:{path}");
        }
        msg
    }

    /// Append pure-tail `.wal` bytes directly to the open file descriptor when on-disk metadata
    /// (`len`, `mtime`, unix `ino`, and trailing `\n`) matches our last synced state. Updates the
    /// incremental `blake3` hasher in O(delta). Falls back to [`write_wal_merged`](Self::write_wal_merged)
    /// on any mismatch, missing file, external local write, or partial write error.
    fn append_wal_in_place(&mut self, dir: &Path, path: String, append_bytes: &[u8]) -> Option<SyncMsg> {
        if append_bytes.is_empty() {
            return None;
        }
        if !self.failed_writes.contains(&path) {
            if let Some(state) = self.wal_state.get_mut(&path) {
                if let Ok((new_hash, new_stat)) = try_append_wal(&dir.join(&path), state, append_bytes) {
                    self.seen.insert(path.clone(), new_hash);
                    if let Some(stat) = new_stat {
                        self.seen_stat.insert(path.clone(), stat);
                    } else {
                        self.seen_stat.remove(&path);
                    }
                    println!("SYNCED:{path}");
                    return None;
                }
            }
        }
        self.wal_state.remove(&path);
        self.write_wal_merged(dir, path, None)
    }

    /// A remote `Remove`: if the file on disk differs from what we last synced, it holds an
    /// unpushed local edit — that edit wins, so re-create it through `local_change` (which saves
    /// its own record) and return its message as a reply. Otherwise delete it. `None` unless a
    /// reply is produced.
    fn remove_merged_or_recreate(&mut self, dir: &Path, path: String) -> Option<Vec<SyncMsg>> {
        if self.mode.allows_outbound_path(&path) {
            let full = dir.join(&path);
            let on_disk = hash_file_full(&full);
            if on_disk.is_some() && on_disk.as_ref() != self.seen.get(&path) {
                // Edited locally but not pushed yet: that edit beats the delete — re-create it.
                self.seen.remove(&path);
                self.seen_stat.remove(&path);
                return Some(self.local_changes(&full, dir));
            }
        }
        self.remove_merged(dir, path);
        None
    }

    /// Delete `path`'s file, prune emptied parent directories, and save its now-`Deleted` record.
    /// Any remove failure except `NotFound` is retried before every later apply instead (D10):
    /// `seen` and the old record are kept, so the retry can't be mistaken for a re-creation.
    fn remove_merged(&mut self, dir: &Path, path: String) -> bool {
        self.failed_writes.remove(&path);
        let full = dir.join(&path);
        match std::fs::remove_file(&full) {
            Ok(()) => {
                self.seen.remove(&path);
                self.seen_stat.remove(&path);
                self.wal_state.remove(&path);
                if !self.is_single_file_target() {
                    prune_empty_dirs(&full, dir);
                }
                println!("DELETED:{path}");
                self.save_record(dir, &path);
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.seen.remove(&path);
                self.seen_stat.remove(&path);
                self.wal_state.remove(&path);
                self.save_record(dir, &path);
                true
            }
            Err(e) => {
                eprintln!("[tree] could not delete {path} (a peer deleted it): {e} — retrying");
                self.seen_stat.remove(&path);
                self.failed_removes.insert(path);
                false
            }
        }
    }

    /// Local deletes, full check: every memo path is stat'ed. The poll fallback (no watcher) calls
    /// this once a second; with a watcher, [`periodic`](Self::periodic) stats only what changed.
    pub(crate) fn detect_missing(&mut self, dir: &Path) -> Vec<SyncMsg> {
        self.housekeeping(dir, true)
    }

    /// One path from the watcher: what to push for it, and remember it so the next
    /// [`periodic`](Self::periodic) delete check stats it. A file is diffed as before. A directory
    /// (created, or moved in) has its files diffed too: inotify adds the new dir's watch only after
    /// the event, so files written into it first are never reported. The watch root itself means
    /// "events were lost" ([`watch`] sends it for an overflow or a watch error) and asks for a
    /// full rescan.
    pub(crate) fn watch_event(&mut self, path: &Path, dir: &Path) -> Vec<SyncMsg> {
        if !self.mode.has_outbound() {
            return Vec::new();
        }
        if let Some(crate::sync::layout::ContentTarget::File(target_file)) =
            self.content_target().cloned()
        {
            if path == target_file || path == dir {
                let Some(rel) = self.rel_of(&target_file, dir) else { return Vec::new() };
                if !self.allows_path(&rel) || !self.mode.allows_outbound_path(&rel) {
                    return Vec::new();
                }
                self.touched.insert(rel);
                return self.local_changes(&target_file, dir);
            }
            return Vec::new();
        }
        if path == dir {
            self.request_rescan();
            return Vec::new();
        }
        let is_dir = path.is_dir();
        let Some(rel) = rel_of_entry(path, dir, &self.path_filter, is_dir) else { return Vec::new() };
        if !is_dir {
            if !self.allows_path(&rel) || !self.mode.allows_outbound_path(&rel) {
                return Vec::new();
            }
            self.touched.insert(rel);
            return self.local_changes(path, dir);
        }
        self.touched.insert(rel);
        let mut files = Vec::new();
        scan_files_filtered_under(path, dir, &self.path_filter, &mut files);
        self.scanned_files += files.len() as u64;
        files.iter().flat_map(|f| self.local_changes(f, dir)).collect()
    }

    /// The once-a-second housekeeping tick when a watcher feeds [`watch_event`](Self::watch_event).
    /// Idle, it touches the disk not at all: the delete check stats only paths a watcher event
    /// named since the last tick, plus last tick's missing ones (a delete needs two misses). A full
    /// rescan — every file's content against `seen`, then every memo path's existence — runs when
    /// [`request_rescan`](Self::request_rescan) asked for one (lost events) and every
    /// `safety_scan` as a safety net. Returns the messages to send: edits, then deletes.
    pub(crate) fn periodic(&mut self, dir: &Path) -> Vec<SyncMsg> {
        self.housekeeping(dir, false)
    }

    fn housekeeping(&mut self, dir: &Path, poll: bool) -> Vec<SyncMsg> {
        let mut tried = self.text_retry_paths();
        let mut out = self.retry_tick(dir, None);
        tried.extend(self.text_retry_paths());
        let full = self.rescan_requested || (!poll && self.last_full.elapsed() >= self.safety_scan);
        if full {
            self.rescan_requested = false;
            self.last_full = std::time::Instant::now();
            let files = match self.content_target() {
                Some(t) => scan_target_filtered(t, &self.path_filter),
                None => {
                    let mut f = Vec::new();
                    scan_files_filtered(dir, &self.path_filter, &mut f);
                    f
                }
            };
            self.scanned_files += files.len() as u64;
            for p in files {
                if self.rel_of(&p, dir).is_some_and(|rel| self.allows_path(&rel) && !tried.contains(&rel)) {
                    out.extend(self.local_changes(&p, dir));
                }
            }
            if self.text.rescan_records && !self.text.unknown {
                // An earlier scan could not read the journal. Files absent from the tree
                // also need their previously committed checkout restored.
                let records = load_records(&self.records_dir(dir));
                if self.text_state(dir).is_ok() {
                    self.text.rescan_records = false;
                    for p in records
                        .into_keys()
                        .filter(|p| valid_text_path(p) && !tried.contains(p))
                    {
                        if !self.allows_target_rel(&p) {
                            continue;
                        }
                        if recovery::file_missing(&dir.join(&p)) {
                            if self.mode.allows_outbound_path(&p) {
                                let startup = self.syncer.durable(&p).is_none();
                                out.extend(self.retry_or_observe_text(dir, &p, startup));
                            } else if self.mode.allows_inbound_path(&p) {
                                self.seed_text_readonly(dir, &p);
                            }
                        }
                    }
                }
            }
            if !out.is_empty() {
                eprintln!("[tree] rescan: {} change(s) the watcher didn't report", out.len());
            }
        }
        out.extend(self.detect_missing_in(dir, full || poll));
        out
    }

    /// Local deletes: memo paths missing on disk on TWO consecutive calls (an editor's atomic save
    /// briefly removes a file) become tombstones; returns the `Delete`s to send. With `full` every
    /// memo path is checked; otherwise only last call's missing ones and the `touched` ones (a
    /// touched directory covers every memo path under it).
    pub(super) fn detect_missing_in(&mut self, dir: &Path, full: bool) -> Vec<SyncMsg> {
        if !self.mode.has_outbound() {
            self.touched.clear();
            self.missing.clear();
            return Vec::new();
        }
        let touched = std::mem::take(&mut self.touched);
        let mut candidates: HashSet<String> = if full {
            self.seen.keys().cloned().collect()
        } else {
            let mut c: HashSet<String> =
                self.missing.iter().filter(|r| self.seen.contains_key(*r)).cloned().collect();
            for t in touched {
                if self.seen.contains_key(&t) {
                    c.insert(t);
                } else {
                    let under = format!("{t}/");
                    c.extend(self.seen.keys().filter(|r| r.starts_with(&under)).cloned());
                }
            }
            c
        };
        candidates.extend(self.text.blocked.iter().chain(self.text.reserved.iter()).cloned());
        candidates.retain(|r| self.mode.allows_outbound_path(r));
        self.stat_checks += candidates.len() as u64;
        let now: HashSet<String> = candidates.into_iter().filter(|r| {
            if is_text_path(r) {
                recovery::tree_path(dir, r).is_ok_and(|p| recovery::file_missing(&p))
            } else {
                !dir.join(r).exists()
            }
        }).collect();
        self.text.confirmed_missing.retain(|p| now.contains(p));
        let mut confirmed: Vec<String> = now.intersection(&self.missing).cloned().collect();
        confirmed.sort();
        self.missing = now.difference(&confirmed.iter().cloned().collect()).cloned().collect();
        let mut out = Vec::new();
        for rel in confirmed {
            if is_text_path(&rel) {
                out.extend(self.confirm_text_removal(dir, &rel));
                continue;
            }
            if is_wal_path(&rel) {
                self.seen.remove(&rel);
                self.seen_stat.remove(&rel);
                self.wal_state.remove(&rel);
                if let Some(bytes) = self.syncer.wal_canonical_bytes(&rel) {
                    if self.write_wal_file(dir, &rel, &bytes) {
                        eprintln!("[tree] {rel}: a .wal log is append-only — rewrote it from the synced frames");
                    }
                }
                continue;
            }
            self.seen.remove(&rel);
            self.seen_stat.remove(&rel);
            self.wal_state.remove(&rel);
            self.failed_writes.remove(&rel);
            if let Some(m) = self.syncer.local_delete(&rel) {
                self.save_record(dir, &rel);
                out.push(m);
            }
        }
        out
    }

    /// Explicitly evict a local `.wal` segment without rewriting it back or emitting a
    /// network `SyncMsg::Delete` tombstone.
    ///
    /// Removes `rel` from `Syncer` (via [`Syncer::forget_wal`]), clears all local tracking
    /// maps (`seen`, `seen_stat`, `wal_state`, `missing`, `failed_writes`, `failed_removes`,
    /// `touched`), and deletes the on-disk file (ignoring [`std::io::ErrorKind::NotFound`]).
    /// Returns `Ok(true)` if any in-memory tracking or on-disk file was removed.
    pub fn evict_local_wal(&mut self, dir: &Path, rel: &str) -> std::io::Result<bool> {
        if !is_wal_path(rel) || escapes(rel) || hidden(rel) {
            return Ok(false);
        }
        let mut removed = self.syncer.forget_wal(rel);
        removed |= self.seen.remove(rel).is_some();
        removed |= self.seen_stat.remove(rel).is_some();
        removed |= self.wal_state.remove(rel).is_some();
        removed |= self.missing.remove(rel);
        removed |= self.failed_writes.remove(rel);
        removed |= self.failed_removes.remove(rel);
        removed |= self.touched.remove(rel);
        let path = dir.join(rel);
        match std::fs::remove_file(&path) {
            Ok(()) => removed = true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        Ok(removed)
    }

    /// Explicitly evict multiple local `.wal` segments, returning how many were removed.
    pub fn evict_local_wals(
        &mut self,
        dir: &Path,
        rels: &[impl AsRef<str>],
    ) -> std::io::Result<usize> {
        let mut evicted = 0usize;
        for rel in rels {
            if self.evict_local_wal(dir, rel.as_ref())? {
                evicted += 1;
            }
        }
        Ok(evicted)
    }

    /// Load every file already on disk into the syncer — the native mirror of
    /// the browser's `opfs::prime_all`. Restores durable records first, so
    /// history and LWW versions survive a restart; files changed while down
    /// become local edits. Without this, files that predate the session are
    /// invisible: the watcher only reports NEW events, so `hello()` would
    /// advertise nothing and a mesh `full_state()` would be empty. The
    /// produced messages are discarded — the handshake (link) or the
    /// `NeighborUp` catch-up (mesh) does the actual transfer.
    pub(crate) fn seed(&mut self, dir: &Path) {
        // `text_state` checks the journal and holds under the exclusive namespace lock.
        // This scan is synchronous: only its confirmed transitions can change them.
        let mut journal = self.text_state(dir).ok();
        let text_available = journal.is_some();
        let reserved = self.text.reserved.clone();
        if text_available {
            for path in &reserved {
                self.seed_text(dir, path, &mut journal);
                if self.text.follow_up.contains(path) {
                    self.seed_text(dir, path, &mut journal);
                }
            }
        }
        self.last_full = std::time::Instant::now(); // the startup full scan
        let records = self.records_dir(dir);
        let mut recs = load_records(&records);
        let files = match self.content_target() {
            Some(t) => scan_target_filtered(t, &self.path_filter),
            None => {
                let mut f = Vec::new();
                scan_files_filtered(dir, &self.path_filter, &mut f);
                f
            }
        };
        let now = now_ms();
        for p in files {
            let Some(rel) = self.rel_of(&p, dir) else { continue };
            if !self.allows_path(&rel)
                || (!self.mode.allows_outbound_path(&rel) && !self.mode.allows_inbound_path(&rel))
            {
                recs.remove(&rel);
                continue;
            }
            if reserved.iter().any(|held| recovery::checkout_alias(dir, &rel, held))
                || self.held_checkout_alias(dir, &rel)
                || (self.text.unknown && self.text.blocks(&rel))
            {
                recs.remove(&rel);
                continue;
            }
            if is_text_path(&rel) {
                recs.remove(&rel);
                if text_available && valid_text_path(&rel) && !reserved.contains(&rel) {
                    if self.mode.allows_outbound_path(&rel) {
                        self.seed_text(dir, &rel, &mut journal);
                    } else {
                        self.seed_text_readonly(dir, &rel);
                    }
                }
                continue;
            }
            if is_wal_path(&rel) {
                // `.wal` files carry their own state: drop any pre-v7 record, frame the file.
                if recs.remove(&rel).is_some() {
                    let _ = std::fs::remove_file(record_path(&records, &rel));
                }
                if self.mode.allows_outbound_path(&rel) {
                    let _ = self.local_changes_for_rel(&p, dir, rel);
                } else {
                    let meta = std::fs::metadata(&p).ok();
                    if let Ok(bytes) = std::fs::read(&p) {
                        let valid_meta = verified_read_meta(meta.as_ref(), bytes.len());
                        let state = WalFileState::from_bytes(&bytes, valid_meta);
                        let hash = state.hash();
                        if let Ok(text) = String::from_utf8(bytes) {
                            self.syncer.wal_seed_frames(&rel, &text);
                            self.wal_state.insert(rel.clone(), state);
                        }
                        self.set_seen_stat(&rel, valid_meta);
                        self.seen.insert(rel, hash);
                    }
                }
                continue;
            }
            let meta = std::fs::metadata(&p).ok();
            let blob_eligible =
                !is_record_path(&rel) && !riftpipe_core::sync::is_image_path(&rel);
            let is_large_lww = blob_eligible
                && meta
                    .as_ref()
                    .is_some_and(|m| m.is_file() && m.len() > self.syncer.large_file_threshold());
            let small_bytes = if is_large_lww {
                None
            } else {
                let Ok(b) = std::fs::read(&p) else { continue };
                if blob_eligible && b.len() as u64 > self.syncer.large_file_threshold() {
                    None
                } else {
                    Some(b)
                }
            };
            let Some(bytes) = small_bytes else {
                let Ok(manifest) = hash_file_streaming(&p, DEFAULT_CHUNK_SIZE) else { continue };
                let valid_meta = meta.as_ref().filter(|m| m.len() == manifest.total_len);
                let hash = manifest.file_hash;
                if self.mode.allows_outbound_path(&rel) {
                    let restored = match recs.remove(&rel) {
                        Some(rec) if rec.disk == hash => match rec.kind {
                            DurableKind::Lww { version } => {
                                self.syncer.restore_blob_manifest(&rel, version, Vec::new(), manifest.clone())
                            }
                            DurableKind::LwwReborn { version, superseded } => {
                                self.syncer.restore_blob_manifest(&rel, version, superseded, manifest.clone())
                            }
                            _ => false,
                        },
                        _ => false,
                    };
                    if restored {
                        self.set_seen_stat(&rel, valid_meta);
                        self.seen.insert(rel, hash);
                    } else {
                        let _ = self.syncer.record_local_blob(&rel, manifest, now);
                        self.set_seen_stat(&rel, valid_meta);
                        self.seen.insert(rel.clone(), hash);
                        self.save_record(dir, &rel);
                    }
                } else if let Some(rec) = recs.remove(&rel) {
                    if rec.disk == hash {
                        let restored = match rec.kind {
                            DurableKind::Lww { version } => {
                                self.syncer.restore_blob_manifest(&rel, version, Vec::new(), manifest)
                            }
                            DurableKind::LwwReborn { version, superseded } => {
                                self.syncer.restore_blob_manifest(&rel, version, superseded, manifest)
                            }
                            _ => false,
                        };
                        if restored {
                            self.set_seen_stat(&rel, valid_meta);
                            self.seen.insert(rel, hash);
                        }
                    }
                }
                continue;
            };
            let valid_meta = verified_read_meta(meta.as_ref(), bytes.len());
            let hash = *blake3::hash(&bytes).as_bytes();
            if self.mode.allows_outbound_path(&rel) {
                match recs.remove(&rel).map(|r| self.syncer.restore(r, Some(&bytes), now)) {
                    Some(Restored::Clean) => {
                        self.set_seen_stat(&rel, valid_meta);
                        self.seen.insert(rel, hash);
                    }
                    Some(Restored::Changed(_)) | Some(Restored::Deleted(_)) => {
                        self.set_seen_stat(&rel, valid_meta);
                        self.seen.insert(rel.clone(), hash);
                        self.save_record(dir, &rel);
                    }
                    Some(Restored::Unusable) | None => {
                        let _ = self.local_change(&p, dir);
                    }
                }
            } else if let Some(rec) = recs.remove(&rel) {
                if self.syncer.restore_readonly(rec, Some(&bytes)) {
                    self.set_seen_stat(&rel, valid_meta);
                    self.seen.insert(rel, hash);
                }
            }
        }
        let mut rest: Vec<(String, DurablePath)> = recs.into_iter().collect();
        rest.sort_by(|a, b| a.0.cmp(&b.0));
        for (rel, rec) in rest {
            if !self.allows_target_rel(&rel)
                || (!self.mode.allows_outbound_path(&rel) && !self.mode.allows_inbound_path(&rel))
            {
                continue;
            }
            if reserved.iter().any(|held| recovery::checkout_alias(dir, &rel, held))
                || self.held_checkout_alias(dir, &rel)
                || (self.text.unknown && self.text.blocks(&rel))
            {
                continue;
            }
            if is_text_path(&rel) {
                if text_available && valid_text_path(&rel) && !reserved.contains(&rel) {
                    if self.mode.allows_outbound_path(&rel) {
                        self.seed_text(dir, &rel, &mut journal);
                    } else {
                        self.seed_text_readonly(dir, &rel);
                    }
                }
                continue;
            }
            if is_wal_path(&rel) {
                let _ = std::fs::remove_file(record_path(&records, &rel));
                continue;
            }
            if dir.join(&rel).exists() {
                continue; // on disk but unreadable: not a delete — keep the record
            }
            if self.mode.allows_outbound_path(&rel) {
                match self.syncer.restore(rec, None, now) {
                    Restored::Deleted(_) => {
                        eprintln!("[tree] {rel}: deleted while offline — the delete will sync");
                        self.save_record(dir, &rel);
                    }
                    Restored::Changed(_) => self.save_record(dir, &rel),
                    Restored::Clean => {} // a tombstone record: still deleted
                    Restored::Unusable => {
                        let _ = std::fs::remove_file(record_path(&records, &rel));
                    }
                }
            } else {
                let _ = self.syncer.restore_readonly(rec, None);
            }
        }
    }

    /// Core is no-I/O, so IT records parked paths and WE print them: eprintln
    /// for every newly-parked path, and forget recovered ones so a re-park is
    /// reported again.
    fn report_parked(&mut self) {
        let now: HashSet<String> = self.syncer.parked_paths().into_iter().collect();
        for p in &now {
            if !self.parked_reported.contains(p) {
                eprintln!(
                    "[tree] {p}: full resync failed repeatedly — parked (holding local copy; \
                     will recover when a mergeable state arrives)"
                );
            }
        }
        self.parked_reported = now;
    }
}

/// Stream-hash a file in `chunk_size`-byte slices using O(chunk) RAM to build a [`BlobManifest`].
pub(crate) fn hash_file_streaming(path: &Path, chunk_size: u32) -> std::io::Result<BlobManifest> {
    let mut file = std::fs::File::open(path)?;
    let mut full_hasher = blake3::Hasher::new();
    let mut chunk_hashes = Vec::new();
    let mut buf = vec![0u8; chunk_size as usize];
    let mut total_len: u64 = 0;
    loop {
        let mut filled = 0usize;
        while filled < buf.len() {
            match file.read(&mut buf[filled..])? {
                0 => break,
                n => filled += n,
            }
        }
        if filled == 0 {
            break;
        }
        total_len = total_len.saturating_add(filled as u64);
        full_hasher.update(&buf[..filled]);
        chunk_hashes.push(*blake3::hash(&buf[..filled]).as_bytes());
        if filled < buf.len() {
            break;
        }
    }
    let manifest = BlobManifest {
        file_hash: *full_hasher.finalize().as_bytes(),
        total_len,
        chunk_size,
        chunk_hashes,
    };
    manifest
        .validate()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    Ok(manifest)
}

/// Stream-hash a file's full BLAKE3 digest using a bounded 64 KiB buffer (never loads the file into RAM).
pub(crate) fn hash_file_full(path: &Path) -> Option<[u8; 32]> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(*hasher.finalize().as_bytes())
}

/// Attempt an in-place tail append on an existing `.wal` file, verifying fd metadata
/// (`len`, `mtime`, unix `ino`), trailing newline, and exact seek position before writing.
/// Rolls back partial writes via `set_len` on error.
fn try_append_wal(
    full_path: &Path,
    state: &mut WalFileState,
    append_bytes: &[u8],
) -> Result<([u8; 32], Option<SeenFileStat>), ()> {
    let mut file = OpenOptions::new().read(true).write(true).open(full_path).map_err(|_| ())?;
    let meta = file.metadata().map_err(|_| ())?;
    if meta.len() != state.len {
        return Err(());
    }
    if state.mtime.is_none() || meta.modified().ok() != state.mtime {
        return Err(());
    }
    #[cfg(unix)]
    if state.ino != Some(std::os::unix::fs::MetadataExt::ino(&meta)) {
        return Err(());
    }
    if state.len > 0 {
        file.seek(SeekFrom::Start(state.len - 1)).map_err(|_| ())?;
        let mut last = [0u8; 1];
        file.read_exact(&mut last).map_err(|_| ())?;
        if last[0] != b'\n' {
            return Err(());
        }
    }
    let end = file.seek(SeekFrom::End(0)).map_err(|_| ())?;
    if end != state.len {
        return Err(());
    }
    if file.write_all(append_bytes).and_then(|()| file.flush()).is_err() {
        let _ = file.set_len(state.len);
        return Err(());
    }
    let new_meta = file.metadata().map_err(|_| ())?;
    if new_meta.len() != state.len + append_bytes.len() as u64 {
        return Err(());
    }
    state.hasher.update(append_bytes);
    state.len = new_meta.len();
    state.mtime = new_meta.modified().ok();
    #[cfg(unix)]
    {
        state.ino = Some(std::os::unix::fs::MetadataExt::ino(&new_meta));
    }
    Ok((state.hash(), SeenFileStat::from_meta(&new_meta)))
}

/// Return pre-read `meta` only when its length matches `read_len`, guarding against a
/// concurrent write between `metadata()` and `read()` poisoning `seen_stat` or `WalFileState`.
pub(super) fn verified_read_meta(
    meta: Option<&std::fs::Metadata>,
    read_len: usize,
) -> Option<&std::fs::Metadata> {
    meta.filter(|m| m.len() == read_len as u64)
}
