//! Networking: transport-agnostic Link + mock (link), the real iroh transport
//! (transport), WebRTC data-plane + upgrade (webrtc), connect-time transport
//! negotiation (negotiate), and board
//! rendezvous discovery — the record's publish/resolve driver (rendezvous), its
//! direct BitTorrent-DHT backend (dht), and an in-memory pkarr relay for
//! tests/self-hosting (pkarr_relay). The sync
//! drivers that run over a Link live in `sync/`, and secure pairing — ticket +
//! auth — in `security::secure`, not here.

#[cfg(feature = "dht")]
pub mod dht;
pub mod link;
pub mod mesh_address_lookup;
pub mod negotiate;
#[cfg(feature = "http-server")]
pub mod pkarr_relay;
#[cfg(feature = "mesh")]
pub mod rendezvous;
pub mod transport;
#[cfg(feature = "webrtc")]
pub mod webrtc;

pub use link::*; // Link, Counters, CountingLink, mock_pair, MockNet, anyerr, Result, ...
