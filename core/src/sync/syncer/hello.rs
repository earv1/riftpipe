use std::collections::HashMap;

use crate::file_types::record;

use super::super::mode::SyncMode;
use super::super::paths::{is_image_path, is_record_path, is_wal_path};
use super::super::wal_wire::{
    wal_batches, wal_capped, wal_equivocated, wal_wm, WAL_DIGEST_HASH, WAL_REPLY_MAX_BYTES,
};
use super::super::wire::{HelloCmp, Origin, SyncMsg, Vv};
use super::{HeadStateInput, HeadWalEntry, Syncer};

impl Syncer {
    /// Messages to send on connect: advertise our text version vectors AND our
    /// LWW versions so the peer replies with what we're missing. Always send
    /// (even empty) so a fresh peer solicits the other's files.
    pub fn hello(&self) -> SyncMsg {
        let mut versions: Vec<(String, Vv)> = self
            .docs
            .iter()
            .map(|(path, doc)| (path.clone(), doc.version_vector()))
            .collect();
        for (path, r) in &self.wals {
            let wm = r.watermarks();
            if !wm.is_empty() {
                let mut entry: Vv = Vec::with_capacity(wm.len() * 2);
                for (w, s) in wm {
                    let h = r.prefix_hash(&w, s).unwrap_or_default();
                    entry.push((format!("{WAL_DIGEST_HASH}{w}"), h as usize));
                    entry.push((w, s as usize));
                }
                versions.push((path.clone(), entry));
            }
        }
        let mut lww_versions: Vec<(String, u64)> =
            self.lww.iter().map(|(path, (v, _))| (path.clone(), *v)).collect();
        lww_versions.extend(self.records.iter().map(|(p, r)| (p.clone(), record::digest(r))));
        SyncMsg::Hello { versions, lww_versions }
    }


    /// How `msg` (expected to be a `Hello`) compares to our own state —
    /// `None` unless `msg` is a `Hello`. A tombstoned path they still hold counts as `we_ahead`
    /// (we answer with its `Delete`), plus `they_ahead` if their copy may hold ops or a version
    /// past the delete.
    pub fn compare_hello(&self, msg: &SyncMsg) -> Option<HelloCmp> {
        self.compare_hello_excluding(msg, |_| false)
    }

    /// [`Self::compare_hello`] with every path `excluded` names left out on both sides, as if
    /// neither peer held it (a path held back from sync is neither ahead nor behind).
    pub fn compare_hello_excluding(&self, msg: &SyncMsg, excluded: impl Fn(&str) -> bool) -> Option<HelloCmp> {
        self.compare_hello_excluding_in_mode(msg, excluded, &SyncMode::ReadWrite)
    }

    /// [`Self::compare_hello`] under `mode`: `we_ahead` is only set for paths permitted by
    /// `mode.allows_outbound_path`, and `they_ahead` is only set for paths permitted by
    /// `mode.allows_inbound_path`, so sinks and scoped peers avoid anti-entropy churn on
    /// suppressed/out-of-scope paths while still noticing in-scope peer writes.
    pub fn compare_hello_in_mode(&self, msg: &SyncMsg, mode: &SyncMode) -> Option<HelloCmp> {
        self.compare_hello_excluding_in_mode(msg, |_| false, mode)
    }

