//! File types riftpipe syncs: the eg-walker text CRDT ([`text`]), binary files
//! ([`binary`], tiled images), LWW records ([`record`]) and append-only WALs ([`wal`]).

pub mod binary;
pub mod record;
pub mod text;
pub mod wal;
