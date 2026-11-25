//! Networking: transport-agnostic Link + mock (link), the real iroh transport
//! (transport), WebRTC data-plane + upgrade (webrtc), secure pairing — ticket +
//! auth (secure), connect-time transport negotiation (negotiate), and the
//! board rendezvous record's in-memory pkarr relay (pkarr_relay). The sync
//! drivers that run over a Link live in `sync/`, not here.

pub mod link;
pub mod negotiate;
pub mod pkarr_relay;
pub mod secure;
pub mod transport;
pub mod webrtc;

pub use link::*; // Link, Counters, CountingLink, mock_pair, MockNet, anyerr, Result, ...