    /// [`Self::compare_hello_excluding`] under `mode`.
    pub fn compare_hello_excluding_in_mode(
        &self,
        msg: &SyncMsg,
        excluded: impl Fn(&str) -> bool,
        mode: &SyncMode,
    ) -> Option<HelloCmp> {
        let SyncMsg::Hello { versions, lww_versions } = msg else { return None };
        let mut cmp = HelloCmp::default();
        let their: HashMap<String, Vv> = versions.iter().cloned().collect();

        // Text, their side.
        for (path, vv) in &their {
            if is_wal_path(path) || excluded(path) {
                continue;
            }
            if self.parked.contains(path) {
                continue;
            }
            if let Some(tomb) = self.tombs.get(path) {
                if mode.allows_outbound_path(path) {
                    cmp.we_ahead = true;
                }
                if mode.allows_inbound_path(path) {
                    let known = tomb.doc.as_ref().is_some_and(|d| {
                        d.origin().is_some() && vv.iter().all(|(a, s)| d.knows(a, *s))
                    });
                    if !vv.is_empty() && !known {
                        cmp.they_ahead = true;
                    }
                }
                continue;
            }
            if !mode.allows_inbound_path(path) {
                continue;
            }
            match self.docs.get(path) {
                None => {
                    if !vv.is_empty() {
                        cmp.they_ahead = true;
                    }
                }
                Some(doc) => {
                    if vv.iter().any(|(a, s)| !doc.knows(a, *s)) {
                        cmp.they_ahead = true;
                    }
                }
            }
        }
        // Text, our side.
        for (path, doc) in self.docs.iter().filter(|(p, _)| !excluded(p) && mode.allows_outbound_path(p)) {
            let their_vv = their.get(path).cloned().unwrap_or_default();
            if doc.has_ops_since(&their_vv) {
                cmp.we_ahead = true;
            }
        }
        // LWW, their side.
        let their_lww: HashMap<String, u64> = lww_versions.iter().cloned().collect();
        for (path, v) in their_lww.iter().filter(|(p, _)| !excluded(p)) {
            // A `.wal` path's watermarks ride `versions`, never `lww_versions`; a v6 peer's
            // `.png` rides `Lww`, which v7 ignores: neither is "they_ahead".
            if is_wal_path(path) || is_image_path(path) {
                continue;
            }
            // A record path's entry is a digest: any mismatch means both sides exchange full
            // records (a join, so one round each way equalizes them).
            if is_record_path(path) {
                if self.tombs.contains_key(path) {
                    if mode.allows_outbound_path(path) {
                        cmp.we_ahead = true;
                    }
                    if mode.allows_inbound_path(path) {
                        cmp.they_ahead = true;
                    }
                    continue;
                }
                if !mode.allows_inbound_path(path) {
                    continue;
                }
                match self.records.get(path) {
                    None => cmp.they_ahead = true,
                    Some(r) if record::digest(r) != *v => {
                        if mode.allows_outbound_path(path) {
                            cmp.we_ahead = true;
                        }
                        cmp.they_ahead = true;
                    }
                    Some(_) => {}
                }
                continue;
            }
            if let Some(tomb) = self.tombs.get(path) {
                if mode.allows_outbound_path(path) {
                    cmp.we_ahead = true;
                }
                if mode.allows_inbound_path(path) {
                    cmp.they_ahead |= *v > tomb.t.version;
                }
                continue;
            }
            if mode.allows_inbound_path(path) && self.lww.get(path).is_none_or(|(mine, _)| v > mine) {
                cmp.they_ahead = true;
            }
        }
        // LWW, our side.
        for (path, (mine, _)) in self.lww.iter().filter(|(p, _)| !excluded(p) && mode.allows_outbound_path(p)) {
            if their_lww.get(path).is_none_or(|t| mine > t) {
                cmp.we_ahead = true;
            }
        }
        // Records, our side.
        for (path, r) in self.records.iter().filter(|(p, _)| !excluded(p) && mode.allows_outbound_path(p)) {
            if their_lww.get(path) != Some(&record::digest(r)) {
                cmp.we_ahead = true;
            }
        }
        // WAL, both sides: per-writer contiguous watermarks, plus a prefix hash per writer so
        // an equivocation (same ids, different frames) is not mistaken for agreement.
        for (path, vv) in their.iter().filter(|(p, _)| is_wal_path(p) && !excluded(p)) {
            if mode.allows_inbound_path(path) {
                let theirs = wal_wm(vv);
                let ours = self.wals.get(path).map(|r| r.watermarks()).unwrap_or_default();
                if theirs.iter().any(|(w, s)| ours.get(w).is_none_or(|o| s > o)) {
                    cmp.they_ahead = true;
                }
            }
            if self.wals.get(path).is_some_and(|r| !wal_equivocated(r, vv).is_empty()) {
                if mode.allows_inbound_path(path) {
                    cmp.they_ahead = true;
                }
                if mode.allows_outbound_path(path) {
                    cmp.we_ahead = true;
                }
            }
        }
        for (path, r) in self.wals.iter().filter(|(p, _)| !excluded(p) && mode.allows_outbound_path(p)) {
            let theirs = their.get(path).map(wal_wm).unwrap_or_default();
            if r.watermarks().iter().any(|(w, s)| theirs.get(w).is_none_or(|t| s > t)) {
                cmp.we_ahead = true;
            }
        }
        Some(cmp)
    }

