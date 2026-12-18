//! File types riftpipe syncs, each behind the [`SyncStrategy`](strategy::SyncStrategy)
//! adapter (DESIGN.md §17). Pure strategy implementations, manifest matching, and
//! row parsing live in [`riftpipe_core::file_types`]; this module re-exports them
//! and adds OS/CLI adapters:
//!
//!   strategy    re-exports `SyncStrategy` + `Kind`, plus native CLI `build`
//!   backing     where a resource's bytes live: file vs. in-memory (§17.5)
//!   text        re-exports `EgWalkerText` + `TextCrdtSyncer` from `riftpipe-core`
//!   binary/
//!     rsync     re-exports rsync block diff + `RsyncSyncer` from `riftpipe-core`
//!     image     thin stderr-warning wrapper over `riftpipe-core`'s `ImageSyncer`
//!   record/
//!     lww_record re-exports `LwwRecordSyncer` from `riftpipe-core`
//!     rows      thin `std::fs` `scan` + JSON adapter over `riftpipe-core`'s pure `rows`
//!   wal         re-exports `WalDbSyncer` from `riftpipe-core`
pub mod backing;
pub mod binary;
pub mod record;
pub mod strategy;
pub mod text;
pub mod wal;
