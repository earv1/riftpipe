//! Record file types: per-key LWW merge for `key = value` files ([`lww_record`]) and the
//! rows-as-documents read helpers behind `riftpipe query` ([`rows`]).

pub mod lww_record;
#[cfg(feature = "manifest")]
pub mod rows;
