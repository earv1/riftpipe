//! Per-field LWW records — the model shared by folder-mode `lww-record` and
//! the tree record channel.
//!
//! A record is a flat `key = value` file (see [`parse`] for the exact
//! grammar). Each key is an independent last-writer-wins register: a
//! `(version, value-hash)` stamp, higher version wins, ties break on the
//! larger blake3-16 value hash. A deleted key becomes a tombstone field
//! (`value: None`) so deletes propagate instead of resurrecting.
//!
//! Folder mode's `lww-record` strategy ([`lww_record`]) and
//! the tree record channel (`is_record_path`, `SyncMsg::Record`) both sit on
//! top of this module: one parser, one canonical form, one merge rule. They
//! differ only in how a field's new version is minted (`observe`'s `next`
//! callback): folder mode keeps a `cur + 1` counter, the tree channel stamps
//! `now.max(cur + 1)` milliseconds.
//!
//! Pure `row.toml` decoding and query filtering/sorting live in [`rows`].

pub mod lww_record;
pub mod rows;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// One key's LWW register. `value: None` is a tombstone (the key was deleted
/// at `version`); tombstones sync like values but never materialize.
///
/// Field ORDER is wire: `value`, then `version` (postcard is order-based).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Field {
    pub value: Option<String>,
    pub version: u64,
}

impl Field {
    /// The deterministic LWW stamp: higher version wins, ties break on the
    /// larger value hash.
    pub fn stamp(&self) -> (u64, [u8; 16]) {
        (self.version, value_hash(&self.value))
    }
}

pub type Fields = BTreeMap<String, Field>;

/// blake3-16 over a tag byte + the value bytes, so a tombstone never collides
/// with a real value.
pub fn value_hash(value: &Option<String>) -> [u8; 16] {
    let mut h = blake3::Hasher::new();
    match value {
        None => {
            h.update(&[0]);
        }
        Some(v) => {
            h.update(&[1]);
            h.update(v.as_bytes());
        }
    }
    let mut out = [0u8; 16];
    out.copy_from_slice(&h.finalize().as_bytes()[..16]);
    out
}

/// Parse the well-formed `key = value` lines: any line whose first `=` splits
/// it into a non-empty trimmed key and a trimmed value. Everything else —
/// comments, blank lines, malformed lines — is skipped (never an error).
/// Duplicate keys: last occurrence wins.
pub fn parse(bytes: &[u8]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in String::from_utf8_lossy(bytes).lines() {
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim();
            if !key.is_empty() && !key.starts_with('#') {
                out.insert(key.to_string(), v.trim().to_string());
            }
        }
    }
    out
}

/// The live (non-tombstoned) key/value pairs.
pub fn live(fields: &Fields) -> BTreeMap<String, String> {
    fields
        .iter()
        .filter_map(|(k, f)| f.value.clone().map(|v| (k.clone(), v)))
        .collect()
}

/// The canonical file bytes: live fields only, keys sorted, `key = value`.
pub fn materialize(fields: &Fields) -> Vec<u8> {
    let mut out = String::new();
    for (k, f) in fields {
        if let Some(v) = &f.value {
            out.push_str(k);
            out.push_str(" = ");
            out.push_str(v);
            out.push('\n');
        }
    }
    out.into_bytes()
}

/// A key/value that materializes and re-parses to itself: the key is
/// non-empty, trimmed, holds no `=`/`\n`/`\r` and doesn't start with `#`; a
/// `Some` value is trimmed and holds no `\n`/`\r`.
pub fn valid_entry(key: &str, f: &Field) -> bool {
    if key.is_empty()
        || key.trim() != key
        || key.contains('=')
        || key.contains('\n')
        || key.contains('\r')
        || key.starts_with('#')
    {
        return false;
    }
    if let Some(v) = &f.value {
        if v.trim() != v || v.contains('\n') || v.contains('\r') {
            return false;
        }
    }
    true
}

/// Fold `current` in; `next(cur_version)` gives a changed key's new version
/// (0 for a new key). Returns the changed keys (edited/new first in key
/// order, then newly tombstoned). Parsed entries that aren't [`valid_entry`]
/// (e.g. a value containing a lone `\r`) are skipped, like malformed lines.
pub fn observe(fields: &mut Fields, current: &[u8], mut next: impl FnMut(u64) -> u64) -> Vec<String> {
    let parsed = parse(current);
    let mut changed = Vec::new();
    for (k, v) in &parsed {
        if !valid_entry(k, &Field { value: Some(v.clone()), version: 0 }) {
            continue;
        }
        let stale = match fields.get(k) {
            Some(f) => f.value.as_deref() != Some(v.as_str()),
            None => true,
        };
        if stale {
            let version = next(fields.get(k).map_or(0, |f| f.version));
            fields.insert(k.clone(), Field { value: Some(v.clone()), version });
            changed.push(k.clone());
        }
    }
    let gone: Vec<String> = fields
        .iter()
        .filter(|(k, f)| f.value.is_some() && !parsed.contains_key(*k))
        .map(|(k, _)| k.clone())
        .collect();
    for k in gone {
        let version = next(fields[&k].version);
        fields.insert(k.clone(), Field { value: None, version });
        changed.push(k);
    }
    changed
}

