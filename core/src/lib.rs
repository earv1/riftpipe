//! `riftpipe-core` — the wasm-compatible heart of riftpipe: the eg-walker text
//! CRDT ([`file_types::text::EgWalkerText`]) with snapshot diff-to-ops input, delta
//! encode/merge, and version-vector reconciliation primitives. No transport, no
//! async, no OS deps — so it builds for native and `wasm32` alike, and both the
//! CLI (`riftpipe`) and the browser crate (`riftpipe-web`) share one document model.
//!
//! Module map:
//! - [`file_types`] — the synced file types, [`file_types::strategy`] trait/factory,
//!   [`file_types::manifest`] glob dispatch & table hints, [`file_types::text`] (eg-walker text CRDT),
//!   [`file_types::binary`] ([`file_types::binary::rsync`], [`file_types::binary::image`]),
//!   [`file_types::record`] (per-field LWW records & [`file_types::record::rows`]) and
//!   [`file_types::wal`] (append-only WAL frames).
//! - [`security`] — [`security::crypto`], [`security::epoch`], [`security::identity`],
//!   [`security::invite`], [`security::keywrap`], [`security::onboard`], [`security::passkey`],
//!   [`security::provenance`] and [`security::ticket`].
//! - [`network`] — [`network::reconnect`], [`network::rendezvous`] and [`network::wake`].
//! - [`sync`] — the tree sync protocol itself, plus [`sync::antientropy`], [`sync::events`],
//!   [`sync::head`], [`sync::outqueue`] and [`sync::recovery`].

pub mod file_types;
pub mod network;
pub mod security;
pub mod sync;

pub use file_types::text::EgWalkerText;
pub use sync::{
    CommittedOffset, ConsumerCheckpoint, InFlightFile, OutboundAllowList, PathAllowList,
    PathConfirm, PeerProgress, PeerSyncConfirm, SyncConfirmSnapshot, SyncConfirmTracker, SyncMode,
    SyncProgressSnapshot, TransferDirection, CHECKPOINT_VERSION,
};
