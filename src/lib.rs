//! riftpipe — a Unix-like terminal construct for live, peer-to-peer
//! collaborative text (see DESIGN.md).
//!
//! Module map (by domain, mirroring `core/`):
//!   net/        networking: the Link abstraction + mock, iroh transport, WebRTC,
//!               capability negotiation, rendezvous discovery
//!   file_types/ the per-file-type sync algorithms behind the pluggable
//!               multi-algorithm seam (strategy + backing — DESIGN.md §17):
//!               text/ (eg-walker CRDT, re-exports riftpipe_core::file_types::text),
//!               binary/ (rsync, image), record/ (lww_record, rows — the
//!               `riftpipe query` read helpers), wal/
//!   security/   auth_store (a restricted board's persisted trust log + epochs),
//!               secrets (the device master key in the OS key store and files
//!               sealed with it, `rpsealed1:`), secure (pairing: ticket + auth)
//!   sync/       reconciliation: the editor --pipe protocol (+ version-vector
//!               reconciliation), the file-mirror loop, the tree-sync driver
//!               (any file tree over the shared core protocol), the folder
//!               workspace + manifest
//!   boards/     the local board list and `riftpipe boards` commands
//!   monitor/    observability helpers: metrics + the in-memory `process` file
//!   server/     on-demand board server: storage adapter, encrypted bundles, wake loop
//!   app/        runnable servers on top of the plumbing: generic HTTP hosting
//!               (static + SSE change events) and the WebRTC signaling relay

pub mod app;
pub mod boards;
pub mod file_types;
pub mod monitor;
pub mod net;
pub mod security;
pub mod server;
pub mod sync;

/// Unit tests that set RIFTPIPE_CONFIG_DIR or RIFTPIPE_KEYSTORE (process-wide) hold this.
#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
