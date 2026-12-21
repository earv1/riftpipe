use std::collections::HashMap;

use crate::file_types::record;

use super::super::mode::{InboundFilter, SyncMode};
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
            .filter(|(path, _)| self.path_filter.allows_file(path))
            .map(|(path, doc)| (path.clone(), doc.version_vector()))
            .collect();
        for (path, r) in self.wals.iter().filter(|(path, _)| self.path_filter.allows_file(path)) {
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
        let mut lww_versions: Vec<(String, u64)> = self
            .lww
            .iter()
            .filter(|(path, _)| self.path_filter.allows_file(path))
            .map(|(path, (v, _))| (path.clone(), *v))
            .collect();
        lww_versions.extend(
            self.blob_manifests
                .iter()
                .filter(|(path, _)| self.path_filter.allows_file(path))
                .map(|(path, (v, _))| (path.clone(), *v)),
        );
        lww_versions.extend(
            self.records
                .iter()
                .filter(|(p, _)| self.path_filter.allows_file(p))
                .map(|(p, r)| (p.clone(), record::digest(r))),
        );
        SyncMsg::Hello { versions, lww_versions }
    }

    /// Build a connect/anti-entropy Hello tailored to `mode`:
    /// - Unscoped inbound modes (`ReadWrite`, `Sink`) emit plain [`SyncMsg::Hello`].
    /// - Scoped inbound modes emit [`SyncMsg::ScopedHello`] carrying the inbound filter.
    pub fn hello_for_mode(&self, mode: &SyncMode) -> SyncMsg {
        let SyncMsg::Hello { versions, lww_versions } = self.hello() else {
            unreachable!("Syncer::hello always returns SyncMsg::Hello");
        };
        match mode.inbound_allow_list() {
            None => SyncMsg::Hello { versions, lww_versions },
            Some(inbound) => SyncMsg::ScopedHello {
                inbound: inbound.to_wire_filter(),
                versions,
                lww_versions,
            },
        }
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
        let (peer_inbound, versions, lww_versions) = match msg {
            SyncMsg::Hello { versions, lww_versions } => (InboundFilter::All, versions, lww_versions),
            SyncMsg::ScopedHello { inbound, versions, lww_versions } => {
                let filter = inbound.clone().into_inbound_filter()?;
                (filter, versions, lww_versions)
            }
            _ => return None,
        };
        let excluded = |path: &str| excluded(path) || !self.path_filter.allows_file(path);
        let can_send = |path: &str| mode.allows_outbound_path(path) && peer_inbound.allows(path);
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
                if can_send(path) {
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
        for (path, doc) in self.docs.iter().filter(|(p, _)| !excluded(p) && can_send(p)) {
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
                    if can_send(path) {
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
                        if can_send(path) {
                            cmp.we_ahead = true;
                        }
                        cmp.they_ahead = true;
                    }
                    Some(_) => {}
                }
                continue;
            }
            if let Some(tomb) = self.tombs.get(path) {
                if can_send(path) {
                    cmp.we_ahead = true;
                }
                if mode.allows_inbound_path(path) {
                    cmp.they_ahead |= *v > tomb.t.version;
                }
                continue;
            }
            if mode.allows_inbound_path(path) && self.lww_version_of(path).is_none_or(|mine| *v > mine) {
                cmp.they_ahead = true;
            }
        }
        // LWW, our side (both inline small LWW and materialized large-file manifests).
        for (path, (mine, _)) in self.lww.iter().filter(|(p, _)| !excluded(p) && can_send(p)) {
            if their_lww.get(path).is_none_or(|t| mine > t) {
                cmp.we_ahead = true;
            }
        }
        for (path, (mine, _)) in self.blob_manifests.iter().filter(|(p, _)| !excluded(p) && can_send(p)) {
            if their_lww.get(path).is_none_or(|t| mine > t) {
                cmp.we_ahead = true;
            }
        }
        // Records, our side.
        for (path, r) in self.records.iter().filter(|(p, _)| !excluded(p) && can_send(p)) {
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
                if can_send(path) {
                    cmp.we_ahead = true;
                }
            }
        }
        for (path, r) in self.wals.iter().filter(|(p, _)| !excluded(p) && can_send(p)) {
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
    pub(super) fn lww_updates_for(
        &self,
        their: &HashMap<String, u64>,
        inbound: &InboundFilter,
    ) -> Vec<SyncMsg> {
        let mut lww_paths: Vec<&String> = self
            .lww
            .iter()
            .filter(|(path, (version, _))| {
                inbound.allows(path)
                    && self.path_filter.allows_file(path)
                    && their.get(*path).is_none_or(|tv| *version > *tv)
            })
            .map(|(path, _)| path)
            .collect();
        lww_paths.sort();
        let mut blob_paths: Vec<&String> = self
            .blob_manifests
            .iter()
            .filter(|(path, (version, _))| {
                inbound.allows(path)
                    && self.path_filter.allows_file(path)
                    && their.get(*path).is_none_or(|tv| *version > *tv)
            })
            .map(|(path, _)| path)
            .collect();
        blob_paths.sort();
        let mut record_paths: Vec<&String> = self
            .records
            .iter()
            .filter(|(p, r)| {
                inbound.allows(p)
                    && self.path_filter.allows_file(p)
                    && their.get(*p) != Some(&record::digest(r))
            })
            .map(|(p, _)| p)
            .collect();
        record_paths.sort();
        lww_paths
            .into_iter()
            .map(|path| {
                let (version, bytes) = &self.lww[path];
                SyncMsg::Lww { path: path.clone(), version: *version, bytes: bytes.clone() }
            })
            .chain(blob_paths.into_iter().map(|path| {
                let (version, manifest) = &self.blob_manifests[path];
                SyncMsg::BlobManifest { path: path.clone(), version: *version, manifest: manifest.clone() }
            }))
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
        let mut msgs = self.lww_updates_for(&HashMap::new(), &InboundFilter::All);
        let mut doc_paths: Vec<&String> =
            self.docs.keys().filter(|p| self.path_filter.allows_file(p)).collect();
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
        let mut wal_paths: Vec<&String> =
            self.wals.keys().filter(|p| self.path_filter.allows_file(p)).collect();
        wal_paths.sort();
        let mut budget = WAL_REPLY_MAX_BYTES;
        for path in wal_paths {
            msgs.extend(wal_batches(path, wal_capped(self.wals[path].frames(), &mut budget)));
        }
        let mut images: Vec<&String> =
            self.images.keys().filter(|p| self.path_filter.allows_file(p)).collect();
        images.sort();
        msgs.extend(images.into_iter().flat_map(|path| self.full_msgs(path)));
        let mut deleted: Vec<&String> =
            self.tombs.keys().filter(|p| self.path_filter.allows_file(p)).collect();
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
            .chain(
                self.blob_manifests
                    .iter()
                    .map(|(path, (version, manifest))| (path.clone(), *version, manifest.file_hash)),
            )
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

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use crate::sync::{SyncMode, SyncMsg, Syncer};

    /// Run a Hello-only exchange between `a` and `b` (zero `full_state()` calls) under the
    /// given `SyncMode`s until all reactive replies drain.
    fn exchange_hello_only_in_mode(
        a: &mut Syncer,
        mode_a: &SyncMode,
        b: &mut Syncer,
        mode_b: &SyncMode,
    ) {
        let mut to_b: VecDeque<SyncMsg> = VecDeque::new();
        let mut to_a: VecDeque<SyncMsg> = VecDeque::new();

        if let Some(h) = mode_a.filter_outbound(a.hello()) {
            to_b.push_back(h);
        }
        if let Some(h) = mode_b.filter_outbound(b.hello()) {
            to_a.push_back(h);
        }

        let mut steps = 0usize;
        while !to_b.is_empty() || !to_a.is_empty() {
            steps += 1;
            assert!(steps < 500, "Hello-only exchange did not terminate");
            if let Some(msg) = to_b.pop_front() {
                if let Some(allowed) = mode_b.filter_inbound(msg) {
                    for r in b.receive(allowed).replies {
                        if let Some(out) = mode_b.filter_outbound(r) {
                            to_a.push_back(out);
                        }
                    }
                }
            }
            if let Some(msg) = to_a.pop_front() {
                if let Some(allowed) = mode_a.filter_inbound(msg) {
                    for r in a.receive(allowed).replies {
                        if let Some(out) = mode_a.filter_outbound(r) {
                            to_b.push_back(out);
                        }
                    }
                }
            }
        }
    }

    fn exchange_hello_only(a: &mut Syncer, b: &mut Syncer) {
        exchange_hello_only_in_mode(a, &SyncMode::ReadWrite, b, &SyncMode::ReadWrite);
    }

    fn doc_text(s: &Syncer, path: &str) -> Option<String> {
        s.docs.get(path).map(|d| d.content())
    }

    fn make_png(rgba: [u8; 4]) -> Vec<u8> {
        let mut png = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png, 1, 1);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&rgba).unwrap();
        }
        png
    }

    #[test]
    fn hello_only_converges_empty_peer_across_all_data_types() {
        let mut a = Syncer::new("peer-a");
        let mut b = Syncer::new("peer-b");

        let _ = a.local_text("note.md", "hello world\n").unwrap();
        let _ = a.local_wal("events.wal", &["{\"k\":1}", "{\"k\":2}"]).unwrap();
        let _ = a.local_lww("blob.bin", vec![9, 8, 7], 100);
        let _ = a.local_lww("row.toml", b"title = \"card\"\nstatus = \"todo\"\n".to_vec(), 110);
        let img_out = a.local_image_outcome("pic.png", &make_png([10, 20, 30, 255]));
        assert!(!img_out.undecodable);

        exchange_hello_only(&mut a, &mut b);

        assert_eq!(a.sync_digest(), b.sync_digest());
        assert_eq!(doc_text(&a, "note.md"), doc_text(&b, "note.md"));
        assert_eq!(a.materialize_files(), b.materialize_files());
    }

    #[test]
    fn hello_only_converges_tombstones_for_text_lww_record_and_image() {
        let mut a = Syncer::new("peer-a");
        let mut b = Syncer::new("peer-b");

        let _ = a.local_text("doc.md", "bye\n").unwrap();
        let _ = a.local_lww("blob.bin", vec![1, 2], 100);
        let _ = a.local_lww("row.toml", b"k = \"v\"\n".to_vec(), 100);
        let _ = a.local_image_outcome("pic.png", &make_png([255, 0, 0, 255]));
        exchange_hello_only(&mut a, &mut b);
        assert_eq!(a.sync_digest(), b.sync_digest());

        // Peer A deletes all four while offline.
        let _ = a.local_delete("doc.md").unwrap();
        let _ = a.local_delete("blob.bin").unwrap();
        let _ = a.local_delete("row.toml").unwrap();
        let _ = a.local_delete("pic.png").unwrap();
        assert_ne!(a.sync_digest(), b.sync_digest());

        exchange_hello_only(&mut a, &mut b);
        assert_eq!(a.sync_digest(), b.sync_digest());
        assert_eq!(doc_text(&b, "doc.md"), None);
        assert!(b.materialize_files().is_empty());
    }

    #[test]
    fn hello_only_converges_reborn_text_against_tombstone_and_pre_delete_peer() {
        // Case 1: Peer B holds tombstone; Peer A recreates with identical content.
        let mut a = Syncer::new("peer-a");
        let mut b = Syncer::new("peer-b");
        let _ = a.local_text("note.md", "same\n").unwrap();
        exchange_hello_only(&mut a, &mut b);
        let _ = a.local_delete("note.md").unwrap();
        exchange_hello_only(&mut a, &mut b);
        assert_eq!(doc_text(&b, "note.md"), None);

        let _ = a.local_text("note.md", "same\n").unwrap();
        exchange_hello_only(&mut a, &mut b);
        assert_eq!(a.sync_digest(), b.sync_digest());
        assert_eq!(doc_text(&b, "note.md").as_deref(), Some("same\n"));

        // Case 2: Peer Z (lexicographically higher agent id) still holds pre-delete text
        // while Peer A deleted and recreated it.
        let mut a2 = Syncer::new("peer-a");
        let mut z = Syncer::new("peer-z");
        let _ = z.local_text("note.md", "old\n").unwrap();
        exchange_hello_only(&mut a2, &mut z);
        assert_eq!(a2.sync_digest(), z.sync_digest());

        let _ = a2.local_delete("note.md").unwrap();
        let _ = a2.local_text("note.md", "reborn\n").unwrap();
        exchange_hello_only(&mut a2, &mut z);
        assert_eq!(a2.sync_digest(), z.sync_digest());
        assert_eq!(doc_text(&z, "note.md").as_deref(), Some("reborn\n"));
    }

    #[test]
    fn hello_only_converges_sink_and_scoped_modes() {
        // Strict sink pulls all files via Hello and emits zero outbound data.
        let mut writer = Syncer::new("writer");
        let mut sink = Syncer::new("sink");
        let _ = writer.local_text("a.md", "from writer\n").unwrap();
        let _ = writer.local_lww("b.bin", vec![7, 8], 50);
        let _ = sink.local_lww("local-only.bin", vec![1], 99);

        exchange_hello_only_in_mode(&mut writer, &SyncMode::ReadWrite, &mut sink, &SyncMode::sink());
        assert_eq!(doc_text(&sink, "a.md").as_deref(), Some("from writer\n"));
        assert!(sink.materialize_files().iter().any(|(p, _)| p == "b.bin"));
        assert!(!writer.materialize_files().iter().any(|(p, _)| p == "local-only.bin"));

        // Scoped peer pulls only allowed inbound paths and publishes only allowed outbound paths.
        let mut hub = Syncer::new("hub");
        let mut spoke = Syncer::new("spoke");
        let spoke_mode = SyncMode::scoped(["in/"], ["out/"]);
        let _ = hub.local_lww("in/cmd.bin", vec![1], 10);
        let _ = hub.local_lww("other/secret.bin", vec![2], 10);
        let _ = spoke.local_wal("out/metrics.wal", &["{\"m\":1}"]).unwrap();
        let _ = spoke.local_lww("private/local.bin", vec![3], 10);

        exchange_hello_only_in_mode(&mut hub, &SyncMode::ReadWrite, &mut spoke, &spoke_mode);
        assert!(spoke.materialize_files().iter().any(|(p, _)| p == "in/cmd.bin"));
        assert!(!spoke.materialize_files().iter().any(|(p, _)| p == "other/secret.bin"));
        assert!(hub.materialize_files().iter().any(|(p, _)| p == "out/metrics.wal"));
        assert!(!hub.materialize_files().iter().any(|(p, _)| p == "private/local.bin"));
    }

    #[test]
    fn blob_manifest_lifecycle_gates_convergence_and_clears_on_delete_or_small_overwrite() {
        use crate::sync::blob::{BlobManifest, DEFAULT_CHUNK_SIZE};

        let chunk_size = DEFAULT_CHUNK_SIZE;
        let data = vec![0xABu8; (chunk_size as usize) + 123];
        let manifest = BlobManifest {
            file_hash: *blake3::hash(&data).as_bytes(),
            total_len: data.len() as u64,
            chunk_size,
            chunk_hashes: vec![
                *blake3::hash(&data[..chunk_size as usize]).as_bytes(),
                *blake3::hash(&data[chunk_size as usize..]).as_bytes(),
            ],
        };
        assert!(manifest.validate().is_ok());

        let mut a = Syncer::new("peer-a");
        let mut b = Syncer::new("peer-b");

        let msg = a.record_local_blob("big.bin", manifest.clone(), 100).expect("manifest msg");
        assert!(matches!(msg, SyncMsg::BlobManifest { ref path, version: 100, .. } if path == "big.bin"));
        assert!(a.active_blob_manifest_by_hash(&manifest.file_hash).is_some());

        // Hello from B elicits SyncMsg::BlobManifest from A (never inline bytes).
        let replies = a.receive(b.hello()).replies;
        assert!(replies.iter().any(|m| matches!(m, SyncMsg::BlobManifest { path, version: 100, .. } if path == "big.bin")));

        // B receives manifest -> queued in pending_blobs, NOT yet converged.
        for r in replies {
            let _ = b.receive(r);
        }
        assert_eq!(b.pending_blob_count(), 1);
        assert!(b.active_blob_manifest_by_hash(&manifest.file_hash).is_none());
        let cmp_pending = b.compare_hello(&a.hello()).unwrap();
        assert!(cmp_pending.they_ahead, "pending blob must keep they_ahead=true until materialized");
        assert_ne!(a.sync_digest(), b.sync_digest());

        let reqs = b.drain_new_blob_requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].0, "big.bin");
        assert_eq!(reqs[0].1, 100);

        // Stale materialization with wrong version is rejected.
        assert!(!b.complete_blob_materialization("big.bin", 99, manifest.clone()));
        assert_eq!(b.pending_blob_count(), 1);

        // Completing materialization advances state and converges both peers.
        assert!(b.complete_blob_materialization("big.bin", 100, manifest.clone()));
        assert_eq!(b.pending_blob_count(), 0);
        assert!(b.active_blob_manifest_by_hash(&manifest.file_hash).is_some());
        let cmp_done = b.compare_hello(&a.hello()).unwrap();
        assert!(!cmp_done.they_ahead && !cmp_done.we_ahead);
        assert_eq!(a.sync_digest(), b.sync_digest());

        // Newer small LWW overwrites and clears active blob_manifests immediately.
        let small = a.local_lww("big.bin", b"tiny".to_vec(), 200);
        assert!(a.active_blob_manifest_by_hash(&manifest.file_hash).is_none());
        let _ = b.receive(small);
        assert!(b.active_blob_manifest_by_hash(&manifest.file_hash).is_none());
        assert_eq!(a.sync_digest(), b.sync_digest());

        // Re-create large blob, then delete -> clears active blob_manifests on both peers.
        let m2 = a.record_local_blob("big.bin", manifest.clone(), 300).unwrap();
        let _ = b.receive(m2);
        assert_eq!(b.pending_blob_count(), 1);
        let del = a.local_delete("big.bin").unwrap();
        assert!(a.active_blob_manifest_by_hash(&manifest.file_hash).is_none());
        let _ = b.receive(del);
        assert_eq!(b.pending_blob_count(), 0);
        assert!(b.active_blob_manifest_by_hash(&manifest.file_hash).is_none());
    }
}
