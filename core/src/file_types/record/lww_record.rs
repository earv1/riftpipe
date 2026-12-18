//! Per-key LWW merge for `key = value` structural files (roadmap #19) — IMPLEMENTED.
//!
//! For flat, section-less files like a TOML `meta.toml`, whole-file LWW
//! (rsync) loses one side of any concurrent edit. Here the unit of conflict is
//! a **record**: each well-formed `key = value` line is an independent
//! last-writer-wins register, so concurrent edits to *different* keys of the
//! same file both survive; only same-key conflicts pick a winner.
//!
//! ## Versioning (mirrors rsync.rs's conventions)
//! Each key carries a `(version, value-hash)` stamp. A local change to a key
//! bumps its version; higher version wins, ties break on the larger blake3
//! value hash — deterministic across peers. (A site id can't tie-break here:
//! `Kind::build` hands every replica the same resource name.) Deleting a key
//! locally writes a **tombstone** (a version bump with no value), so deletes
//! propagate instead of resurrecting.
//!
//! ## Parsing + canonicalization (documented contract)
//! No TOML crate: a record is any line whose first `=` splits it into a
//! non-empty trimmed key and a trimmed value. Everything else — comments,
//! blank lines, malformed lines — is ignored (never a record, never an error).
//! When a merge changes state, the file is rematerialized in **canonical
//! form**: one `key = value` line per live record, keys sorted; comments and
//! layout are not preserved. Duplicate keys: last occurrence wins at parse.
//!
//! ## Lineage
//! This module is a thin [`SyncStrategy`] adapter over [`crate::file_types::record`],
//! shared with the tree record channel (`is_record_path` / `SyncMsg::Record`).

use serde::{Deserialize, Serialize};

use crate::file_types::record::{self, Field, Fields};
use crate::file_types::strategy::{Kind, SyncStrategy};

/// Advertisement on the wire (`state_vector`): every key's LWW stamp.
#[derive(Serialize, Deserialize, Default)]
struct Advert {
    stamps: Vec<(String, u64, [u8; 16])>,
}

/// A patch on the wire (`delta_since` / `push_delta` / `merge`): the winning
/// records (values or tombstones) the peer is missing. `Field` has the same
/// fields in the same order as the old `Rec`, so the serde layout is unchanged.
#[derive(Serialize, Deserialize)]
struct Patch {
    recs: Vec<(String, Field)>,
}

pub struct LwwRecordSyncer {
    records: Fields,
    /// Keys changed locally since the last `push_delta` (the push watermark,
    /// like text_crdt/wal keep).
    dirty: Vec<String>,
}

impl LwwRecordSyncer {
    pub fn new(_name: &str) -> Self {
        Self {
            records: Fields::new(),
            dirty: Vec::new(),
        }
    }

    /// The canonical file bytes: live records only, keys sorted, `key = value`.
    fn materialize(&self) -> Vec<u8> {
        record::materialize(&self.records)
    }
}

impl SyncStrategy for LwwRecordSyncer {
    fn kind(&self) -> Kind {
        Kind::LwwRecord
    }

    fn observe(&mut self, current: &[u8]) -> bool {
        let changed = record::observe(&mut self.records, current, |v| v + 1);
        self.dirty.extend(changed.iter().cloned());
        !changed.is_empty()
    }

    fn push_delta(&mut self) -> Option<Vec<u8>> {
        if self.dirty.is_empty() {
            return None;
        }
        self.dirty.sort();
        self.dirty.dedup();
        let recs = self
            .dirty
            .drain(..)
            .filter_map(|k| self.records.get(&k).map(|r| (k.clone(), r.clone())))
            .collect();
        postcard::to_allocvec(&Patch { recs }).ok()
    }

    fn state_vector(&self) -> Vec<u8> {
        let stamps = self
            .records
            .iter()
            .map(|(k, r)| {
                let (v, h) = r.stamp();
                (k.clone(), v, h)
            })
            .collect();
        postcard::to_allocvec(&Advert { stamps }).unwrap_or_default()
    }

    fn delta_since(&self, theirs: &[u8]) -> Option<Vec<u8>> {
        let theirs: Advert = postcard::from_bytes(theirs).ok()?;
        let their_stamps: std::collections::BTreeMap<&str, (u64, [u8; 16])> = theirs
            .stamps
            .iter()
            .map(|(k, v, h)| (k.as_str(), (*v, *h)))
            .collect();
        let recs: Vec<(String, Field)> = self
            .records
            .iter()
            .filter(|(k, r)| match their_stamps.get(k.as_str()) {
                Some(t) => r.stamp() > *t, // ours strictly wins LWW
                None => true,              // they don't have the key at all
            })
            .map(|(k, r)| (k.clone(), r.clone()))
            .collect();
        if recs.is_empty() {
            return None;
        }
        postcard::to_allocvec(&Patch { recs }).ok()
    }

