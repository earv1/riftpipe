//! Sync: the concrete sync paths over the algorithm-agnostic seam. The seam itself —
//! the `SyncStrategy` adapter, the per-file-type algorithms behind it, and the
//! file/memory backings (§17, §17.5) — lives in `crate::file_types`; the restricted
//! board's persisted auth state (`auth_store`) lives in `crate::security`.
//!
//!   control   live admin commands (revoke/grant) for a running mesh peer, via <dir>/.riftpipe-control
//!   connect   reusable mesh/signaling connect accept/dial session driver
//!   status    <dir>/.riftpipe-sync.json: a mesh session's neighbors, last peer, held edits
//!   events    native filesystem append-only event-log store (`events/`, `<dir>/events/`)
//!   manifest  riftpipe.toml: glob -> algorithm (§17)
//!   workspace a folder of resources, each bound to a SyncStrategy + backing (§17)
//!   folder    multiplexed reconnecting session: many resources over one link
//!   tree      the tree-sync driver: riftpipe_core::sync (the browser protocol)
//!             bound to any file tree + a split link — native↔browser sync
//!   mesh      the same tree protocol over the browser's iroh-gossip swarm —
//!             how the CLI joins a browser share link natively
//!   pipe      the editor edit-stream protocol over --pipe (text, live)
//!   mirror    the file-mirror loop (text, single-shot)
//!
//! `pipe`/`mirror` are the original text-only paths;
//! `manifest`/`workspace`/`folder` (over `file_types::{strategy, backing}`) are folder-wide,
//! per-resource, multi-algorithm sync (DESIGN.md §17). `folder`, `tree`, and
//! `mesh` all speak ONE wire protocol — postcard-encoded `core::sync::SyncMsg`
//! (browser-compatible): tree/mesh use the text/LWW dialect (plus the strategy-channel
//! variants for `.png` tile images, v7), folder the strategy-channel dialect
//! (`StratAdvert`/`StratDelta`).

pub use riftpipe_core::sync::telemetry;
pub use riftpipe_core::sync::telemetry_manifest;
pub use riftpipe_core::sync::{
    parse_ignore_file, CommittedOffset, ConsumerCheckpoint, IgnoreRule, InFlightFile,
    OutboundAllowList, PathAllowList, PathConfirm, PathFilter, PathFilterConfig, PeerProgress,
    PeerSyncConfirm, ShareMode, ShareModeError, SyncConfirmSnapshot, SyncConfirmTracker, SyncMode,
    SyncProgressSnapshot, TransferDirection, CHECKPOINT_VERSION, DEFAULT_IGNORE_PATTERNS,
};

#[cfg(feature = "tree")]
pub mod blob_store;
#[cfg(feature = "mesh")]
pub mod blob_transport;
#[cfg(feature = "mesh")]
pub use blob_transport::{
    BlobRouter, BlobTransferCounters, BlobTransferStats, BoardAuthSnapshot, BoardBlobContext,
};
#[cfg(feature = "tree")]
pub mod checkpoint;
#[cfg(feature = "mesh")]
pub mod connect;
#[cfg(feature = "tree")]
pub mod control;
#[cfg(feature = "events")]
pub mod capture_fs;
#[cfg(feature = "events")]
pub mod events;
#[cfg(all(feature = "manifest", feature = "tree"))]
pub mod folder;
#[cfg(feature = "tree")]
pub mod layout;
#[cfg(feature = "tree")]
pub use layout::{ContentTarget, StateLayout};
#[cfg(feature = "manifest")]
pub mod manifest;
#[cfg(feature = "mesh")]
pub mod mesh;
#[cfg(feature = "mesh")]
pub mod mesh_node;
#[cfg(feature = "mesh")]
pub use mesh_node::{MeshNode, MeshNodeConfig, TopicJoinOpts};
pub mod mirror;
#[cfg(feature = "server")]
pub mod pickup_client;
pub mod pipe;
pub mod progress;
pub use progress::{
    is_converged, wait_converged, ConvergeError, ConvergeOpts, ProgressTracker,
};
#[cfg(feature = "tree")]
pub(crate) mod recovery;
#[cfg(feature = "mesh")]
pub mod dropbox_host;
#[cfg(feature = "mesh")]
pub use dropbox_host::{DropBoxHost, DropBoxHostConfig};
#[cfg(feature = "mesh")]
pub mod restricted_host;
#[cfg(feature = "mesh")]
pub use restricted_host::{RestrictedHost, RestrictedHostConfig};
#[cfg(all(feature = "mesh", feature = "tree"))]
pub mod service;
#[cfg(all(feature = "mesh", feature = "tree", feature = "manifest"))]
pub mod share_control;
#[cfg(all(feature = "mesh", feature = "tree", feature = "manifest"))]
pub mod share_format;
#[cfg(all(feature = "mesh", feature = "tree", feature = "manifest"))]
pub mod share_registry;
#[cfg(all(feature = "mesh", feature = "tree", feature = "manifest"))]
pub mod share_session;
#[cfg(feature = "tree")]
pub mod status;
#[cfg(feature = "mesh")]
pub mod telemetry_collector;
#[cfg(feature = "telemetry-postgres")]
pub mod telemetry_postgres;
#[cfg(feature = "mesh")]
pub mod telemetry_producer;
#[cfg(feature = "tree")]
pub mod tree;
#[cfg(feature = "tree")]
pub use tree::{atomic_write, is_riftpipe_temp_name, is_riftpipe_temp_path, AtomicTempWriter};
#[cfg(feature = "server")]
pub mod wake_client;
#[cfg(all(feature = "manifest", feature = "tree"))]
pub mod workspace;

/// Never-synced dot-dir holding one durable record per path (`<record_name>.rec`):
/// directly inside it for link sync, under `<hex topic>/` for a mesh board.
pub(crate) const SYNC_DIR: &str = ".riftpipe-sync";

#[cfg(feature = "tree")]
pub(crate) fn parse_hex32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 || !s.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

use crate::file_types::text::EgWalkerText;
use crate::net::{Link, Result};

/// The shared sync driver used by BOTH mock and real transports: broadcast our
/// full CRDT state, then merge `peer_msgs` incoming states. For a pair use
/// `peer_msgs = 1`; for an N-client bus use `peer_msgs = N - 1`. Convergence is
/// order-independent (the CRDT guarantee), so the driver needs no coordination.
pub async fn sync_full(
    doc: &mut EgWalkerText,
    link: &mut dyn Link,
    peer_msgs: usize,
) -> Result<()> {
    link.send(doc.encode_full()).await?;
    for _ in 0..peer_msgs {
        match link.recv().await? {
            Some(bytes) => {
                let _ = doc.merge(&bytes);
            }
            None => break,
        }
    }
    link.done().await?;
    Ok(())
}
