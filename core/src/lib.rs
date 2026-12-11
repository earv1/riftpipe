//! `riftpipe-core` — the wasm-compatible heart of riftpipe: the eg-walker text
//! CRDT ([`text::EgWalkerText`]) with snapshot diff-to-ops input, delta
//! encode/merge, and version-vector reconciliation primitives. No transport, no
//! async, no OS deps — so it builds for native and `wasm32` alike, and both the
//! CLI (`riftpipe`) and the browser crate (`riftpipe-web`) share one document model.

pub mod antientropy;
pub mod crypto;
pub mod epoch;
pub mod identity;
pub mod image;
pub mod keywrap;
pub mod onboard;
pub mod outqueue;
pub mod passkey;
pub mod provenance;
pub mod reconnect;
pub mod recovery;
pub mod record;
pub mod rendezvous;
pub mod seal;
pub mod sync;
pub mod text;
pub mod verified;
pub mod verified_wire;
pub mod wal;

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod test_support;

pub use text::EgWalkerText;
