//! Tree sync over an established link, and recovery of interrupted writes.

pub(crate) mod recovery;
/// Per-file sync of a shared file tree over an established WebRTC link.
pub mod tree_sync;