    /// The cached LWW entries a peer with inventory `their` (path → version)
    /// needs: every entry it lacks or holds an older version of, sorted by path. LWW-safe by
    /// construction — the receiver's `apply(Lww)` still drops anything that
    /// doesn't beat its local version, so a newer local file is never regressed.
    /// Then every record whose digest differs from theirs (or that they lack), sorted by path, as
    /// a full `Record` — the receiver joins it, so it never regresses a field either.
    pub(super) fn lww_updates_for(&self, their: &HashMap<String, u64>) -> Vec<SyncMsg> {
        let mut lww_paths: Vec<&String> = self
            .lww
            .iter()
            .filter(|(path, (version, _))| their.get(*path).is_none_or(|tv| *version > *tv))
            .map(|(path, _)| path)
            .collect();
        lww_paths.sort();
        let mut record_paths: Vec<&String> = self
            .records
            .iter()
            .filter(|(p, r)| their.get(*p) != Some(&record::digest(r)))
            .map(|(p, _)| p)
            .collect();
        record_paths.sort();
        lww_paths
            .into_iter()
            .map(|path| {
                let (version, bytes) = &self.lww[path];
                SyncMsg::Lww { path: path.clone(), version: *version, bytes: bytes.clone() }
            })
            .chain(record_paths.into_iter().map(|p| SyncMsg::Record {
                path: p.clone(),
                fields: record::to_vec(&self.records[p]),
            }))
            .collect()
    }


    /// Full self-contained state of every LWW file, record, text doc, WAL, image and tombstone (a
    /// `Delete` per deleted path, last, sorted) — broadcast to a newly-joined neighbor (gossip has
    /// no per-peer delta) so it catches up + merges. Structural/record files precede text deltas so
    /// small metadata isn't queued behind slow durable text commits on a loaded receiver. `.wal`
    /// logs contribute their lowest-seq frames up to `WAL_REPLY_MAX_BYTES`; `Hello` rounds bring
    /// the rest.
    pub fn full_state(&self) -> Vec<SyncMsg> {
        let mut msgs = self.lww_updates_for(&HashMap::new());
        let mut doc_paths: Vec<&String> = self.docs.keys().collect();
        doc_paths.sort();
        msgs.extend(doc_paths.into_iter().filter_map(|path| {
            let doc = &self.docs[path];
            doc.ops_since(&[]).map(|ops| SyncMsg::TextDelta {
                path: path.clone(),
                ops,
                vv: doc.version_vector(),
                origin: doc.origin(),
            })
        }));
        // WAL logs: capped at `WAL_REPLY_MAX_BYTES`, lowest seqs first — `Hello` rounds send
        // the rest.
        let mut wal_paths: Vec<&String> = self.wals.keys().collect();
        wal_paths.sort();
        let mut budget = WAL_REPLY_MAX_BYTES;
        for path in wal_paths {
            msgs.extend(wal_batches(path, wal_capped(self.wals[path].frames(), &mut budget)));
        }
        let mut images: Vec<&String> = self.images.keys().collect();
        images.sort();
        msgs.extend(images.into_iter().flat_map(|path| self.full_msgs(path)));
        let mut deleted: Vec<&String> = self.tombs.keys().collect();
        deleted.sort();
        msgs.extend(deleted.into_iter().map(|path| self.tomb_msg(path)));
        msgs
    }

