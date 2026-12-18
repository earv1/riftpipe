//! File types riftpipe syncs and their strategy/manifest dispatch:
//! - [`strategy`] — the [`strategy::SyncStrategy`] trait and [`strategy::Kind`] factory.
//! - [`manifest`] — workspace manifest (`riftpipe.toml`) glob rules, backing choices, and table hints.
//! - [`text`] — eg-walker text CRDT ([`text::EgWalkerText`], [`text::TextCrdtSyncer`]).
//! - [`binary`] — rsync-style block diff ([`binary::rsync`]) and tiled PNG images ([`binary::image`]).
//! - [`record`] — per-field LWW records ([`record::lww_record`]) and pure row queries ([`record::rows`]).
//! - [`wal`] — append-only WAL frames and [`wal::WalDbSyncer`].

pub mod binary;
pub mod manifest;
pub mod record;
pub mod strategy;
pub mod text;
pub mod wal;
