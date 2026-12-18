//! Rsync-style block diff for opaque binary files — re-exports from
//! [`riftpipe_core::file_types::binary::rsync`].

pub use riftpipe_core::file_types::binary::rsync::{
    diff, reconstruct, signatures, Delta, RsyncSyncer, Signatures, BLOCK,
};
