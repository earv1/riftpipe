//! riftpipe — a Unix-like terminal construct for live, peer-to-peer
//! collaborative text (see DESIGN.md).
//!
//! Module map (by domain, mirroring `core/`):
//!   net/        networking: the Link abstraction + mock, iroh transport, WebRTC,
//!               capability negotiation, rendezvous discovery
//!   file_types/ OS/CLI wrappers and re-exports over `riftpipe_core::file_types`
//!               (strategy + backing — DESIGN.md §17):
//!               text/, binary/ (rsync, stderr-logging image), record/
//!               (lww_record, `std::fs` + JSON rows for `riftpipe query`), wal/
//!   security/   auth_store (a restricted board's persisted trust log + epochs),
//!               secrets (the device master key in the OS key store and files
//!               sealed with it, `rpsealed1:`), secure (pairing: ticket + auth)
//!   sync/       reconciliation: the editor --pipe protocol (+ version-vector
//!               reconciliation), the file-mirror loop, the tree-sync driver
//!               (any file tree over the shared core protocol), the folder
//!               workspace + manifest
//!   boards/     the local board list, board metadata, and boards-run status primitives
//!   monitor/    observability helpers: metrics + the in-memory `process` file
//!   server/     on-demand board server: storage adapter, encrypted bundles, wake loop
//!   app/        runnable servers on top of the plumbing: generic HTTP hosting
//!               (static + SSE change events) and the WebRTC signaling relay

#[cfg(any(feature = "http-server", feature = "ws"))]
pub mod app;
#[cfg(feature = "manifest")]
pub mod boards;
pub mod file_types;
pub mod monitor;
pub mod net;
pub mod security;
#[cfg(feature = "server")]
pub mod server;
pub mod sync;
pub use sync::{IgnoreRule, PathFilter, PathFilterConfig, DEFAULT_IGNORE_PATTERNS};
#[cfg(feature = "tree")]
pub use sync::layout::{ContentTarget, StateLayout};
#[cfg(feature = "mesh")]
pub use sync::mesh_node::{MeshNode, MeshNodeConfig, TopicJoinOpts};
#[cfg(feature = "mesh")]
pub use sync::restricted_host::{RestrictedHost, RestrictedHostConfig};

/// Unit tests that set RIFTPIPE_CONFIG_DIR or RIFTPIPE_KEYSTORE (process-wide) hold this.
#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
