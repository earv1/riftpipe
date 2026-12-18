//! riftpipe — a Unix-like terminal construct for live, peer-to-peer
//! collaborative text (see DESIGN.md).
//!
//! Module map:
//!   net/      networking: the Link abstraction + mock, iroh transport, WebRTC,
//!             capability negotiation, secure pairing (ticket + auth)
//!   crdt/     the meat: the eg-walker text document (re-export of
//!             riftpipe_core::file_types::text, diamond-types)
//!   sync/     reconciliation: the editor --pipe protocol (+ version-vector
//!             reconciliation), the file-mirror loop, the tree-sync driver
//!             (any file tree over the shared core protocol), plus the
//!             pluggable multi-algorithm seam (strategy/algo/backing —
//!             DESIGN.md §17: text CRDT + rsync, with file/memory backings)
//!   rows      rows-as-documents read helpers (`riftpipe query`): scan
//!             `<table>/<id>/row.toml`, decode with `[[table]]` hints
//!   monitor/  observability helpers: metrics + the in-memory `process` file
//!   secrets   secrets at rest: the device master key in the OS key store and
//!             files sealed with it (`rpsealed1:`)
//!   app/      runnable servers on top of the plumbing: generic HTTP hosting
//!             (static + SSE change events) and the WebRTC signaling relay

pub mod app;
pub mod boards;
pub mod crdt;
pub mod monitor;
pub mod net;
pub mod rows;
pub mod secrets;
pub mod server;
pub mod sync;

/// Unit tests that set RIFTPIPE_CONFIG_DIR or RIFTPIPE_KEYSTORE (process-wide) hold this.
#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
