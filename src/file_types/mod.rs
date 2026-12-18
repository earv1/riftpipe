//! File types riftpipe syncs, each behind the [`SyncStrategy`](strategy::SyncStrategy)
//! adapter (DESIGN.md §17). The manifest decides which one a given resource gets.
//!
//!   strategy    the `SyncStrategy` adapter trait + `Kind` (the Strategy seam, §17)
//!   backing     where a resource's bytes live: file vs. in-memory (§17.5)
//!   text        eg-walker text CRDT (diamond-types)         — IMPLEMENTED
//!               (adapter over riftpipe_core::file_types::text; re-exports `EgWalkerText`)
//!   binary/
//!     rsync     rolling-checksum block diff for files       — IMPLEMENTED
//!     image     per-tile LWW PNG tile merge                 — IMPLEMENTED
//!               (adapter over the riftpipe_core::file_types::binary::image primitive)
//!   record/
//!     lww_record per-key LWW for `key = value` files        — IMPLEMENTED
//!               (absorbs the model of the former `sqlite.rs` per-cell LWW
//!               engine; that orphaned module was deleted — see lww_record docs)
//!     rows      rows-as-documents read helpers (`riftpipe query`): scan
//!               `<table>/<id>/row.toml`, decode with `[[table]]` hints
//!   wal         append-only write-ahead-log db replication  — IMPLEMENTED
//!               (adapter over the riftpipe_core::file_types::wal primitive)

pub mod backing;
pub mod binary;
pub mod record;
pub mod strategy;
pub mod text;
pub mod wal;