    /// A peer has nothing newer for us, and the digest comparison didn't skip the board schema.
    pub fn has_caught_up_to(&self, cmp: HelloCmp) -> bool {
        !cmp.they_ahead && !self.parked.contains("board.md")
    }


    /// Non-text file bytes (`lww`, `wals`, `records`, `images`) needed to restore a
    /// [`Syncer`] via [`Self::restore`] and [`Self::wal_observe`], sorted by path.
    pub fn materialize_files(&self) -> Vec<(String, Vec<u8>)> {
        let mut out: Vec<(String, Vec<u8>)> = Vec::new();
        for (path, (_, bytes)) in &self.lww {
            out.push((path.clone(), bytes.clone()));
        }
        for (path, r) in &self.wals {
            if !r.is_empty() {
                out.push((path.clone(), crate::file_types::wal::encode_lines(&r.frames()).into_bytes()));
            }
        }
        for (path, r) in &self.records {
            out.push((path.clone(), record::materialize(r)));
        }
        for (path, img) in &self.images {
            out.push((path.clone(), img.materialize()));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Canonical, deterministically sorted snapshot of replicated state for `core::head`.
    pub fn head_state_input(&self) -> HeadStateInput {
        let mut docs: Vec<(String, Origin, Vv)> = self
            .docs
            .iter()
            .map(|(path, doc)| {
                let mut vv = doc.version_vector();
                vv.sort();
                (path.clone(), doc.origin(), vv)
            })
            .collect();
        docs.sort_by(|a, b| a.0.cmp(&b.0));

        let mut wals: Vec<(String, Vec<HeadWalEntry>)> = self
            .wals
            .iter()
            .filter_map(|(path, r)| {
                let wm = r.watermarks();
                if wm.is_empty() {
                    return None;
                }
                let entries: Vec<(String, u64, u32)> = wm
                    .into_iter()
                    .map(|(w, s)| {
                        let h = r.prefix_hash(&w, s).unwrap_or_default();
                        (w, s, h)
                    })
                    .collect();
                Some((path.clone(), entries))
            })
            .collect();
        wals.sort_by(|a, b| a.0.cmp(&b.0));

        let mut lww: Vec<(String, u64, [u8; 32])> = self
            .lww
            .iter()
            .map(|(path, (version, bytes))| (path.clone(), *version, *blake3::hash(bytes).as_bytes()))
            .collect();
        lww.sort_by(|a, b| a.0.cmp(&b.0));

        let mut records: Vec<(String, u64)> =
            self.records.iter().map(|(path, r)| (path.clone(), record::digest(r))).collect();
        records.sort_by(|a, b| a.0.cmp(&b.0));

        let mut images: Vec<(String, Vec<u8>)> =
            self.images.iter().map(|(path, img)| (path.clone(), img.sv())).collect();
        images.sort_by(|a, b| a.0.cmp(&b.0));

        let mut tombs: Vec<(String, Vec<u64>, u64)> = self
            .tombs
            .iter()
            .map(|(path, tomb)| {
                let mut ids = tomb.t.ids.clone();
                ids.sort_unstable();
                ids.dedup();
                (path.clone(), ids, tomb.t.version)
            })
            .collect();
        tombs.sort_by(|a, b| a.0.cmp(&b.0));

        HeadStateInput { docs, wals, lww, records, images, tombs }
    }

    /// Canonical digest of live replicated state (excluding tombstones) for peer-to-peer
    /// out-of-sync detection.
    pub fn sync_digest(&self) -> [u8; 32] {
        super::super::head::sync_state_digest(&self.head_state_input())
    }
}
