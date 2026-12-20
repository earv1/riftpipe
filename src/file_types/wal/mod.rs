//! Write-ahead-log database sync strategy — re-exports [`WalDbSyncer`] from
//! [`riftpipe_core::file_types::wal`].

pub mod segments;

pub use riftpipe_core::file_types::wal::WalDbSyncer;
pub use segments::{
    append_wal_bytes, append_wal_line, discover_wal_segment_entries, discover_wal_segments,
    inspect_wal_segment_file, select_active_wal_segment, DiscoveredWalSegment, WalDiskTailer,
};