/// Per-field LWW join; returns true iff any stored field changed. Skips
/// invalid entries ([`valid_entry`]).
pub fn merge(fields: &mut Fields, incoming: impl IntoIterator<Item = (String, Field)>) -> bool {
    let mut changed = false;
    for (k, inc) in incoming {
        if !valid_entry(&k, &inc) {
            continue;
        }
        let wins = match fields.get(&k) {
            Some(cur) => inc.stamp() > cur.stamp(),
            None => true,
        };
        if wins {
            fields.insert(k, inc);
            changed = true;
        }
    }
    changed
}

/// A stable digest of every field's stamp, order-independent in content but
/// computed in key order so the hash is deterministic.
pub fn digest(fields: &Fields) -> u64 {
    let mut h = blake3::Hasher::new();
    for (k, f) in fields {
        h.update(&(k.len() as u64).to_le_bytes());
        h.update(k.as_bytes());
        h.update(&f.version.to_le_bytes());
        h.update(&value_hash(&f.value));
    }
    let bytes = h.finalize();
    u64::from_le_bytes(bytes.as_bytes()[..8].try_into().unwrap())
}

/// The highest field version, or 0 when `fields` is empty.
pub fn max_version(fields: &Fields) -> u64 {
    fields.values().map(|f| f.version).max().unwrap_or(0)
}

/// Every field, cloned, in key order.
pub fn to_vec(fields: &Fields) -> Vec<(String, Field)> {
    fields.iter().map(|(k, f)| (k.clone(), f.clone())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observe_then_merge_is_per_field() {
        let mut a = Fields::new();
        observe(&mut a, b"x = 1\n", |v| v + 1);
        let mut b = Fields::new();
        observe(&mut b, b"y = 2\n", |v| v + 1);

        let mut target = Fields::new();
        merge(&mut target, to_vec(&a));
        merge(&mut target, to_vec(&b));

        assert_eq!(
            live(&target),
            BTreeMap::from([("x".to_string(), "1".to_string()), ("y".to_string(), "2".to_string())])
        );
    }

    #[test]
    fn merge_tie_breaks_on_value_hash() {
        let mut a = Fields::new();
        a.insert("k".into(), Field { value: Some("Alpha".into()), version: 1 });
        let mut b = Fields::new();
        b.insert("k".into(), Field { value: Some("Beta".into()), version: 1 });

        let mut target = a.clone();
        merge(&mut target, to_vec(&b));

        let winner = if value_hash(&Some("Alpha".into())) > value_hash(&Some("Beta".into())) {
            "Alpha"
        } else {
            "Beta"
        };
        assert_eq!(target["k"].value.as_deref(), Some(winner));
    }

    #[test]
    fn merge_skips_invalid_entries() {
        let mut fields = Fields::new();
        let incoming = vec![
            ("a\nb".to_string(), Field { value: Some("x\ny = 1".into()), version: 1 }),
            ("#k".to_string(), Field { value: Some(" pad".into()), version: 1 }),
        ];
        let changed = merge(&mut fields, incoming);
        assert!(!changed);
        assert!(fields.is_empty());

        // observe skips invalid parsed lines the same way (a lone `\r` mid-value).
        let mut observed = Fields::new();
        let keys = observe(&mut observed, b"a = x\ry\nb = 1\n", |v| v + 1);
        assert_eq!(keys, vec!["b".to_string()]);
        assert_eq!(live(&observed), BTreeMap::from([("b".to_string(), "1".to_string())]));
    }

    #[test]
    fn digest_changes_with_any_stamp_and_is_order_stable() {
        let mut a = Fields::new();
        a.insert("x".into(), Field { value: Some("1".into()), version: 1 });
        a.insert("y".into(), Field { value: Some("2".into()), version: 1 });

        let mut b = Fields::new();
        b.insert("y".into(), Field { value: Some("2".into()), version: 1 });
        b.insert("x".into(), Field { value: Some("1".into()), version: 1 });

        assert_eq!(digest(&a), digest(&b), "key insertion order must not matter");

        let mut c = a.clone();
        c.insert("x".into(), Field { value: Some("1".into()), version: 2 });
        assert_ne!(digest(&a), digest(&c));
    }

    #[test]
    fn canonical_form_is_pinned() {
        let mut fields = Fields::new();
        fields.insert("title".into(), Field { value: Some("\"Hello\"".into()), version: 1 });
        fields.insert("n".into(), Field { value: Some("3".into()), version: 1 });
        fields.insert("gone".into(), Field { value: None, version: 2 });
        assert_eq!(materialize(&fields), b"n = 3\ntitle = \"Hello\"\n");
    }

    #[test]
    fn field_wire_layout_is_pinned() {
        let bytes =
            postcard::to_allocvec(&vec![("k".to_string(), Field { value: Some("v".into()), version: 3 })])
                .unwrap();
        assert_eq!(bytes, vec![1, 1, 107, 1, 1, 118, 3]);
    }
}
