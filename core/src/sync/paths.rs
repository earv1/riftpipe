use serde::{Deserialize, Serialize};

use crate::file_types::record::Field;

use super::tombstone::{PastTomb, TreeTombstone};
use super::wire::SyncMsg;

/// THE text-vs-LWW classification: `.md` files merge as text CRDTs, everything
/// else as whole-file LWW. Single-sourced here because every peer must agree —
/// the same path riding both channels (one peer pushing text deltas, another
/// LWW) gives two conflicting merge semantics for one file. Native drivers,
/// the browser's priming, and the browser's live-push entry all call this;
/// apps never pick a channel themselves.
pub fn is_text_path(path: &str) -> bool {
    path.ends_with(".md")
}

/// The append-only WAL channel (`docs/planned/wal-db.md`, tree dialect): a `*.wal` file is a
/// log of frames in one agreed order, never a text doc or an LWW file. Checked before
/// [`is_text_path`].
pub fn is_wal_path(path: &str) -> bool {
    path.ends_with(".wal")
}

/// THE record classification: a row's fields file (`row.toml`, exact case) merges per field over
/// [`SyncMsg::Record`]; checked inside the structural channel (`local_lww` dispatches). The
/// classes are disjoint by name — `.wal`, then `.png` image, then `row.toml` record, then `.md`
/// text, else LWW — so the order drivers test them in can't change a path's channel.
pub fn is_record_path(path: &str) -> bool {
    path == "row.toml" || path.ends_with("/row.toml")
}

/// THE image classification, the third part of the single rule (text `.md`, image `.png`,
/// everything else LWW): `.png` files (any case) merge as tile images
/// ([`crate::file_types::binary::image::TileImage`]) on the strategy channel (`StratAdvert`/`StratDelta`), never as
/// whole-file `Lww`. Every peer must agree, so drivers and the browser call this.
pub fn is_image_path(path: &str) -> bool {
    path.to_ascii_lowercase().ends_with(".png")
}

/// The file name (no extension) a driver stores `path`'s durable record under:
/// 32 hex chars of blake3(path) — fixed length, filesystem-safe, no path structure.
pub fn record_name(path: &str) -> String {
    blake3::hash(path.as_bytes()).as_bytes()[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// One path's durable sync state — what a driver stores (in a never-synced dot-dir)
/// so a restarted peer resumes the SAME history: text keeps its eg-walker oplog (so
/// its origin is unchanged and concurrent edits still merge), LWW keeps its version
/// (so re-opening never re-stamps a stale file as newest). `disk` = blake3 of the
/// bytes this state materializes. Disk format (postcard): APPEND variants only —
/// pinned by `tests::durable_record_layout_is_pinned`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct DurablePath {
    pub path: String,
    pub kind: DurableKind,
    pub disk: [u8; 32],
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum DurableKind {
    Text { ops: Vec<u8> },
    Lww { version: u64 },
    /// APPENDED: the path is deleted — its tombstone, plus the deleted text doc's oplog (empty for LWW
    /// or a tombstone learned for a never-held path), so a stale copy arriving after a restart is
    /// still recognized and the delete is never undone by a restore.
    /// `past`: the earlier-round text tombstones the path was re-created after (see
    /// `Syncer::past`).
    Deleted { tomb: TreeTombstone, ops: Vec<u8>, past: Vec<PastTomb> },
    /// APPENDED: a text doc re-created after deletion(s) `superseded` (which it overrules); `past`
    /// as for `Deleted`. Empty `ops` with a zero disk digest represents a standalone Restore:
    /// the path is untombed, but has no document or file yet.
    TextReborn { ops: Vec<u8>, superseded: Vec<u64>, past: Vec<PastTomb> },
    /// APPENDED: an LWW file re-created after deletion(s) `superseded`.
    LwwReborn { version: u64, superseded: Vec<u64> },
    /// APPENDED (v7): an image path's tile state (`TileImage::encode_state`) plus the deletion
    /// ids it overrules (empty unless re-created). `disk` = blake3 of its canonical PNG.
    Image { state: Vec<u8>, superseded: Vec<u64> },
    /// APPENDED (v7): a row's per-field state (a record path, [`is_record_path`]).
    Record { fields: Vec<(String, Field)> },
    /// APPENDED (v7): a row re-created after deletion(s) `superseded`.
    RecordReborn { fields: Vec<(String, Field)>, superseded: Vec<u64> },
}

/// What [`super::Syncer::restore`] found.
pub enum Restored {
    /// The file matches the record: history restored, nothing new.
    Clean,
    /// The file changed while we were down: history restored + this local edit
    /// (already applied to our state; the driver re-saves the record).
    Changed(SyncMsg),
    /// No file, but a live record: the file was deleted while we were down — now tombstoned; this
    /// Delete (also in full_state) syncs it. The driver re-saves the record.
    Deleted(SyncMsg),
    /// A corrupt record, a kind/path mismatch, a dot-path, or the path already has state: nothing
    /// restored — treat the file as new (or drop the record).
    Unusable,
}


/// blake3 of a file's bytes — what `Delete::seen` / `DurablePath::disk` hold.
pub fn fingerprint(bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bytes).as_bytes()
}

/// A path a tree delete may name: non-empty, relative, no empty or dot-leading component (so no
/// `..`, no hidden/sync-state dirs like `.riftpipe-sync`).
pub(crate) fn deletable_path(p: &str) -> bool {
    !p.is_empty() && p.split('/').all(|c| !c.is_empty() && !c.starts_with('.'))
}