    fn merge(&mut self, delta: &[u8]) -> Option<Vec<u8>> {
        let patch: Patch = postcard::from_bytes(delta).ok()?;
        let before = self.materialize();
        record::merge(&mut self.records, patch.recs);
        let after = self.materialize();
        (after != before).then_some(after)
    }

    fn fingerprint(&self) -> [u8; 32] {
        *blake3::hash(&self.materialize()).as_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sync both ways until stable (mirrors the heartbeat reconcile loop).
    fn reconcile(a: &mut LwwRecordSyncer, b: &mut LwwRecordSyncer) {
        for _ in 0..2 {
            if let Some(d) = a.delta_since(&b.state_vector()) {
                b.merge(&d);
            }
            if let Some(d) = b.delta_since(&a.state_vector()) {
                a.merge(&d);
            }
        }
    }

    #[test]
    fn different_keys_both_survive() {
        let mut a = LwwRecordSyncer::new("meta.toml");
        let mut b = LwwRecordSyncer::new("meta.toml");
        let base = b"title = Board\nlanes = todo,doing,done\n";
        a.observe(base);
        b.observe(base);
        reconcile(&mut a, &mut b);

        a.observe(b"title = Renamed Board\nlanes = todo,doing,done\n");
        b.observe(b"title = Board\nlanes = todo,doing,done,archived\n");
        reconcile(&mut a, &mut b);

        let expect = b"lanes = todo,doing,done,archived\ntitle = Renamed Board\n";
        assert_eq!(a.materialize(), expect);
        assert_eq!(b.materialize(), expect);
    }

    #[test]
    fn same_key_conflict_resolves_deterministically() {
        let mut a = LwwRecordSyncer::new("m");
        let mut b = LwwRecordSyncer::new("m");
        a.observe(b"title = Alpha\n");
        b.observe(b"title = Beta\n");
        reconcile(&mut a, &mut b);
        assert_eq!(a.materialize(), b.materialize(), "diverged");

        let winner = if record::value_hash(&Some("Alpha".into())) > record::value_hash(&Some("Beta".into())) {
            "title = Alpha\n"
        } else {
            "title = Beta\n"
        };
        assert_eq!(a.materialize(), winner.as_bytes());

        b.observe(b"title = Gamma\n");
        reconcile(&mut a, &mut b);
        assert_eq!(a.materialize(), b"title = Gamma\n");
        assert_eq!(b.materialize(), b"title = Gamma\n");
    }

    #[test]
    fn fresh_joiner_gets_all_keys() {
        let mut a = LwwRecordSyncer::new("m");
        let mut b = LwwRecordSyncer::new("m");
        a.observe(b"one = 1\ntwo = 2\nthree = 3\n");
        reconcile(&mut a, &mut b);
        assert_eq!(b.materialize(), b"one = 1\nthree = 3\ntwo = 2\n");
    }

    #[test]
    fn nothing_to_send_when_in_sync() {
        let mut a = LwwRecordSyncer::new("m");
        let mut b = LwwRecordSyncer::new("m");
        a.observe(b"k = v\n");
        reconcile(&mut a, &mut b);
        assert!(a.delta_since(&b.state_vector()).is_none());
        assert!(b.delta_since(&a.state_vector()).is_none());
    }

    #[test]
    fn malformed_lines_do_not_crash() {
        let mut a = LwwRecordSyncer::new("m");
        assert!(a.observe(
            b"# a comment\n\nno equals sign here\n = value with empty key\nok = yes\n# k = commented out\ndup = 1\ndup = 2\n"
        ));
        assert_eq!(a.materialize(), b"dup = 2\nok = yes\n");
        let canon = a.materialize();
        assert!(!a.observe(&canon));
        a.observe(&[0xff, 0xfe, b'k', b'=', b'v', b'\n']);
    }

    #[test]
    fn deletes_propagate_via_tombstones() {
        let mut a = LwwRecordSyncer::new("m");
        let mut b = LwwRecordSyncer::new("m");
        a.observe(b"keep = 1\ndrop = 2\n");
        reconcile(&mut a, &mut b);
        a.observe(b"keep = 1\n");
        reconcile(&mut a, &mut b);
        assert_eq!(a.materialize(), b"keep = 1\n");
        assert_eq!(b.materialize(), b"keep = 1\n");
    }

    #[test]
    fn push_delta_ships_dirty_keys_once() {
        let mut a = LwwRecordSyncer::new("m");
        let mut b = LwwRecordSyncer::new("m");
        a.observe(b"x = 1\n");
        let d = a.push_delta().expect("changed keys to push");
        assert!(a.push_delta().is_none(), "watermark advanced");
        assert_eq!(b.merge(&d).as_deref(), Some(b"x = 1\n".as_slice()));
    }

    #[test]
    fn fingerprint_ignores_formatting() {
        let mut a = LwwRecordSyncer::new("m");
        let mut b = LwwRecordSyncer::new("m");
        a.observe(b"b = 2\n# note\na=1\n");
        b.observe(b"a = 1\nb = 2\n");
        assert_eq!(a.fingerprint(), b.fingerprint());
    }
}
